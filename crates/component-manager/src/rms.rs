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

mod firmware_expectations;
mod firmware_jobs;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::future::Future;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use carbide_instrument::{Event, red};
use carbide_rack::firmware_object::{
    ANY_RACK_HARDWARE_TYPE, RMS_NOAUTH_ACCESS_TOKEN, profile_hardware_type_wire_value,
    rms_access_token_or_noauth,
};
use carbide_rack::firmware_update::{build_new_node_info, firmware_type_for_profile};
use carbide_rack::rms_node_type::{
    RmsNodeIdentity, compute_node_identity_for_profile,
    firmware_object_component_filters_for_node_identities, power_shelf_node_identity_for_profile,
    switch_node_identity_for_profile,
};
use carbide_secrets::credentials::Credentials;
use carbide_uuid::rack::{RackId, RackProfileId};
use carbide_uuid::switch::SwitchId;
use db::db_read::DbReader;
use db::direct_dispatch_rms_job::RmsJobKind;
use librms::protos::{rack_manager as rms, rack_manager_v2 as rms_v2};
use librms::{RackManagerError, RmsApi};
use mac_address::MacAddress;
use model::component_manager::{
    ComputeTrayComponent, ConfigureSwitchCertificateState, FirmwareState, NvSwitchComponent,
    PowerAction, PowerShelfComponent, SwitchCertificateFailure, SwitchCertificateNodeFailure,
};
use model::machine::PowerState;
use model::rack::{
    FirmwareProgressState, FirmwareUpgradeDeviceInfo, FirmwareUpgradeDeviceStatus,
    FirmwareUpgradeJob, NvosUpdateJob, NvosUpdateSwitchStatus,
};
use model::rack_type::{RackHardwareTopology, RackProfile, RackProfileConfig};
use model::switch::{FabricManagerState, FabricManagerStatus};
use serde::Deserialize;
use sqlx::PgPool;
use tokio::time::{Instant, timeout_at};
use tracing::instrument;

use crate::component_common::{BmcEndpoint, BmcOperationResult, ComponentPowerStateResult};
use crate::compute_tray_manager::{
    Backend as ComputeTrayBackend, ComputeTrayEndpoint, ComputeTrayFirmwareUpdateStatus,
    ComputeTrayManager, ComputeTrayResult,
};
use crate::config::ComponentManagerConfig;
use crate::error::ComponentManagerError;
use crate::firmware_inventory::FirmwareReadError;
use crate::firmware_jobs::{ComponentFirmwareJobsResult, FirmwareJobSource};
use crate::machine_info_provider::{
    MachineInfoProvider, MachineLocationError, MachineLocationObservation, MachineLocationTarget,
};
use crate::nv_switch_manager::{
    Backend as NvSwitchBackend, ComponentResetState, ComponentResetStatus,
    ConfigureSwitchCertificateJobStatus, NvSwitchManager, ScaleUpFabricManagerJobStatus,
    ScaleUpFabricResponseStatus, ScaleUpFabricServiceStatuses, ScaleUpFabricStatus,
    ScaleUpFabricSwitchStatus, SwitchCertificateEndpoint, SwitchComponentResult, SwitchEndpoint,
    SwitchFactoryResetJobStatus, SwitchFactoryResetState, SwitchFirmwareUpdateStatus,
    SwitchMtlsDisableJobStatus, SwitchMtlsDisableState, SwitchPasswordRotationState,
    SwitchResetResponse, SwitchSlotAndTrayResult,
};
use crate::power_shelf_manager::{
    Backend as PowerShelfBackend, PowerShelfComponentResult, PowerShelfEndpoint,
    PowerShelfFirmwareUpdateStatus, PowerShelfFirmwareVersions, PowerShelfManager,
};
use crate::types::FirmwareUpdateOptions;
use crate::{
    DeviceFirmwareExpectations, NvosUpdateManager, NvosUpdateRequest,
    RackFirmwareExpectationsRequest, RackFirmwareUpdateManager, RackFirmwareUpdateRequest,
};

mod firmware_inventory;

use crate::firmware_inventory::{ComponentFirmwareInventoryResult, FirmwareInventorySource};

/// Common RMS identity needed to address a device in RMS.
#[derive(Clone)]
struct RmsIdentity {
    node_id: String,
    rack_id: String,
    rack_profile_id: Option<RackProfileId>,
}

/// A pre-ingestion switch has no `switches` row, so its BMC MAC is the opaque
/// RMS `node_id` (RMS treats `node_id` as a string, and the request also carries
/// the full node descriptor and endpoints). Every switch is rack-scale, so the
/// rack identity comes straight from the expected inventory.
impl From<db::expected_switch::PreIngestionSwitchRmsIdentity> for RmsIdentity {
    fn from(row: db::expected_switch::PreIngestionSwitchRmsIdentity) -> Self {
        Self {
            node_id: row.bmc_mac_address.to_string(),
            rack_id: row.rack_id.to_string(),
            rack_profile_id: row.rack_profile_id,
        }
    }
}

/// A pre-ingestion power shelf has no `power_shelves` row, so its PMC MAC is the
/// opaque RMS `node_id` (RMS treats `node_id` as a string, and the request also
/// carries the full node descriptor and endpoints). Every power shelf is
/// rack-scale, so the rack identity comes straight from the expected inventory.
impl From<db::expected_power_shelf::PreIngestionPowerShelfRmsIdentity> for RmsIdentity {
    fn from(row: db::expected_power_shelf::PreIngestionPowerShelfRmsIdentity) -> Self {
        Self {
            node_id: row.bmc_mac_address.to_string(),
            rack_id: row.rack_id.to_string(),
            rack_profile_id: row.rack_profile_id,
        }
    }
}

struct ResolvedRmsNode<'a> {
    identity: &'a RmsIdentity,
    node_identity: RmsNodeIdentity,
}

/// Role for MAC-keyed switch and power shelf lookups.
///
/// Compute trays use `ComputeTrayRmsIdentity` and `resolve_compute_node`
/// because component-manager addresses compute endpoints by BMC IP and also
/// needs the BMC MAC address when building RMS requests.
#[derive(Clone, Copy)]
enum SwitchOrPowerShelfRole {
    PowerShelf,
    Switch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RmsTrackedFirmwareJob {
    FirmwareObject(String),
    SwitchSystemImage(String),
}

impl RmsTrackedFirmwareJob {
    /// The [`RmsJobKind`] this job persists under in
    /// `direct_dispatch_rms_jobs`, so it can be rebuilt (and its
    /// backend re-queried) after a restart clears the in-memory job map.
    fn kind(&self) -> RmsJobKind {
        match self {
            RmsTrackedFirmwareJob::FirmwareObject(_) => RmsJobKind::FirmwareObject,
            RmsTrackedFirmwareJob::SwitchSystemImage(_) => RmsJobKind::SwitchSystemImage,
        }
    }

    /// Backend job id this job tracks.
    fn job_id(&self) -> &str {
        match self {
            RmsTrackedFirmwareJob::FirmwareObject(job_id)
            | RmsTrackedFirmwareJob::SwitchSystemImage(job_id) => job_id,
        }
    }

    /// Rebuild a tracked job from a persisted `(job_kind, job_id)` row.
    fn from_persisted(job_kind: RmsJobKind, job_id: String) -> Option<Self> {
        match job_kind {
            RmsJobKind::FirmwareObject => Some(RmsTrackedFirmwareJob::FirmwareObject(job_id)),
            RmsJobKind::SwitchSystemImage => Some(RmsTrackedFirmwareJob::SwitchSystemImage(job_id)),
            RmsJobKind::SwitchSdnFactoryReset | RmsJobKind::SwitchNvosFactoryReset => None,
        }
    }
}

// The direct RMS path matches the rack-maintenance flow and applies production
// firmware artifacts only.
const RMS_FIRMWARE_OBJECT_FIRMWARE_TYPE: &str = "prod";
const RMS_SWITCH_SYSTEM_IMAGE_SOFTWARE_TYPE: &str = "prod";
const RMS_FIRMWARE_OBJECT_HARDWARE_TYPE: &str = "any";
const RMS_IDENTITY_LOOKUP_ERROR: &str = "could not resolve RMS identity from database";

// Limit the work sent to RMS in one request. This is our application cap;
// the SDK does not declare a maximum batch size.
const RMS_POWER_READ_BATCH_SIZE: usize = 64;
// Keep an unavailable database or RMS connection from holding up a controller
// iteration. Preparation and all batches share this budget; it is not an RMS
// server timeout for each device.
const RMS_POWER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const RMS_POWER_READ_TIMEOUT_ERROR: &str = "RMS power read deadline exceeded";

/// Validates rack profile fields required by RMS component-manager backends.
///
/// Descriptor-based RMS requests require a product family and the per-role
/// vendor string. Startup validation checks those descriptor inputs without
/// matching the hardware against a fixed enum.
pub fn validate_rms_backend_rack_profiles(
    config: &ComponentManagerConfig,
    rack_profiles: &RackProfileConfig,
) -> Result<(), ComponentManagerError> {
    let compute_uses_rms = matches!(config.compute_tray_backend, ComputeTrayBackend::Rms);
    let switch_uses_rms = matches!(config.nv_switch_backend, NvSwitchBackend::Rms);
    let power_shelf_uses_rms = matches!(config.power_shelf_backend, PowerShelfBackend::Rms);

    if !(compute_uses_rms || switch_uses_rms || power_shelf_uses_rms) {
        return Ok(());
    }

    if rack_profiles.rack_profiles.is_empty() {
        return Err(ComponentManagerError::InvalidArgument(
            "rack_profiles must contain at least one profile when component_manager uses an RMS backend"
                .into(),
        ));
    }

    for (profile_id, profile) in &rack_profiles.rack_profiles {
        if compute_uses_rms {
            compute_node_identity_for_profile(profile).map_err(|error| {
                rms_node_descriptor_config_error(profile_id, "compute", error.to_string())
            })?;
        }

        if switch_uses_rms {
            switch_node_identity_for_profile(profile).map_err(|error| {
                rms_node_descriptor_config_error(profile_id, "switch", error.to_string())
            })?;
        }

        if power_shelf_uses_rms {
            power_shelf_node_identity_for_profile(profile).map_err(|error| {
                rms_node_descriptor_config_error(profile_id, "power shelf", error.to_string())
            })?;
        }
    }

    Ok(())
}

fn rms_node_descriptor_config_error(
    profile_id: &str,
    role: &str,
    error: String,
) -> ComponentManagerError {
    ComponentManagerError::InvalidArgument(format!(
        "rack profile {profile_id} cannot build RMS {role} node descriptor: {error}"
    ))
}

/// `RmsBackend` implements component operations through RMS.
///
/// # Firmware reads
///
/// Passive inventory reads accept at most 256 endpoints; larger input returns
/// `InvalidArgument` before allocating endpoint vectors or performing I/O.
/// Empty input performs no I/O.
/// Reads do not register devices, submit updates, or change firmware tracking.
/// Results retain caller order and repeated slots. Full preparation failure
/// fails every slot; individual identity/profile failures remain per endpoint.
/// Identical descriptors share a query; conflicting descriptors fail that node.
///
/// Compute and shelves use ingested identities, then expected inventory with a
/// declared rack. Switches require an ingested switch and retain both supplied
/// BMC and NVUE endpoints. Compute and shelves send BMC endpoints only. Compute
/// checks known machine BMC-IP owners in the snapshot before fallback. It does
/// not check other component types or prevent reassignment after the snapshot.
///
/// Sequential batches contain at most 64 nodes from one rack, sorted by rack
/// and node ID. Preparation and all batches share 30 seconds, so a slow batch
/// can leave later nodes unqueried. Preparation owns a read-only snapshot;
/// acquisition and setup share the total budget, and a five-second statement cap
/// applies after setup, preserving shorter server limits. The session ends
/// before RMS. Cancellation drops local futures and releases local DB capacity;
/// completed observations survive later failures and deadline expiry.
///
/// Each inventory retains at most 256 members in backend order with repeats.
/// Names, versions and update targets each have a 1 KiB limit and share a 64 KiB
/// retained metadata budget per node. Oversized members fail in place; excessive
/// member counts fail the collection. These post-decoding bounds do not cap wire
/// allocations. Missing inventory is unavailable; a present empty list succeeds.
/// Only RMS name/version/target are retained, including empty scalar strings;
/// no identifiers or resource URIs are invented. The established observation
/// model has no `health`, `updateable` or `firmware_type` fields. Remote
/// `Unimplemented` is nested `FirmwareReadError::Unsupported` after attempted
/// I/O; whole-call capability rejection remains unsupported without I/O.
///
/// # Power reads
///
/// Compute, switch, and shelf power reads return one result per endpoint in
/// input order, including duplicates. Operational failures are returned in
/// those results; a preparation failure marks every endpoint as failed.
/// Missing RMS state is an error, while explicit `Unknown` is an observation.
/// Valid per-node observations survive an aggregate batch failure.
/// Empty input returns an empty vector without database or RMS requests.
///
/// Identical descriptors for one `(rack_id, node_id)` share a query; conflicting
/// descriptors fail every copy. Requests contain at most 64 nodes from one rack
/// and run sequentially in rack/node order. Database preparation, connection
/// waits, and all RPCs share a ten-second deadline. Completed observations are
/// retained when it expires; in-flight and unattempted nodes receive errors.
/// A slow batch can therefore leave later nodes unqueried. Cancellation drops
/// the local waits without spawning work or retrying individual devices.
///
/// Compute and shelf reads also use expected inventory when an ingested
/// identity is unavailable; this fallback requires a declared rack. Switch
/// reads require an ingested switch. Reads pass endpoint details directly to
/// RMS without registering devices or changing their power state.
///
/// # Firmware job polling
///
/// Firmware-object polls use `GetJobStatus` without child states and require
/// exactly one record matching the tracked ID. Unrecognized states or invalid
/// records yield `Unknown` with a diagnostic. A missing job yields `Unknown`
/// for shelves and `Failed` for switches and compute trays. NVOS continues to
/// use the separate system-image status protocol.
///
/// # Passive firmware jobs
///
/// `get_firmware_jobs` accepts at most 64 management MACs to bound retained and
/// queued work. Eight endpoint workflows each allow two concurrent known-job
/// polls, for at most 16 concurrent RMS RPCs per request. Supported in-memory
/// jobs are scheduled before database fallbacks so a tracking-store stall does
/// not consume their workflow slots. Results retain caller order and repeats.
///
/// Each fallback reads one MAC in a read-only snapshot. At most one fallback
/// session is active per request; a full request can use 64 sessions in sequence.
/// Queueing, acquisition, setup and both RMS protocols share ten seconds.
/// Subsequent SQL statements have a five-second cap after snapshot setup,
/// preserving tighter site limits. Completed results survive deadline expiry.
/// Dropping the reader drops unfinished local work without retries.
///
/// Empty input performs no I/O. Reads prefer supported in-memory IDs, falling
/// back to recognized persisted kinds only when that set is empty. The reader
/// neither merges the two sets nor refreshes tracking maps. The staged phase is
/// sampled before RPCs and can change before response time; only switches have
/// it. `None` never establishes completion or whether a phase was requested
/// before restart. No apply payloads or operation history are exposed.
/// Firmware-object `NotFound` becomes `JobNotFound`; invalid records or unknown
/// execution states become `StatusUnavailable`. An observed failed execution
/// is a successful observation of `Failed`, distinct from a lookup failure.
///
/// # Compute power and firmware commands
///
/// Compute AC power cycles delegate to Core's Redfish implementation using the
/// supplied endpoints and credentials, without an RMS identity lookup or job.
/// For commands sent to RMS, if the machine lookup finds a different MAC at a
/// requested BMC IP, the command returns a failure under the requested IP and MAC with no job ID.
/// That endpoint is not sent to RMS and its firmware tracking is unchanged;
/// other valid endpoints can proceed. The check uses the machine ownership
/// found during lookup, including machines without a rack. It does not check
/// other inventory kinds or prevent reassignment after the lookup.
pub struct RmsBackend {
    instrumentation: carbide_instrument::Instrumentation,
    power_client: Arc<dyn RmsApi>,
    client: Arc<dyn RmsApi>,
    core_component_manager: Option<Arc<crate::core_component_manager::CoreComponentManager>>,
    switch_system_image_client: Option<Arc<dyn RmsSwitchSystemImageStatusApi>>,
    db: PgPool,
    rack_profiles: Arc<RackProfileConfig>,

    /// Tracks firmware update job IDs keyed by device MAC address.
    firmware_jobs: Mutex<HashMap<MacAddress, Vec<RmsTrackedFirmwareJob>>>,

    /// The firmware-object phase of each switch's in-flight mixed update,
    /// keyed by BMC MAC, from the NVOS submission until a status poll resolves
    /// it. Held only in memory, including the artifact access token: a
    /// nico-api restart mid-update drops the firmware-object phase, and the
    /// update then reports its NVOS job's result alone.
    staged_firmware_objects: Mutex<HashMap<MacAddress, StagedFirmwareObject>>,
}

/// The firmware-object phase of a switch update that also covers NVOS.
///
/// RMS runs one job per node, so such an update cannot submit both applies at
/// once: the second is rejected while the first is still active. NVOS goes
/// first, because a BMC upgraded ahead of it can expose a management port that
/// the running NVOS does not know about, leaving NVOS unable to reach the BMC
/// until it is itself upgraded. So the NVOS apply goes out from
/// `queue_firmware_updates` and the firmware-object apply waits here for the
/// status poll that observes NVOS finish.
#[derive(Clone)]
enum StagedFirmwareObject {
    /// Waiting on `system_image_job`, holding the apply to submit once that
    /// job completes.
    Staged {
        system_image_job: String,
        trace_id: Option<trace_propagation::correlation::TraceId>,
        config_json: String,
        component_filters: Vec<String>,
        options: FirmwareUpdateOptions,
    },

    /// One status poll is submitting the apply that follows
    /// `system_image_job`, or is still recording the job RMS returned.
    ///
    /// The phase stays in the map for that whole window rather than being
    /// removed, because nothing else records that the switch still owes a
    /// firmware-object apply: another poll would otherwise read the NVOS job's
    /// success as the whole update's result and report the switch done. A poll
    /// dropped mid-submission (a cancelled status request) leaves the marker
    /// behind, and the switch reports an unfinished update until the next
    /// update for it clears the phase.
    Submitting { system_image_job: String },

    /// Ended without dispatching, for this reason. Kept so later polls report
    /// the failed phase rather than the NVOS job's success alone; no RMS job
    /// id exists to read the outcome back from.
    Failed(String),
}

impl StagedFirmwareObject {
    /// Whether this phase is the firmware-object half of `system_image_job`'s
    /// update.
    ///
    /// Fences the writes a status poll makes after it has awaited RMS. A newer
    /// update for the same switch installs a phase naming its own NVOS job, so
    /// a poll finishing an update the switch has moved past sees no match and
    /// leaves the newer phase alone. A `Failed` phase names no job: it is
    /// already terminal, and only a new update replaces it.
    fn follows(&self, system_image_job: &str) -> bool {
        match self {
            StagedFirmwareObject::Staged {
                system_image_job: job,
                ..
            }
            | StagedFirmwareObject::Submitting {
                system_image_job: job,
            } => job == system_image_job,
            StagedFirmwareObject::Failed(_) => false,
        }
    }
}

/// What a status poll should report for a staged firmware-object apply.
enum StagedFirmwareObjectOutcome {
    /// The apply has not finished: its NVOS job is still running, or another
    /// poll is submitting it. Reported as an unfinished job, since once the
    /// NVOS job completes its own state stops saying the update has work left.
    Waiting,

    /// The apply was submitted and is now tracked as this job.
    Submitted(RmsTrackedFirmwareJob),

    /// The apply will not be dispatched, for this reason.
    Abandoned(String),
}

#[async_trait::async_trait]
pub trait RmsSwitchSystemImageStatusApi: Send + Sync + 'static {
    async fn get_switch_system_image_job_status(
        &self,
        cmd: rms::GetSwitchSystemImageJobStatusRequest,
    ) -> Result<rms::GetSwitchSystemImageJobStatusResponse, RackManagerError>;
}

#[async_trait::async_trait]
impl RmsSwitchSystemImageStatusApi for librms::RackManagerApi {
    async fn get_switch_system_image_job_status(
        &self,
        cmd: rms::GetSwitchSystemImageJobStatusRequest,
    ) -> Result<rms::GetSwitchSystemImageJobStatusResponse, RackManagerError> {
        Ok(self.client.get_switch_system_image_job_status(cmd).await?)
    }
}

/// RMS implementation of rack firmware updates and passive manifest comparisons.
struct RmsRackFirmwareUpdateManager {
    instrumentation: carbide_instrument::Instrumentation,
    client: Arc<dyn RmsApi>,
}

/// RMS implementation of machine slot and tray discovery.
struct RmsMachineInfoProvider {
    client: Arc<dyn RmsApi>,
}

impl crate::machine_info_provider::sealed::Sealed for RmsMachineInfoProvider {}

#[async_trait::async_trait]
impl MachineInfoProvider for RmsMachineInfoProvider {
    fn validate_profile(&self, profile: &RackProfile) -> Result<(), MachineLocationError> {
        compute_node_identity_for_profile(profile)
            .map(|_| ())
            .map_err(MachineLocationError::new)
    }

    async fn get_machine_locations(
        &self,
        targets: Vec<MachineLocationTarget<'_>>,
    ) -> Result<Vec<MachineLocationObservation>, MachineLocationError> {
        let nodes = targets
            .into_iter()
            .map(machine_location_node_info)
            .collect::<Result<Vec<_>, _>>()?;

        let response = self
            .client
            .batch_get_node_device_info(rms::BatchGetNodeDeviceInfoRequest {
                nodes: Some(rms::NodeSet { nodes }),
            })
            .await
            .map_err(MachineLocationError::new)?;

        Ok(response
            .node_device_details
            .into_iter()
            .map(|details| MachineLocationObservation {
                node_id: details.node_id,
                slot_number: details.slot_number,
                tray_index: details.tray_index,
            })
            .collect())
    }
}

fn machine_location_node_info(
    target: MachineLocationTarget<'_>,
) -> Result<rms::NodeInfo, MachineLocationError> {
    let node_identity =
        compute_node_identity_for_profile(target.profile).map_err(MachineLocationError::new)?;

    let credentials = target.credentials.map(|credentials| match credentials {
        Credentials::UsernamePassword { username, password } => rms::Credentials {
            auth: Some(rms::credentials::Auth::UserPass(rms::UsernamePassword {
                username,
                password,
            })),
        },
    });

    let mut node = rms::NodeInfo {
        node_id: target.node_id,
        rack_id: target.rack_id.to_string(),
        bmc_endpoint: Some(rms::Endpoint {
            interface: Some(rms::NetworkInterface {
                ip_address: target.bmc_ip.to_string(),
                mac_address: target.bmc_mac.to_string(),
                host_name: None,
            }),
            port: 443,
            credentials,
        }),
        ..Default::default()
    };

    node_identity.apply_to_node_info(&mut node);

    Ok(node)
}

impl crate::rack_firmware_update_manager::sealed::Sealed for RmsRackFirmwareUpdateManager {}

#[async_trait::async_trait]
impl RackFirmwareUpdateManager for RmsRackFirmwareUpdateManager {
    async fn get_firmware_expectations(
        &self,
        request: RackFirmwareExpectationsRequest<'_>,
    ) -> Result<Vec<DeviceFirmwareExpectations>, ComponentManagerError> {
        self.read_firmware_expectations(request).await
    }

    async fn start_firmware_update(
        &self,
        request: RackFirmwareUpdateRequest<'_>,
    ) -> Result<FirmwareUpgradeJob, ComponentManagerError> {
        let started_at = chrono::Utc::now();
        let rack_id = request.rack_id.to_string();
        let machine_count = request.machines.len();
        let switch_count = request.switches.len();
        let firmware_type = firmware_type_for_profile(request.profile);
        let hardware_type = profile_hardware_type_wire_value(request.profile);

        let hardware_type = if hardware_type.trim().is_empty() {
            ANY_RACK_HARDWARE_TYPE.to_string()
        } else {
            hardware_type
        };

        tracing::info!(
            rack_id = %rack_id,
            firmware_type,
            hardware_type = %hardware_type,
            force_update = request.force_update,
            machine_count,
            switch_count,
            "Rack firmware object JSON apply starting",
        );

        let apply_request = rack_firmware_apply_request(&request, firmware_type, hardware_type)?;

        let response = self
            .client
            .apply_firmware_object(apply_request)
            .await
            .map_err(|error| match error {
                RackManagerError::ApiInvocationError(status)
                    if status.code() == tonic::Code::InvalidArgument =>
                {
                    ComponentManagerError::InvalidArgument(format!(
                        "failed to submit firmware object JSON apply to RMS: {status}"
                    ))
                }
                RackManagerError::ApiInvocationError(status) => ComponentManagerError::Internal(
                    format!("failed to submit firmware object JSON apply to RMS: {status}"),
                ),
                error => ComponentManagerError::Internal(format!(
                    "failed to submit firmware object JSON apply to RMS: {error}"
                )),
            })?;

        let job = rack_firmware_job_from_response(request, started_at, response)?;

        tracing::info!(
            rack_id = %rack_id,
            parent_job_id = ?job.job_id,
            object_id = ?job.firmware_id,
            machine_count,
            switch_count,
            "RMS firmware object JSON apply submitted",
        );

        Ok(finish_rack_firmware_job(job))
    }

    async fn get_firmware_update_status(
        &self,
        job: &FirmwareUpgradeJob,
    ) -> Result<FirmwareUpgradeJob, ComponentManagerError> {
        let mut updated = job.clone();

        for device in updated.all_devices_mut() {
            if device.status.is_terminal() {
                continue;
            }

            let Some(job_id) = device.job_id.clone() else {
                device.status = FirmwareProgressState::Failed;

                if device.error_message.is_none() {
                    device.error_message = Some("Device has no firmware job ID to poll".into());
                }

                continue;
            };

            let response = self
                .client
                .get_job_status(rms::GetJobStatusRequest {
                    job_id: job_id.clone(),
                    include_child_job_states: false,
                })
                .await;

            apply_rack_firmware_job_status_response(device, &job_id, response);
        }

        Ok(finish_rack_firmware_job(updated))
    }
}

fn rack_firmware_apply_request(
    request: &RackFirmwareUpdateRequest<'_>,
    firmware_type: &str,
    hardware_type: String,
) -> Result<rms::ApplyFirmwareObjectRequest, ComponentManagerError> {
    let mut nodes = Vec::with_capacity(request.machines.len() + request.switches.len());

    // Resolve every identity before dispatch so a mixed-device request
    // cannot submit a partial rack update.
    let compute_node_identity = if request.machines.is_empty() {
        None
    } else {
        Some(
            compute_node_identity_for_profile(request.profile).map_err(|error| {
                ComponentManagerError::InvalidArgument(format!(
                    "failed to resolve RMS compute descriptor: {error}"
                ))
            })?,
        )
    };

    let switch_node_identity = if request.switches.is_empty() {
        None
    } else {
        Some(
            switch_node_identity_for_profile(request.profile).map_err(|error| {
                ComponentManagerError::InvalidArgument(format!(
                    "failed to resolve RMS switch descriptor: {error}"
                ))
            })?,
        )
    };

    if let Some(node_identity) = &compute_node_identity {
        nodes.extend(
            request
                .machines
                .iter()
                .map(|device| build_new_node_info(request.rack_id, device, node_identity)),
        );
    }

    if let Some(node_identity) = &switch_node_identity {
        nodes.extend(
            request
                .switches
                .iter()
                .map(|device| build_new_node_info(request.rack_id, device, node_identity)),
        );
    }

    let (component_filters, node_descriptor_component_filters) =
        firmware_object_component_filters_for_node_identities(
            request.components,
            compute_node_identity
                .iter()
                .chain(switch_node_identity.iter()),
        );

    Ok(rms::ApplyFirmwareObjectRequest {
        rack_id: request.rack_id.to_string(),
        config_json: request.config_json.to_string(),
        access_token: Some(rms_access_token_or_noauth(request.access_token)),
        firmware_type: firmware_type.to_string(),
        hardware_type,
        nodes: Some(rms::NodeSet { nodes }),
        force_update: request.force_update,
        component_filters,
        node_descriptor_component_filters,
    })
}

fn rack_firmware_job_from_response(
    request: RackFirmwareUpdateRequest<'_>,
    started_at: chrono::DateTime<chrono::Utc>,
    response: rms::ApplyFirmwareObjectResponse,
) -> Result<FirmwareUpgradeJob, ComponentManagerError> {
    let batch_response = response.response.as_ref();

    let batch_status = batch_response
        .map(|batch_response| batch_response.status)
        .unwrap_or(rms::ReturnCode::Failure as i32);

    let batch_job_id = batch_response
        .map(|batch_response| batch_response.job_id.as_str())
        .unwrap_or_default();

    if batch_status != rms::ReturnCode::Success as i32
        && batch_job_id.is_empty()
        && response.jobs.is_empty()
    {
        let message = batch_response
            .map(|batch_response| batch_response.message.as_str())
            .unwrap_or_default();

        let message = if message.is_empty() {
            "RMS returned failure for ApplyFirmwareObject".to_string()
        } else {
            message.to_string()
        };

        return Err(ComponentManagerError::RejectedBeforeDispatch(message));
    }

    let parent_job_id = (!batch_job_id.is_empty()).then(|| batch_job_id.to_string());

    let child_jobs = response
        .jobs
        .iter()
        .map(|child| (child.node_id.clone(), child.job_id.clone()))
        .collect::<HashMap<_, _>>();

    let node_errors = batch_response
        .map(|batch_response| {
            batch_response
                .node_results
                .iter()
                .filter(|result| {
                    result.status != rms::ReturnCode::Success as i32
                        || !result.error_message.is_empty()
                })
                .map(|result| (result.node_id.clone(), result.error_message.clone()))
                .collect::<HashMap<_, _>>()
        })
        .unwrap_or_default();

    let batch_error = batch_response.and_then(|batch_response| {
        if batch_response.status == rms::ReturnCode::Success as i32
            || batch_response.message.is_empty()
        {
            None
        } else {
            Some(batch_response.message.clone())
        }
    });

    Ok(FirmwareUpgradeJob {
        job_id: parent_job_id.clone(),
        firmware_id: Some(response.object_id),
        started_at: Some(started_at),
        batch_job_ids: parent_job_id.iter().cloned().collect(),
        machines: request
            .machines
            .into_iter()
            .map(|device| {
                rack_firmware_device_status(
                    device,
                    parent_job_id.clone(),
                    &child_jobs,
                    &node_errors,
                    batch_error.as_deref(),
                )
            })
            .collect(),
        switches: request
            .switches
            .into_iter()
            .map(|device| {
                rack_firmware_device_status(
                    device,
                    parent_job_id.clone(),
                    &child_jobs,
                    &node_errors,
                    batch_error.as_deref(),
                )
            })
            .collect(),
        ..Default::default()
    })
}

fn rack_firmware_device_status(
    device: FirmwareUpgradeDeviceInfo,
    parent_job_id: Option<String>,
    child_jobs: &HashMap<String, String>,
    node_errors: &HashMap<String, String>,
    batch_error: Option<&str>,
) -> FirmwareUpgradeDeviceStatus {
    let mut status = FirmwareUpgradeDeviceStatus {
        node_id: device.node_id.clone(),
        mac: device.mac,
        bmc_ip: device.bmc_ip,
        status: FirmwareProgressState::InProgress,
        job_id: None,
        parent_job_id,
        error_message: None,
    };

    if let Some(error_message) = node_errors.get(&device.node_id) {
        status.status = FirmwareProgressState::Failed;
        status.error_message = Some(error_message.clone());
    } else if let Some(job_id) = child_jobs.get(&device.node_id) {
        status.job_id = Some(job_id.clone());
    } else {
        status.status = FirmwareProgressState::Failed;

        status.error_message = Some(
            batch_error
                .unwrap_or("RMS did not return a child firmware job for this device")
                .to_string(),
        );
    }

    status
}

fn finish_rack_firmware_job(mut job: FirmwareUpgradeJob) -> FirmwareUpgradeJob {
    let total = job.all_devices().count();

    let completed = job
        .all_devices()
        .filter(|device| device.status == FirmwareProgressState::Completed)
        .count();

    let failed = job
        .all_devices()
        .filter(|device| device.status == FirmwareProgressState::Failed)
        .count();

    let terminal = completed + failed;

    job.status = Some(if total > 0 && terminal < total {
        FirmwareProgressState::InProgress
    } else if failed > 0 {
        FirmwareProgressState::Failed
    } else {
        FirmwareProgressState::Completed
    });

    if total > 0 && terminal == total {
        job.completed_at.get_or_insert_with(chrono::Utc::now);
    } else {
        job.completed_at = None;
    }

    job
}

fn apply_rack_firmware_job_status_response(
    device: &mut FirmwareUpgradeDeviceStatus,
    job_id: &str,
    response: Result<rms::GetJobStatusResponse, RackManagerError>,
) {
    let response = match response {
        Ok(response) => response,
        Err(RackManagerError::ApiInvocationError(status))
            if status.code() == tonic::Code::NotFound =>
        {
            let message = if status.message().is_empty() {
                format!("RMS could not report status for firmware job {job_id}")
            } else {
                status.message().to_owned()
            };

            tracing::warn!(
                %job_id,
                error = %message,
                "RMS could not find the firmware job; retrying later",
            );

            device.error_message = Some(message);
            return;
        }
        Err(error) => {
            let error = carbide_rack::rack_manager_error("get_job_status", error);

            tracing::warn!(
                %job_id,
                error = %error,
                "Transient RMS firmware job polling error; retrying later",
            );

            device.error_message = Some(error.to_string());
            return;
        }
    };

    let Some(response) = select_firmware_job_status(response, job_id) else {
        tracing::warn!(%job_id, "RMS returned invalid firmware job status evidence; retrying later");

        device.error_message = Some(format!(
            "RMS could not report status for firmware job {job_id}"
        ));

        return;
    };

    if let Some(node_id) = response.node_id.filter(|node_id| !node_id.is_empty()) {
        device.node_id = node_id;
    }

    match rms::JobExecutionState::try_from(response.execution_state) {
        Ok(rms::JobExecutionState::Queued) => {
            device.status = FirmwareProgressState::Pending;
            device.error_message = None;
        }
        Ok(rms::JobExecutionState::Running) => {
            device.status = FirmwareProgressState::InProgress;
            device.error_message = None;
        }
        Ok(rms::JobExecutionState::Completed) => {
            device.status = FirmwareProgressState::Completed;
            device.error_message = None;
        }
        Ok(rms::JobExecutionState::Failed) => {
            device.status = FirmwareProgressState::Failed;

            device.error_message = Some(if response.error_message.is_empty() {
                response.state_description
            } else {
                response.error_message
            });
        }
        Ok(rms::JobExecutionState::Unspecified) | Err(_) => {
            tracing::warn!(
                %job_id,
                execution_state = response.execution_state,
                "RMS returned unknown firmware job state; keeping previous device status",
            );

            device.error_message = Some(format!(
                "Unknown RMS firmware job state {}",
                response.execution_state
            ));
        }
    }
}

/// RMS implementation of durable rack-level NVOS operations.
struct RmsNvosUpdateManager {
    instrumentation: carbide_instrument::Instrumentation,
    client: Arc<dyn RmsApi>,
}

impl crate::nvos_update_manager::sealed::Sealed for RmsNvosUpdateManager {}

#[async_trait::async_trait]
impl NvosUpdateManager for RmsNvosUpdateManager {
    async fn start_nvos_update(
        &self,
        request: NvosUpdateRequest<'_>,
    ) -> Result<NvosUpdateJob, ComponentManagerError> {
        let started_at = chrono::Utc::now();

        let switch_identity = switch_node_identity_for_profile(request.profile)
            .map_err(|error| ComponentManagerError::InvalidArgument(error.to_string()))?;

        let nodes = request
            .switches
            .iter()
            .map(|switch| build_new_node_info(request.rack_id, switch, &switch_identity))
            .collect();

        let hardware_type = profile_hardware_type_wire_value(request.profile);

        let hardware_type = if hardware_type.trim().is_empty() {
            ANY_RACK_HARDWARE_TYPE.to_string()
        } else {
            hardware_type
        };

        let response = self
            .client
            .apply_switch_system_image(rms::ApplySwitchSystemImageRequest {
                allow_onie_recovery: false,
                rack_id: request.rack_id.to_string(),
                config_json: request.config_json.to_string(),
                access_token: Some(rms_access_token_or_noauth(Some(request.access_token))),
                software_type: firmware_type_for_profile(request.profile).to_string(),
                hardware_type,
                nodes: Some(rms::NodeSet { nodes }),
            })
            .await
            .map_err(|error| match error {
                // RMS validates node descriptor support before creating a job,
                // so InvalidArgument is terminal for the submitted request.
                RackManagerError::ApiInvocationError(status)
                    if status.code() == tonic::Code::InvalidArgument =>
                {
                    ComponentManagerError::InvalidArgument(format!(
                        "failed to submit NVOS update to RMS: {status}"
                    ))
                }
                RackManagerError::ApiInvocationError(status) => ComponentManagerError::Internal(
                    format!("failed to submit NVOS update to RMS: {status}"),
                ),
                error => ComponentManagerError::Internal(format!(
                    "failed to submit NVOS update to RMS: {error}"
                )),
            })?;

        let batch_response = response.response.as_ref();

        let batch_status = batch_response
            .map(|batch_response| batch_response.status)
            .unwrap_or(rms::ReturnCode::Failure as i32);

        let batch_job_id = batch_response
            .map(|batch_response| batch_response.job_id.as_str())
            .unwrap_or_default();

        // A failed batch can still contain accepted jobs. Reject only responses
        // without a durable handle so accepted work remains pollable.
        if batch_status != rms::ReturnCode::Success as i32
            && batch_job_id.is_empty()
            && response.jobs.is_empty()
        {
            let message = batch_response
                .map(|batch_response| batch_response.message.as_str())
                .unwrap_or_default();

            let message = if message.is_empty() {
                "RMS returned failure for ApplySwitchSystemImage".to_string()
            } else {
                message.to_string()
            };

            return Err(ComponentManagerError::RejectedBeforeDispatch(message));
        }

        // RMS may return child handles, a parent handle, or both. Use the parent
        // when a switch has no child handle so every accepted job can be polled.
        let parent_job_id = (!batch_job_id.is_empty()).then(|| batch_job_id.to_string());

        let child_jobs = response
            .jobs
            .iter()
            .map(|child| (child.node_id.clone(), child.job_id.clone()))
            .collect::<HashMap<_, _>>();

        let switches: Vec<_> = request
            .switches
            .into_iter()
            .map(|switch| {
                let mut status = NvosUpdateSwitchStatus {
                    node_id: switch.node_id.clone(),
                    mac: switch.mac,
                    bmc_ip: switch.bmc_ip,
                    nvos_ip: switch.os_ip.unwrap_or_default(),
                    status: "pending".into(),
                    job_id: child_jobs
                        .get(&switch.node_id)
                        .cloned()
                        .or_else(|| parent_job_id.clone()),
                    error_message: None,
                    ..Default::default()
                };

                if status.job_id.is_none() {
                    status.status = "failed".into();
                    status.error_message =
                        Some("RMS did not return a switch system image job for this switch".into());
                }

                status
            })
            .collect();

        let total = switches.len();

        let failed = switches
            .iter()
            .filter(|switch| switch.status == "failed")
            .count();

        let all_failed = total > 0 && failed == total;

        Ok(NvosUpdateJob {
            request: None,
            job_id: parent_job_id,
            firmware_id: response.object_id,
            image_filename: response.image_filename,
            local_file_path: String::new(),
            version: None,
            status: Some(
                if total > failed {
                    "in_progress"
                } else if all_failed {
                    "failed"
                } else {
                    "completed"
                }
                .into(),
            ),
            started_at: Some(started_at),
            completed_at: all_failed.then(chrono::Utc::now),
            switches,
        })
    }

    async fn get_nvos_update_status(
        &self,
        job: &NvosUpdateJob,
    ) -> Result<NvosUpdateJob, ComponentManagerError> {
        let mut updated = job.clone();
        let parent_job_id = updated.job_id.clone();

        for switch in updated.all_switches_mut() {
            if matches!(switch.status.as_str(), "completed" | "failed") {
                continue;
            }

            let Some(job_id) = switch.job_id.clone().or_else(|| parent_job_id.clone()) else {
                switch.status = "failed".into();

                if switch.error_message.is_none() {
                    switch.error_message = Some("Switch has no NVOS job ID to poll".into());
                }

                continue;
            };

            let response = self
                .client
                .get_switch_system_image_job_status(rms::GetSwitchSystemImageJobStatusRequest {
                    job_id: job_id.clone(),
                })
                .await;

            apply_nvos_job_status_response(switch, &job_id, response);
        }

        let total = updated.all_switches().count();

        let completed = updated
            .all_switches()
            .filter(|switch| switch.status == "completed")
            .count();

        let failed = updated
            .all_switches()
            .filter(|switch| switch.status == "failed")
            .count();

        let terminal = completed + failed;

        updated.status = Some(
            if total > 0 && terminal < total {
                "in_progress"
            } else if failed > 0 {
                "failed"
            } else {
                "completed"
            }
            .into(),
        );

        if total > 0 && terminal == total {
            updated.completed_at.get_or_insert_with(chrono::Utc::now);
        } else {
            updated.completed_at = None;
        }

        Ok(updated)
    }

    async fn start_nvos_password_update(
        &self,
        rack_id: &RackId,
        profile: &RackProfile,
        switch_id: &SwitchId,
        nvos_ip: IpAddr,
        credentials: &Credentials,
    ) -> Result<String, ComponentManagerError> {
        let switch_identity = switch_node_identity_for_profile(profile)
            .map_err(|error| ComponentManagerError::InvalidArgument(error.to_string()))?;

        let Credentials::UsernamePassword { password, .. } = credentials;

        let mut node = rms::NodeInfo {
            node_id: switch_id.to_string(),
            rack_id: rack_id.to_string(),
            host_endpoint: Some(rms::Endpoint {
                interface: Some(rms::NetworkInterface {
                    ip_address: nvos_ip.to_string(),
                    ..Default::default()
                }),
                credentials: Some(credentials_to_rms(credentials)),
                ..Default::default()
            }),
            ..Default::default()
        };

        switch_identity.apply_to_node_info(&mut node);

        // RMS image work and job tracking are process-local. After an RMS
        // restart, sending the desired password as both the current and target
        // password is safe: RMS verifies it first, then uses the factory admin
        // credential only when recovery is needed.
        rms_ensure_switch_password_rotation(
            &self.instrumentation,
            self.client.as_ref(),
            node,
            credentials,
            password,
        )
        .await
    }

    async fn get_nvos_password_update_status(
        &self,
        job_id: &str,
    ) -> Result<SwitchPasswordRotationState, ComponentManagerError> {
        rms_get_switch_password_rotation_job_status(
            &self.instrumentation,
            self.client.as_ref(),
            job_id,
        )
        .await
    }
}

fn apply_nvos_job_status_response(
    switch: &mut NvosUpdateSwitchStatus,
    job_id: &str,
    response: Result<rms::GetSwitchSystemImageJobStatusResponse, RackManagerError>,
) {
    match response {
        Ok(response) if response.status == rms::ReturnCode::Success as i32 => {
            if !response.node_id.is_empty() {
                switch.node_id = response.node_id.clone();
            }

            match map_rms_switch_system_image_job_state(&response.state) {
                FirmwareState::Queued => {
                    switch.status = "pending".into();
                    switch.error_message = None;
                }
                FirmwareState::InProgress => {
                    switch.status = "in_progress".into();
                    switch.error_message = None;
                }
                FirmwareState::Completed => {
                    switch.status = "completed".into();
                    switch.error_message = None;
                }
                FirmwareState::Failed => {
                    switch.status = "failed".into();

                    switch.error_message = Some(if response.error_message.is_empty() {
                        response.message
                    } else {
                        response.error_message
                    });
                }
                FirmwareState::Unknown | FirmwareState::Verifying | FirmwareState::Cancelled => {
                    let state = response.state.to_ascii_lowercase();

                    tracing::warn!(
                        job_id = %job_id,
                        job_state = %state,
                        "RMS returned unknown switch system image job state; keeping previous status",
                    );

                    switch.error_message =
                        Some(format!("Unknown RMS switch image job state {}", state));
                }
            }
        }
        Ok(response) => {
            let message = if response.error_message.is_empty() {
                if response.message.is_empty() {
                    format!("RMS could not report status for NVOS job {}", job_id)
                } else {
                    response.message
                }
            } else {
                response.error_message
            };

            // RMS reports a missing process-local job as an ordinary failure
            // response. Its image outcome is unknown, so run password recovery.
            switch.status = "failed".into();
            switch.error_message = Some(message);
        }
        Err(RackManagerError::ApiInvocationError(status))
            if status.code() == tonic::Code::NotFound =>
        {
            switch.status = "failed".into();
            switch.error_message = Some(format!("RMS lost NVOS image job {job_id}"));
        }
        Err(error) => {
            let cause = match error {
                RackManagerError::ApiInvocationError(status) => status.to_string(),
                error => error.to_string(),
            };

            tracing::warn!(
                job_id = %job_id,
                error = %cause,
                "Transient RMS switch image job polling error; retrying later",
            );

            switch.error_message = Some(cause);
        }
    }
}

/// Creates the RMS implementation of durable rack-level NVOS operations.
pub fn rms_nvos_update_manager(
    client: Arc<dyn RmsApi>,
    instrumentation: carbide_instrument::Instrumentation,
) -> impl NvosUpdateManager {
    RmsNvosUpdateManager {
        client,
        instrumentation,
    }
}

/// Creates the RMS implementation of machine slot and tray discovery.
pub fn rms_machine_info_provider(client: Arc<dyn RmsApi>) -> impl MachineInfoProvider {
    RmsMachineInfoProvider { client }
}

/// Creates the RMS manager for durable firmware updates and passive manifest comparisons.
///
/// Comparison admits 256 total caller slots and sends at most 64 unique nodes
/// per RPC. Batches never mix roles, so one call can require six sequential RPCs.
/// One 30-second ceiling covers preparation, SDK connection setup and retries,
/// RPCs and projection. This bounds caller work; QA must assess full-rack latency.
/// It does not guarantee that every admitted device completes.
///
/// The manifest limit is 16 MiB. The rack ID, each filter and endpoint field
/// (including credentials), vendor/product family and descriptor key/value are
/// each limited to 1024 bytes. Filters and each attribute map allow 256 entries.
/// Filter text has a 64 KiB budget; all four profile attribute maps share another
/// 64 KiB text budget. These local admission limits do not guarantee that a
/// deployment's transport accepts the request; remote rejection is `ReadFailed`.
///
/// Each decoded reply allows 256 comparison records and 256 operation records.
/// Exceeding either limit makes that batch `LimitExceeded` before node scans.
/// Within those limits, invalid evidence for one node preserves healthy peers.
/// Each device allows 256 rows, 1024 bytes per retained field and 64 KiB of
/// retained metadata. Response limits apply after decoding and do not cap SDK
/// wire allocations.
pub fn rms_rack_firmware_update_manager(
    client: Arc<dyn RmsApi>,
    instrumentation: carbide_instrument::Instrumentation,
) -> impl RackFirmwareUpdateManager {
    RmsRackFirmwareUpdateManager {
        client,
        instrumentation,
    }
}

impl std::fmt::Debug for RmsBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RmsBackend")
            .field("client", &"<RmsApi>")
            .finish()
    }
}

impl RmsBackend {
    async fn firmware_trace_id(
        &self,
        bmc_mac: MacAddress,
        job: &RmsTrackedFirmwareJob,
    ) -> Option<trace_propagation::correlation::TraceId> {
        match db::direct_dispatch_rms_job::trace_id(&self.db, bmc_mac, job.kind(), job.job_id())
            .await
        {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!(%bmc_mac, error = %error, "Failed to read firmware log correlation");
                None
            }
        }
    }

    async fn poll_firmware_job(
        &self,
        bmc_mac: MacAddress,
        job: &RmsTrackedFirmwareJob,
    ) -> (FirmwareState, Option<String>) {
        let trace_id = self.firmware_trace_id(bmc_mac, job).await;
        trace_propagation::correlation::resume(trace_id, async {
            let outcome = query_tracked_firmware_job_status(
                &self.instrumentation,
                self.client.as_ref(),
                self.switch_system_image_client.as_deref(),
                job,
            )
            .await;
            self.finish_firmware_action(bmc_mac, job, outcome.0).await;
            outcome
        })
        .await
    }

    async fn finish_firmware_action(
        &self,
        bmc_mac: MacAddress,
        job: &RmsTrackedFirmwareJob,
        state: FirmwareState,
    ) {
        if matches!(
            state,
            FirmwareState::Completed | FirmwareState::Failed | FirmwareState::Cancelled
        ) && let Err(error) =
            db::direct_dispatch_rms_job::finish(&self.db, bmc_mac, job.kind(), job.job_id()).await
        {
            tracing::warn!(%bmc_mac, error = %error, "Failed to complete firmware log correlation");
        }
    }

    /// Creates an RMS backend whose diagnostic Events use the supplied destination.
    /// Retain its provider while backend requests can run.
    pub fn new(
        client: Arc<dyn RmsApi>,
        switch_system_image_client: Option<Arc<dyn RmsSwitchSystemImageStatusApi>>,
        db: PgPool,
        rack_profiles: Arc<RackProfileConfig>,
        _nvos_password_rotation_enabled: bool,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Self {
        Self {
            instrumentation,
            power_client: client.clone(),
            client,
            core_component_manager: None,
            switch_system_image_client,
            db,
            rack_profiles,
            firmware_jobs: Mutex::new(HashMap::new()),
            staged_firmware_objects: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn with_power_client(mut self, client: Arc<dyn RmsApi>) -> Self {
        self.power_client = client;
        self
    }

    /// Delegates compute AC cycles and all management-controller resets to Core.
    pub(crate) fn with_core_component_manager(
        mut self,
        manager: Option<Arc<crate::core_component_manager::CoreComponentManager>>,
    ) -> Self {
        self.core_component_manager = manager;
        self
    }

    /// Installs `jobs` as the full set of firmware jobs tracked for `bmc_mac`,
    /// in memory and in the database, so a status query still finds them after
    /// a nico-api restart. An empty set clears the switch.
    async fn track_switch_firmware_jobs(
        &self,
        bmc_mac: MacAddress,
        jobs: Vec<RmsTrackedFirmwareJob>,
    ) {
        let persisted: Vec<(RmsJobKind, String)> = jobs
            .iter()
            .map(|job| (job.kind(), job.job_id().to_owned()))
            .collect();
        if let Err(e) =
            db::direct_dispatch_rms_job::replace_firmware_jobs(&self.db, bmc_mac, &persisted).await
        {
            tracing::warn!(
                bmc_mac_address = %bmc_mac,
                error = %e,
                "failed to persist switch firmware job IDs to database"
            );
        }

        let mut firmware_jobs = self.firmware_jobs.lock().unwrap();
        if jobs.is_empty() {
            firmware_jobs.remove(&bmc_mac);
        } else {
            firmware_jobs.insert(bmc_mac, jobs);
        }
    }

    /// Adds `job` to the firmware jobs tracked for `bmc_mac`, replacing any job
    /// of the same kind, in memory and in the database.
    ///
    /// Reads the switch's current set rather than taking one from the caller,
    /// unlike [`Self::track_switch_firmware_jobs`]: a status poll that has been
    /// awaiting RMS holds a snapshot that a newer update for the same switch
    /// may already have replaced.
    async fn add_tracked_switch_firmware_job(
        &self,
        bmc_mac: MacAddress,
        job: RmsTrackedFirmwareJob,
    ) {
        if let Err(e) =
            db::direct_dispatch_rms_job::save(&self.db, bmc_mac, job.kind(), job.job_id()).await
        {
            tracing::warn!(
                bmc_mac_address = %bmc_mac,
                error = %e,
                "failed to persist switch firmware job ID to database"
            );
        }

        let mut firmware_jobs = self.firmware_jobs.lock().unwrap();
        let tracked = firmware_jobs.entry(bmc_mac).or_default();
        match tracked
            .iter_mut()
            .find(|existing| existing.kind() == job.kind())
        {
            Some(existing) => *existing = job,
            None => tracked.push(job),
        }
    }

    /// Records `error` as the outcome of the NVOS phase that follows
    /// `system_image_job`, and reports it.
    ///
    /// The phase is kept, holding the reason, so every later poll reports the
    /// failed firmware-object phase instead of the NVOS job's success alone. A
    /// newer update for this switch has its own phase, which this one does not
    /// overwrite: the failure is still reported, but it belongs to an update
    /// the switch has moved past.
    fn abandon_staged_firmware_object(
        &self,
        bmc_mac: MacAddress,
        system_image_job: &str,
        error: String,
    ) -> StagedFirmwareObjectOutcome {
        let mut staged = self.staged_firmware_objects.lock().unwrap();
        if staged
            .get(&bmc_mac)
            .is_some_and(|phase| phase.follows(system_image_job))
        {
            staged.insert(bmc_mac, StagedFirmwareObject::Failed(error.clone()));
        }
        StagedFirmwareObjectOutcome::Abandoned(error)
    }

    /// Advances the firmware-object apply staged for `endpoint`, submitting it
    /// once the NVOS job it waits on is terminal.
    ///
    /// `system_image_state` is that job's state, or `None` when the switch has
    /// no NVOS job left to sequence behind. An NVOS job that failed or was
    /// cancelled abandons the staged apply rather than upgrading the BMC out
    /// from under the NVOS version still running on the switch. Returns `None`
    /// when the switch has nothing staged.
    async fn advance_staged_firmware_object(
        &self,
        endpoint: &SwitchEndpoint,
        system_image_state: Option<FirmwareState>,
    ) -> Option<StagedFirmwareObjectOutcome> {
        let bmc_mac = endpoint.bmc_mac;
        let system_image_job = {
            let staged = self.staged_firmware_objects.lock().unwrap();
            match staged.get(&bmc_mac)? {
                // Terminal, and this is its only record, so keep reporting it.
                StagedFirmwareObject::Failed(error) => {
                    return Some(StagedFirmwareObjectOutcome::Abandoned(error.clone()));
                }
                // Another poll is already dispatching this apply.
                StagedFirmwareObject::Submitting { .. } => {
                    return Some(StagedFirmwareObjectOutcome::Waiting);
                }
                StagedFirmwareObject::Staged {
                    system_image_job, ..
                } => system_image_job.clone(),
            }
        };

        match system_image_state {
            Some(FirmwareState::Completed) => {}
            Some(FirmwareState::Failed | FirmwareState::Cancelled) => {
                return Some(
                    self.abandon_staged_firmware_object(
                        bmc_mac,
                        &system_image_job,
                        "firmware-object update was skipped because the NVOS update for this \
                     switch did not complete"
                            .to_owned(),
                    ),
                );
            }
            Some(_) => return Some(StagedFirmwareObjectOutcome::Waiting),
            None => {
                return Some(
                    self.abandon_staged_firmware_object(
                        bmc_mac,
                        &system_image_job,
                        "firmware-object update was not submitted: the NVOS job it waits on is \
                     no longer tracked"
                            .to_owned(),
                    ),
                );
            }
        }

        // Claim the dispatch by marking the phase in flight. Of two concurrent
        // polls only one replaces `Staged`, so the apply is submitted once, and
        // leaving the marker in place keeps the unfinished NVOS phase visible
        // to the other poll for the whole submission.
        let claimed = {
            let mut staged = self.staged_firmware_objects.lock().unwrap();
            let claimable = matches!(
                staged.get(&bmc_mac),
                Some(StagedFirmwareObject::Staged {
                    system_image_job: job,
                    ..
                }) if *job == system_image_job
            );
            if claimable {
                staged.insert(
                    bmc_mac,
                    StagedFirmwareObject::Submitting {
                        system_image_job: system_image_job.clone(),
                    },
                )
            } else {
                None
            }
        };
        let Some(StagedFirmwareObject::Staged {
            config_json,
            component_filters,
            options,
            trace_id,
            ..
        }) = claimed
        else {
            return Some(StagedFirmwareObjectOutcome::Waiting);
        };

        trace_propagation::correlation::resume(trace_id, async {
            let submitted = self
                .submit_staged_firmware_object(endpoint, &config_json, &component_filters, &options)
                .await;
            let job_id = match submitted {
                Ok(Some(job_id)) => job_id,
                Ok(None) => {
                    return Some(self.abandon_staged_firmware_object(
                    bmc_mac,
                    &system_image_job,
                    "RMS accepted the firmware-object update without a job id, so its progress \
                     cannot be tracked"
                        .to_owned(),
                ));
                }
                Err(error) => {
                    tracing::warn!(
                        bmc_mac_address = %bmc_mac,
                        %error,
                        "staged switch firmware-object update failed to submit"
                    );
                    return Some(self.abandon_staged_firmware_object(
                        bmc_mac,
                        &system_image_job,
                        error,
                    ));
                }
            };

            // Release the phase only while it is still the one this poll claimed.
            // A newer update for this switch owns its staged phase and its tracked
            // jobs now, and both of this poll's are stale.
            let released = {
                let staged = self.staged_firmware_objects.lock().unwrap();
                matches!(
                    staged.get(&bmc_mac),
                    Some(StagedFirmwareObject::Submitting {
                        system_image_job: job,
                    }) if *job == system_image_job
                )
            };
            if !released {
                tracing::warn!(
                    bmc_mac_address = %bmc_mac,
                    backend_job_id = %job_id,
                    "a newer switch update superseded this firmware-object update after RMS \
                     accepted it, so its job is not tracked"
                );
                return Some(StagedFirmwareObjectOutcome::Waiting);
            }

            tracing::info!(
                bmc_mac_address = %bmc_mac,
                backend_job_id = %job_id,
                "Submitted the staged switch firmware-object update after its NVOS job completed"
            );
            let job = RmsTrackedFirmwareJob::FirmwareObject(job_id);
            self.add_tracked_switch_firmware_job(bmc_mac, job.clone())
                .await;
            // Keep Submitting visible until both persisted and in-memory job
            // tracking include the follow-up job.
            {
                let mut staged = self.staged_firmware_objects.lock().unwrap();
                if matches!(
                    staged.get(&bmc_mac),
                    Some(StagedFirmwareObject::Submitting { system_image_job: current })
                        if *current == system_image_job
                ) {
                    staged.remove(&bmc_mac);
                }
            }
            Some(StagedFirmwareObjectOutcome::Submitted(job))
        })
        .await
    }

    /// Submits one staged firmware-object apply, returning its backend job id.
    ///
    /// `Ok(None)` means RMS accepted the apply but returned no job id, so there
    /// is nothing to poll.
    async fn submit_staged_firmware_object(
        &self,
        endpoint: &SwitchEndpoint,
        config_json: &str,
        component_filters: &[String],
        options: &FirmwareUpdateOptions,
    ) -> Result<Option<String>, String> {
        let macs = [endpoint.bmc_mac];
        let mut ids = resolve_switch_identities(&self.db, &macs)
            .await
            .map_err(|error| error.to_string())?;
        if !ids.contains_key(&endpoint.bmc_mac) {
            ids.extend(
                resolve_pre_ingestion_switch_identities(&self.db, &macs)
                    .await
                    .map_err(|error| error.to_string())?,
            );
        }
        let resolved = self.resolve_switch_or_power_shelf_node(
            &ids,
            endpoint.bmc_mac,
            SwitchOrPowerShelfRole::Switch,
        )?;

        let hostnames =
            resolve_switch_machine_interface_hostnames(&self.db, std::slice::from_ref(endpoint))
                .await
                .map_err(|error| error.to_string())?;
        let device = build_switch_node_info(
            endpoint,
            &resolved,
            hostnames.get(&endpoint.nvos_mac).cloned(),
        );

        let request = apply_firmware_object_request(
            device,
            &resolved,
            config_json,
            options,
            component_filters,
        )
        .map_err(|error| error.to_string())?;

        let response = red::instrumented(
            &self.instrumentation,
            "rms",
            "apply_firmware_object",
            self.client.apply_firmware_object(request),
        )
        .await
        .map_err(|error| error.to_string())?;

        let (success, error, job_id) =
            summarize_firmware_object_apply_response(response, &resolved.identity.node_id);
        if success {
            Ok(job_id)
        } else {
            Err(error.unwrap_or_else(|| "RMS switch firmware-object update failed".to_owned()))
        }
    }

    /// Resolves and submits reset targets, recording accepted jobs by device and action.
    async fn submit_switch_reset_batch(
        &self,
        endpoints: &[SwitchEndpoint],
        job_kind: RmsJobKind,
        domain_name: Option<&str>,
    ) -> Result<Vec<SwitchResetResponse>, ComponentManagerError> {
        if endpoints.is_empty() {
            return Err(ComponentManagerError::InvalidArgument(
                "switch reset requires at least one endpoint".into(),
            ));
        }
        if job_kind == RmsJobKind::SwitchSdnFactoryReset
            && domain_name.is_some_and(|domain| domain.trim().is_empty())
        {
            return Err(ComponentManagerError::InvalidArgument(
                "SDN certificate domain must be non-empty when supplied".into(),
            ));
        }

        let macs: Vec<_> = endpoints.iter().map(|endpoint| endpoint.bmc_mac).collect();
        let mut identities = resolve_switch_identities(&self.db, &macs).await?;
        let pre_ingestion_macs: Vec<_> = macs
            .into_iter()
            .filter(|mac| !identities.contains_key(mac))
            .collect();
        identities
            .extend(resolve_pre_ingestion_switch_identities(&self.db, &pre_ingestion_macs).await?);
        let hostnames = resolve_switch_machine_interface_hostnames(&self.db, endpoints).await?;

        let mut switches = Vec::with_capacity(endpoints.len());
        let mut responses = Vec::with_capacity(endpoints.len());
        for endpoint in endpoints {
            let resolved = match self.resolve_switch_or_power_shelf_node(
                &identities,
                endpoint.bmc_mac,
                SwitchOrPowerShelfRole::Switch,
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    responses.push(SwitchResetResponse {
                        result: SwitchComponentResult {
                            bmc_mac: endpoint.bmc_mac,
                            success: false,
                            error: Some(ComponentManagerError::RejectedBeforeDispatch(error)),
                        },
                        parent_job_id: None,
                    });
                    continue;
                }
            };
            let node = build_switch_node_info(
                endpoint,
                &resolved,
                hostnames.get(&endpoint.nvos_mac).cloned(),
            );
            switches.push((endpoint.bmc_mac, node));
        }
        if switches.is_empty() {
            return Ok(responses);
        }

        let submitted_macs: Vec<_> = switches.iter().map(|(bmc_mac, _)| *bmc_mac).collect();
        let submission = rms_batch_reset_switch(
            &self.instrumentation,
            self.client.as_ref(),
            switches,
            job_kind,
            domain_name,
        )
        .await;
        match submission {
            Ok(submitted) => responses.extend(submitted),
            Err(error) => {
                for bmc_mac in submitted_macs {
                    responses.push(SwitchResetResponse {
                        result: SwitchComponentResult {
                            bmc_mac,
                            success: false,
                            error: Some(error.clone()),
                        },
                        parent_job_id: None,
                    });
                }
            }
        }
        for response in &mut responses {
            let result = &mut response.result;
            let bmc_mac = result.bmc_mac;
            if result.success {
                // Only accepted switches replace their previous job references.
                let saved = match response.parent_job_id.as_deref() {
                    Some(parent_job_id) => db::direct_dispatch_rms_job::save(
                        &self.db,
                        bmc_mac,
                        job_kind,
                        parent_job_id,
                    )
                    .await
                    .map_err(|error| {
                        tracing::error!(
                            %bmc_mac,
                            rms_job_id = %parent_job_id,
                            %error,
                            "could not record component reset job"
                        );
                        ComponentManagerError::OperationOutcomeUnknown(format!(
                            "RMS accepted the reset but NICo could not record its reference: {error}; do not automatically resubmit"
                        ))
                    }),
                    None => Err(ComponentManagerError::OperationOutcomeUnknown(
                        "RMS accepted the reset but returned no job reference".into(),
                    )),
                };
                if let Err(error) = saved {
                    result.success = false;
                    result.error = Some(error);
                }
            }
        }
        Ok(responses)
    }

    async fn get_component_reset_status(
        &self,
        bmc_macs: &[MacAddress],
        job_kind: RmsJobKind,
    ) -> Result<Vec<ComponentResetStatus>, ComponentManagerError> {
        if bmc_macs.is_empty() {
            return Ok(Vec::new());
        }
        let switch_ids: HashMap<_, _> = db::switch::find_ids_by_bmc_macs(&self.db, bmc_macs)
            .await
            .map_err(|error| {
                ComponentManagerError::Internal(format!(
                    "failed to resolve switch reset identities: {error}"
                ))
            })?
            .into_iter()
            .map(|row| (row.bmc_mac_address, row.id))
            .collect();

        let mut statuses = Vec::with_capacity(bmc_macs.len());
        for &bmc_mac in bmc_macs {
            let state = self
                .get_reset_status_for_switch(bmc_mac, switch_ids.get(&bmc_mac).copied(), job_kind)
                .await;
            statuses.push(ComponentResetStatus { bmc_mac, state });
        }
        Ok(statuses)
    }

    /// Reads one stored reset reference and observes only this switch's RMS child.
    async fn get_reset_status_for_switch(
        &self,
        bmc_mac: MacAddress,
        switch_id: Option<SwitchId>,
        job_kind: RmsJobKind,
    ) -> Result<ComponentResetState, ComponentManagerError> {
        let parent_job_id = db::direct_dispatch_rms_job::get(&self.db, bmc_mac, job_kind)
            .await
            .map_err(|error| ComponentManagerError::Internal(error.to_string()))?
            .ok_or_else(|| {
                ComponentManagerError::NotFound(
                    "NICo has no tracked reset for this device and action".into(),
                )
            })?;
        let job_labels = job_kind.to_labels()?;
        let trace_id = match db::direct_dispatch_rms_job::trace_id(
            &self.db,
            bmc_mac,
            job_kind,
            &parent_job_id,
        )
        .await
        {
            Ok(trace_id) => trace_id,
            Err(error) => {
                tracing::warn!(%bmc_mac, error = %error, "Failed to read reset log correlation");
                None
            }
        };
        let jobs = trace_propagation::correlation::resume(
            trace_id,
            rms_get_switch_job_tree(
                &self.instrumentation,
                self.client.as_ref(),
                job_labels,
                &parent_job_id,
            ),
        )
        .await?;
        let parent = jobs
            .iter()
            .find(|job| job.job_id == parent_job_id)
            .ok_or_else(|| {
                ComponentManagerError::OperationOutcomeUnknown(format!(
                    "RMS returned no state for {} job {parent_job_id}",
                    job_labels.operation
                ))
            })?;
        let mac_node_id = bmc_mac.to_string();
        let switch_node_id = switch_id.map(|id| id.to_string());
        // Pre-ingestion jobs retain the MAC node ID after NICo ingests the
        // switch. Match only this device's direct child; peers may still be
        // running or may have failed independently of this reset.
        let mut children = jobs.iter().filter(|job| {
            let belongs_to_batch = job.parent_job_id.as_deref() == Some(parent_job_id.as_str())
                || parent.child_job_ids.contains(&job.job_id);
            let matches_switch = job.node_id.as_deref().is_some_and(|node_id| {
                node_id == mac_node_id || Some(node_id) == switch_node_id.as_deref()
            });
            job.job_id != parent_job_id && belongs_to_batch && matches_switch
        });
        let child = children.next().ok_or_else(|| {
            ComponentManagerError::OperationOutcomeUnknown(format!(
                "RMS returned no {} child for switch {bmc_mac} in job {parent_job_id}",
                job_labels.operation
            ))
        })?;
        if children.next().is_some() {
            return Err(ComponentManagerError::OperationOutcomeUnknown(format!(
                "RMS returned multiple {} children for switch {bmc_mac} in job {parent_job_id}",
                job_labels.operation
            )));
        }
        match rms::JobExecutionState::try_from(child.execution_state) {
            Ok(rms::JobExecutionState::Queued) => Ok(ComponentResetState::Queued),
            Ok(rms::JobExecutionState::Running) => Ok(ComponentResetState::InProgress),
            Ok(rms::JobExecutionState::Completed) => Ok(ComponentResetState::Completed),
            Ok(rms::JobExecutionState::Failed) => Ok(ComponentResetState::Failed(
                rms_switch_job_failure(job_labels, child),
            )),
            Ok(rms::JobExecutionState::Unspecified) | Err(_) => {
                Err(ComponentManagerError::OperationOutcomeUnknown(format!(
                    "RMS {} child {} returned unknown execution state {}",
                    job_labels.operation, child.job_id, child.execution_state
                )))
            }
        }
    }

    fn rack_profile<'a>(
        &'a self,
        identity: &RmsIdentity,
    ) -> Result<&'a RackProfile, ComponentManagerError> {
        let Some(rack_profile_id) = &identity.rack_profile_id else {
            return Err(ComponentManagerError::InvalidArgument(format!(
                "rack {} has no rack_profile_id for RMS node descriptor resolution",
                identity.rack_id
            )));
        };

        self.rack_profiles
            .get(rack_profile_id.as_str())
            .ok_or_else(|| {
                ComponentManagerError::InvalidArgument(format!(
                    "rack profile {} is not configured for RMS node descriptor resolution",
                    rack_profile_id
                ))
            })
    }

    fn resolve_switch_or_power_shelf_node<'a>(
        &self,
        identities: &'a HashMap<MacAddress, RmsIdentity>,
        device_mac: MacAddress,
        role: SwitchOrPowerShelfRole,
    ) -> Result<ResolvedRmsNode<'a>, String> {
        let Some(identity) = identities.get(&device_mac) else {
            return Err(RMS_IDENTITY_LOOKUP_ERROR.to_owned());
        };

        let profile = self
            .rack_profile(identity)
            .map_err(|error| error.to_string())?;

        let node_identity = match role {
            SwitchOrPowerShelfRole::PowerShelf => power_shelf_node_identity_for_profile(profile),
            SwitchOrPowerShelfRole::Switch => switch_node_identity_for_profile(profile),
        }
        .map_err(|error| error.to_string())?;

        Ok(ResolvedRmsNode {
            identity,
            node_identity,
        })
    }

    fn resolve_compute_node<'a>(
        &self,
        identity: &'a ComputeTrayRmsIdentity,
    ) -> Result<ResolvedRmsNode<'a>, String> {
        let profile = self
            .rack_profile(&identity.identity)
            .map_err(|error| error.to_string())?;

        let node_identity =
            compute_node_identity_for_profile(profile).map_err(|error| error.to_string())?;

        Ok(ResolvedRmsNode {
            identity: &identity.identity,
            node_identity,
        })
    }

    async fn resolve_scale_up_fabric_nodes(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<rms::NodeInfo>, ComponentManagerError> {
        let macs: Vec<MacAddress> = endpoints.iter().map(|endpoint| endpoint.bmc_mac).collect();

        let identities = resolve_switch_identities(&self.db, &macs).await?;

        let hostnames = resolve_switch_machine_interface_hostnames(&self.db, endpoints).await?;

        let mut nodes = Vec::with_capacity(endpoints.len());

        for endpoint in endpoints {
            let resolved = self
                .resolve_switch_or_power_shelf_node(
                    &identities,
                    endpoint.bmc_mac,
                    SwitchOrPowerShelfRole::Switch,
                )
                .map_err(ComponentManagerError::Internal)?;

            nodes.push(build_switch_node_info(
                endpoint,
                &resolved,
                hostnames.get(&endpoint.nvos_mac).cloned(),
            ));
        }

        Ok(nodes)
    }

    async fn resolve_switch_certificate_nodes(
        &self,
        endpoints: &[SwitchCertificateEndpoint],
    ) -> Result<Vec<rms::NodeInfo>, ComponentManagerError> {
        let macs = endpoints
            .iter()
            .map(|endpoint| endpoint.bmc_mac)
            .collect::<Vec<_>>();

        let identities = resolve_switch_identities(&self.db, &macs).await?;
        let mut nodes = Vec::with_capacity(endpoints.len());

        for endpoint in endpoints {
            let resolved = self
                .resolve_switch_or_power_shelf_node(
                    &identities,
                    endpoint.bmc_mac,
                    SwitchOrPowerShelfRole::Switch,
                )
                .map_err(ComponentManagerError::Internal)?;

            nodes.push(build_switch_certificate_node_info(endpoint, &resolved));
        }

        Ok(nodes)
    }
}

/// Resolve power shelf MAC addresses to RMS identities via the api-db layer.
async fn resolve_power_shelf_identities(
    db: impl DbReader<'_>,
    macs: &[MacAddress],
) -> Result<HashMap<MacAddress, RmsIdentity>, ComponentManagerError> {
    let rows = db::power_shelf::find_rms_identities_by_macs(db, macs)
        .await
        .map_err(|e| {
            ComponentManagerError::Internal(format!(
                "failed to resolve power shelf RMS identities: {e}"
            ))
        })?;

    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        let Some(rack_id) = row.rack_id else {
            tracing::warn!(bmc_mac_address = %row.bmc_mac_address, "power shelf has no rack_id, skipping");
            continue;
        };
        map.insert(
            row.bmc_mac_address,
            RmsIdentity {
                node_id: row.id,
                rack_id: rack_id.to_string(),
                rack_profile_id: row.rack_profile_id,
            },
        );
    }
    Ok(map)
}

/// Resolve RMS identities for pre-ingestion (row-less) power shelves from the
/// expected inventory, keyed by PMC MAC.
///
/// Every power shelf is rack-scale (RMS-managed), so its expected record is
/// expected to declare a `rack_id`; that rack is required to build the RMS node
/// descriptor. A record missing a `rack_id` is a misconfiguration and is omitted
/// here, surfacing as an identity-lookup error at dispatch. The PMC MAC doubles
/// as the RMS node id because no power shelf id exists yet — RMS treats `node_id`
/// as an opaque string and the request also carries the full node descriptor and
/// endpoints. Mirrors `resolve_pre_ingestion_switch_identities`.
async fn resolve_pre_ingestion_power_shelf_identities(
    db: impl DbReader<'_>,
    macs: &[MacAddress],
) -> Result<HashMap<MacAddress, RmsIdentity>, ComponentManagerError> {
    if macs.is_empty() {
        return Ok(HashMap::new());
    }

    let rows = db::expected_power_shelf::find_rms_identities_by_bmc_macs(db, macs)
        .await
        .map_err(|e| {
            ComponentManagerError::Internal(format!(
                "failed to resolve pre-ingestion power shelf RMS identities: {e}"
            ))
        })?;

    Ok(rows
        .into_iter()
        .map(|row| (row.bmc_mac_address, row.into()))
        .collect())
}

/// Resolved RMS identity for a compute tray, keyed by BMC IP.
struct ComputeTrayRmsIdentity {
    identity: RmsIdentity,
    bmc_mac: MacAddress,
}

/// `ComputeTrayIdentityLookup` keeps every current BMC IP owner alongside the
/// identities eligible for RMS. A machine without a rack still owns its IP,
/// so RMS operations must check ownership before using expected inventory.
struct ComputeTrayIdentityLookup {
    /// Rack-associated identities accepted by the existing RMS operations.
    rms_identities: HashMap<IpAddr, ComputeTrayRmsIdentity>,
    /// Current BMC MAC for each occupied IP, including machines without a rack.
    current_owners: HashMap<IpAddr, MacAddress>,
}

impl ComputeTrayIdentityLookup {
    /// `check_owner` rejects a different known MAC because the IP may have
    /// changed owners since the endpoint was collected. A matching or unknown
    /// owner is allowed; a matching owner without a rack can still use expected
    /// inventory for its RMS identity.
    fn check_owner(&self, endpoint: &ComputeTrayEndpoint) -> Result<(), String> {
        if let Some(owner_mac) = self.current_owners.get(&endpoint.bmc_ip)
            && *owner_mac != endpoint.bmc_mac
        {
            return Err(format!(
                "RMS compute identity for BMC IP {} has MAC {}, expected {}",
                endpoint.bmc_ip, owner_mac, endpoint.bmc_mac
            ));
        }

        Ok(())
    }
}

/// A row-less compute tray has no machine id; like a pre-ingestion switch its
/// BMC MAC is the opaque RMS `node_id` (RMS treats it as a string, and the
/// request also carries the full node descriptor and BMC endpoint). The wrapper
/// retains the BMC MAC so callers can key results by device.
impl From<db::expected_machine::PreIngestionComputeRmsIdentity> for ComputeTrayRmsIdentity {
    fn from(row: db::expected_machine::PreIngestionComputeRmsIdentity) -> Self {
        Self {
            identity: RmsIdentity {
                node_id: row.bmc_mac_address.to_string(),
                rack_id: row.rack_id.to_string(),
                rack_profile_id: row.rack_profile_id,
            },
            bmc_mac: row.bmc_mac_address,
        }
    }
}

/// `resolve_compute_tray_identities` loads BMC IP owners and eligible RMS
/// identities, retaining owners whose machine has no `rack_id`.
async fn resolve_compute_tray_identities(
    db: impl DbReader<'_>,
    bmc_ips: &[IpAddr],
) -> Result<ComputeTrayIdentityLookup, ComponentManagerError> {
    let rows = db::machine::find_rms_identities_by_bmc_ips(db, bmc_ips)
        .await
        .map_err(|e| {
            ComponentManagerError::Internal(format!(
                "failed to resolve compute tray RMS identities: {e}"
            ))
        })?;

    let mut rms_identities = HashMap::with_capacity(rows.len());
    let mut current_owners = HashMap::with_capacity(rows.len());
    for row in rows {
        current_owners.insert(row.bmc_ip, row.bmc_mac_address);
        let Some(rack_id) = row.rack_id else {
            tracing::warn!(bmc_ip_address = %row.bmc_ip, "compute tray has no rack_id, skipping");
            continue;
        };
        rms_identities.insert(
            row.bmc_ip,
            ComputeTrayRmsIdentity {
                identity: RmsIdentity {
                    node_id: row.id,
                    rack_id: rack_id.to_string(),
                    rack_profile_id: row.rack_profile_id,
                },
                bmc_mac: row.bmc_mac_address,
            },
        );
    }
    Ok(ComputeTrayIdentityLookup {
        rms_identities,
        current_owners,
    })
}

/// Resolve switch MAC addresses to RMS identities via the api-db layer.
async fn resolve_switch_identities(
    db: impl DbReader<'_>,
    macs: &[MacAddress],
) -> Result<HashMap<MacAddress, RmsIdentity>, ComponentManagerError> {
    let rows = db::switch::find_rms_identities_by_macs(db, macs)
        .await
        .map_err(|e| {
            ComponentManagerError::Internal(format!("failed to resolve switch RMS identities: {e}"))
        })?;

    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        let Some(rack_id) = row.rack_id else {
            tracing::warn!(bmc_mac_address = %row.bmc_mac_address, "switch has no rack_id, skipping");
            continue;
        };
        map.insert(
            row.bmc_mac_address,
            RmsIdentity {
                node_id: row.id,
                rack_id: rack_id.to_string(),
                rack_profile_id: row.rack_profile_id,
            },
        );
    }
    Ok(map)
}

/// Resolve RMS identities from expected switch inventory, keyed by BMC MAC.
///
/// Every switch is rack-scale (RMS-managed), so its expected record is expected
/// to declare a `rack_id`; that rack is required to build the RMS node
/// descriptor. A record missing a `rack_id` is a misconfiguration and is
/// omitted here, surfacing as an identity-lookup error at dispatch. The BMC MAC
/// doubles as the RMS node id for this fallback — RMS treats
/// `node_id` as an opaque string and the request also carries the full node
/// descriptor and endpoints. Mirrors `resolve_pre_ingestion_compute_identities`.
async fn resolve_pre_ingestion_switch_identities(
    db: &PgPool,
    macs: &[MacAddress],
) -> Result<HashMap<MacAddress, RmsIdentity>, ComponentManagerError> {
    if macs.is_empty() {
        return Ok(HashMap::new());
    }

    let rows = db::expected_switch::find_rms_identities_by_bmc_macs(db, macs)
        .await
        .map_err(|e| {
            ComponentManagerError::Internal(format!(
                "failed to resolve pre-ingestion switch RMS identities: {e}"
            ))
        })?;

    Ok(rows
        .into_iter()
        .map(|row| (row.bmc_mac_address, row.into()))
        .collect())
}

/// Resolve certificate identities from managed switches, then expected inventory
/// for unresolved MACs.
async fn resolve_switch_certificate_identities(
    db: &PgPool,
    macs: &[MacAddress],
) -> Result<HashMap<MacAddress, RmsIdentity>, ComponentManagerError> {
    let mut identities = resolve_switch_identities(db, macs).await?;
    let unresolved: Vec<_> = macs
        .iter()
        .copied()
        .filter(|mac| !identities.contains_key(mac))
        .collect();
    identities.extend(resolve_pre_ingestion_switch_identities(db, &unresolved).await?);
    Ok(identities)
}

fn to_rms_power_operation(action: PowerAction) -> Result<i32, ComponentManagerError> {
    match action {
        PowerAction::On => Ok(rms::PowerOperation::On as i32),
        PowerAction::GracefulShutdown => Ok(rms::PowerOperation::Off as i32),
        PowerAction::ForceOff => Ok(rms::PowerOperation::ForceOff as i32),
        PowerAction::GracefulRestart => Ok(rms::PowerOperation::GracefulRestart as i32),
        PowerAction::ForceRestart => Ok(rms::PowerOperation::ForceRestart as i32),
        PowerAction::AcPowercycle => Err(ComponentManagerError::Unsupported(
            "RMS power control does not support AC power cycle".into(),
        )),
    }
}

/// Accepts exactly one record for the requested job, regardless of response order.
/// Child or unrelated records cannot establish the requested job's completion.
fn select_firmware_job_status(
    response: rms::GetJobStatusResponse,
    job_id: &str,
) -> Option<rms::JobStatus> {
    let mut matches = response
        .job_states
        .into_iter()
        .filter(|job| job.job_id == job_id);

    let job = matches.next()?;

    if matches.next().is_some() {
        return None;
    }

    Some(job)
}

fn map_rms_firmware_job_state(state: i32) -> FirmwareState {
    match rms::JobExecutionState::try_from(state) {
        Ok(rms::JobExecutionState::Queued) => FirmwareState::Queued,
        Ok(rms::JobExecutionState::Running) => FirmwareState::InProgress,
        Ok(rms::JobExecutionState::Completed) => FirmwareState::Completed,
        Ok(rms::JobExecutionState::Failed) => FirmwareState::Failed,
        _ => FirmwareState::Unknown,
    }
}

fn map_rms_switch_system_image_job_state(state: &str) -> FirmwareState {
    match state.to_ascii_lowercase().as_str() {
        "queued" | "pending" => FirmwareState::Queued,
        "running" | "in_progress" | "active" => FirmwareState::InProgress,
        "verifying" | "verify" | "validating" | "validation" => FirmwareState::Verifying,
        "completed" | "success" | "done" => FirmwareState::Completed,
        "failed" | "error" => FirmwareState::Failed,
        "cancelled" | "canceled" => FirmwareState::Cancelled,
        _ => FirmwareState::Unknown,
    }
}

fn aggregate_firmware_job_states(states: &[FirmwareState]) -> FirmwareState {
    if states.is_empty() {
        return FirmwareState::Unknown;
    }
    if states.contains(&FirmwareState::Failed) {
        return FirmwareState::Failed;
    }
    if states.contains(&FirmwareState::Cancelled) {
        return FirmwareState::Cancelled;
    }
    if states.contains(&FirmwareState::InProgress) {
        return FirmwareState::InProgress;
    }
    if states.contains(&FirmwareState::Verifying) {
        return FirmwareState::Verifying;
    }
    if states.contains(&FirmwareState::Queued) {
        return FirmwareState::Queued;
    }
    if states.contains(&FirmwareState::Unknown) {
        return FirmwareState::Unknown;
    }
    if states
        .iter()
        .all(|state| *state == FirmwareState::Completed)
    {
        FirmwareState::Completed
    } else {
        FirmwareState::Unknown
    }
}

/// Default BMC HTTPS port used when populating `rms::Endpoint` for power
/// shelves. Mirrors the value used by `crate::power_shelf_controller::maintenance`.
const POWER_SHELF_BMC_PORT: u32 = 443;

/// Build the `rms::NodeInfo` describing a power shelf for batch power and
/// firmware requests. These RPCs require BMC connection details inline;
/// power shelves do not expose a host endpoint.
fn build_power_shelf_node_info(
    ep: &PowerShelfEndpoint,
    resolved: &ResolvedRmsNode<'_>,
) -> rms::NodeInfo {
    let mut node = rms::NodeInfo {
        additional_host_endpoints: Vec::new(),
        node_id: resolved.identity.node_id.clone(),
        rack_id: resolved.identity.rack_id.clone(),
        r#type: None,
        bmc_endpoint: Some(rms::Endpoint {
            interface: Some(rms::NetworkInterface {
                ip_address: ep.pmc_ip.to_string(),
                mac_address: ep.pmc_mac.to_string(),
                host_name: None,
            }),
            port: POWER_SHELF_BMC_PORT,
            credentials: Some(credentials_to_rms(&ep.pmc_credentials)),
        }),
        host_endpoint: None,
        node_descriptor: None,
    };

    resolved.node_identity.apply_to_node_info(&mut node);

    node
}

#[async_trait::async_trait]
impl PowerShelfManager for RmsBackend {
    async fn reset_bmc(
        &self,
        endpoints: &[BmcEndpoint],
    ) -> Result<Vec<BmcOperationResult>, ComponentManagerError> {
        self.core_component_manager
            .as_ref()
            .ok_or_else(|| {
                ComponentManagerError::Unsupported(
                    "BMC reset requires the Core Redfish manager".into(),
                )
            })?
            .reset_bmc(endpoints)
            .await
    }

    fn firmware_inventory_source(&self) -> Option<FirmwareInventorySource> {
        Some(FirmwareInventorySource::Rms)
    }

    async fn get_firmware_inventory(
        &self,
        endpoints: &[PowerShelfEndpoint],
    ) -> Result<Vec<ComponentFirmwareInventoryResult>, ComponentManagerError> {
        self.read_power_shelf_firmware(endpoints).await
    }

    fn power_state_source(&self) -> Option<crate::component_common::PowerStateSource> {
        Some(crate::component_common::PowerStateSource::Rms)
    }

    fn name(&self) -> &str {
        "rms"
    }

    fn firmware_job_source(&self) -> Option<FirmwareJobSource> {
        Some(FirmwareJobSource::Rms)
    }

    #[instrument(skip(self, macs), fields(backend = "rms"))]
    async fn get_firmware_jobs(
        &self,
        macs: &[MacAddress],
    ) -> Result<Vec<ComponentFirmwareJobsResult>, ComponentManagerError> {
        let deadline = Instant::now() + firmware_jobs::READ_TIMEOUT;
        self.observe_firmware_jobs(macs, false, deadline).await
    }

    fn supports_firmware_object_json(&self) -> bool {
        true
    }

    #[instrument(skip(self), fields(backend = "rms"))]
    async fn power_control(
        &self,
        endpoints: &[PowerShelfEndpoint],
        action: PowerAction,
    ) -> Result<Vec<PowerShelfComponentResult>, ComponentManagerError> {
        let operation = to_rms_power_operation(action)?;
        let macs: Vec<MacAddress> = endpoints.iter().map(|ep| ep.pmc_mac).collect();
        let mut ids = resolve_power_shelf_identities(&self.db, &macs).await?;
        // Power shelves with no `power_shelves` row yet (pre-ingestion) fall back
        // to the expected inventory keyed by PMC MAC. Every power shelf is
        // rack-scale, so a declared rack_id is expected; the PMC MAC doubles as
        // the RMS node id since no power shelf id exists.
        let pre_ingestion_macs: Vec<MacAddress> = macs
            .iter()
            .copied()
            .filter(|m| !ids.contains_key(m))
            .collect();
        ids.extend(
            resolve_pre_ingestion_power_shelf_identities(&self.db, &pre_ingestion_macs).await?,
        );
        let mut results = Vec::with_capacity(endpoints.len());

        for ep in endpoints {
            let resolved = match self.resolve_switch_or_power_shelf_node(
                &ids,
                ep.pmc_mac,
                SwitchOrPowerShelfRole::PowerShelf,
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    results.push(PowerShelfComponentResult {
                        pmc_mac: ep.pmc_mac,
                        success: false,
                        error: Some(error),
                    });
                    continue;
                }
            };

            let device = build_power_shelf_node_info(ep, &resolved);

            let request = rms::BatchSetPowerStateRequest {
                nodes: Some(rms::NodeSet {
                    nodes: vec![device],
                }),
                operation,
            };

            match red::instrumented(
                &self.instrumentation,
                "rms",
                "batch_set_power_state",
                self.power_client.batch_set_power_state(request),
            )
            .await
            {
                Ok(response) => {
                    let (success, error) =
                        summarize_power_batch(response.response.unwrap_or_default());
                    results.push(PowerShelfComponentResult {
                        pmc_mac: ep.pmc_mac,
                        success,
                        error,
                    });
                }
                Err(e) => {
                    tracing::warn!(
                        pmc_mac_address = %ep.pmc_mac,
                        error = %e,
                        "RMS power control failed for power shelf"
                    );
                    results.push(PowerShelfComponentResult {
                        pmc_mac: ep.pmc_mac,
                        success: false,
                        error: Some(e.to_string()),
                    });
                }
            }
        }

        Ok(results)
    }

    #[instrument(skip(self, target_version, options), fields(backend = "rms", force_update = options.force_update))]
    async fn update_firmware(
        &self,
        endpoints: &[PowerShelfEndpoint],
        target_version: &str,
        components: &[PowerShelfComponent],
        options: &FirmwareUpdateOptions,
    ) -> Result<Vec<PowerShelfComponentResult>, ComponentManagerError> {
        let macs: Vec<MacAddress> = endpoints.iter().map(|ep| ep.pmc_mac).collect();
        let mut ids = resolve_power_shelf_identities(&self.db, &macs).await?;
        // Power shelves with no `power_shelves` row yet (pre-ingestion) fall back
        // to the expected inventory keyed by PMC MAC. Every power shelf is
        // rack-scale, so a declared rack_id is expected; the PMC MAC doubles as
        // the RMS node id since no power shelf id exists.
        let pre_ingestion_macs: Vec<MacAddress> = macs
            .iter()
            .copied()
            .filter(|m| !ids.contains_key(m))
            .collect();
        ids.extend(
            resolve_pre_ingestion_power_shelf_identities(&self.db, &pre_ingestion_macs).await?,
        );
        let component_filters = power_shelf_firmware_object_component_filters(components);

        let mut results = Vec::with_capacity(endpoints.len());

        for ep in endpoints {
            let resolved = match self.resolve_switch_or_power_shelf_node(
                &ids,
                ep.pmc_mac,
                SwitchOrPowerShelfRole::PowerShelf,
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    results.push(PowerShelfComponentResult {
                        pmc_mac: ep.pmc_mac,
                        success: false,
                        error: Some(error),
                    });
                    continue;
                }
            };

            let device = build_power_shelf_node_info(ep, &resolved);

            let request = match apply_firmware_object_request(
                device,
                &resolved,
                target_version,
                options,
                &component_filters,
            ) {
                Ok(request) => request,
                Err(e) => {
                    results.push(PowerShelfComponentResult {
                        pmc_mac: ep.pmc_mac,
                        success: false,
                        error: Some(e.to_string()),
                    });
                    continue;
                }
            };

            match red::instrumented(
                &self.instrumentation,
                "rms",
                "apply_firmware_object",
                self.client.apply_firmware_object(request),
            )
            .await
            {
                Ok(response) => {
                    let (success, error, job_id) = summarize_firmware_object_apply_response(
                        response,
                        &resolved.identity.node_id,
                    );

                    if let (true, Some(job_id)) = (success, job_id) {
                        // Track both in memory and in the DB keyed by PMC MAC
                        // so status queries survive a nico-api restart, for
                        // both ingested and pre-ingestion power shelves. A
                        // row-less pre-ingestion shelf has no state-controller
                        // status to fall back to, so without this it returns
                        // Unknown forever after a restart.
                        self.firmware_jobs.lock().unwrap().insert(
                            ep.pmc_mac,
                            vec![RmsTrackedFirmwareJob::FirmwareObject(job_id.clone())],
                        );
                        if let Err(e) = db::direct_dispatch_rms_job::save(
                            &self.db,
                            ep.pmc_mac,
                            RmsJobKind::FirmwareObject,
                            &job_id,
                        )
                        .await
                        {
                            tracing::warn!(
                                pmc_mac_address = %ep.pmc_mac,
                                job_id = %job_id,
                                error = %e,
                                "failed to persist power shelf firmware job ID to database"
                            );
                        }
                    } else {
                        // This submission produced no durable job (a failed
                        // apply, or a success the backend assigned no job to).
                        // Clear both the in-memory tracking and any job a prior
                        // update persisted, otherwise a later status query
                        // (which, after a restart, reads the DB) would recover
                        // the stale job and report its state for this request.
                        self.firmware_jobs.lock().unwrap().remove(&ep.pmc_mac);
                        if let Err(e) = db::direct_dispatch_rms_job::delete(
                            &self.db,
                            ep.pmc_mac,
                            RmsJobKind::FirmwareObject,
                        )
                        .await
                        {
                            tracing::warn!(
                                pmc_mac_address = %ep.pmc_mac,
                                error = %e,
                                "failed to clear persisted power shelf firmware job ID from database"
                            );
                        }
                    }

                    results.push(PowerShelfComponentResult {
                        pmc_mac: ep.pmc_mac,
                        success,
                        error,
                    });
                }
                Err(e) => {
                    tracing::warn!(
                        pmc_mac_address = %ep.pmc_mac,
                        error = %e,
                        "RMS firmware update failed for power shelf"
                    );
                    results.push(PowerShelfComponentResult {
                        pmc_mac: ep.pmc_mac,
                        success: false,
                        error: Some(e.to_string()),
                    });
                }
            }
        }

        Ok(results)
    }

    #[instrument(skip(self), fields(backend = "rms"))]
    async fn get_firmware_status(
        &self,
        endpoints: &[PowerShelfEndpoint],
    ) -> Result<Vec<PowerShelfFirmwareUpdateStatus>, ComponentManagerError> {
        // Snapshot job IDs under the lock, then release it before making
        // async RMS calls (avoids holding a std::sync::Mutex across await).
        let endpoint_jobs: Vec<(MacAddress, Option<String>)> = {
            let jobs = self.firmware_jobs.lock().unwrap();
            endpoints
                .iter()
                .map(|ep| {
                    let job_id = jobs.get(&ep.pmc_mac).and_then(|jobs| {
                        jobs.iter().find_map(|job| match job {
                            RmsTrackedFirmwareJob::FirmwareObject(job_id) => Some(job_id.clone()),
                            RmsTrackedFirmwareJob::SwitchSystemImage(_) => None,
                        })
                    });
                    (ep.pmc_mac, job_id)
                })
                .collect()
        };

        let mut statuses = Vec::with_capacity(endpoints.len());

        for (pmc_mac, in_memory_job) in &endpoint_jobs {
            // When the in-memory map has no job (e.g. after a pod restart), fall
            // back to the DB-persisted job id written by update_firmware, keyed
            // by PMC MAC for both ingested and pre-ingestion power shelves.
            let resolved_job_id: Option<String> = if in_memory_job.is_some() {
                in_memory_job.clone()
            } else {
                match db::direct_dispatch_rms_job::get(
                    &self.db,
                    *pmc_mac,
                    RmsJobKind::FirmwareObject,
                )
                .await
                {
                    Ok(db_job_id) => db_job_id,
                    Err(e) => {
                        tracing::warn!(
                            pmc_mac_address = %pmc_mac,
                            error = %e,
                            "failed to fetch persisted power shelf firmware job ID from database"
                        );
                        None
                    }
                }
            };

            let Some(job_id) = resolved_job_id else {
                statuses.push(PowerShelfFirmwareUpdateStatus {
                    pmc_mac: *pmc_mac,
                    state: FirmwareState::Unknown,
                    target_version: String::new(),
                    error: Some("no firmware job tracked for this power shelf".into()),
                });
                continue;
            };

            let request = rms::GetJobStatusRequest {
                job_id: job_id.clone(),
                include_child_job_states: false,
            };

            let trace_id = self
                .firmware_trace_id(
                    *pmc_mac,
                    &RmsTrackedFirmwareJob::FirmwareObject(job_id.clone()),
                )
                .await;
            match trace_propagation::correlation::resume(
                trace_id,
                red::instrumented(
                    &self.instrumentation,
                    "rms",
                    "get_job_status",
                    self.client.get_job_status(request),
                ),
            )
            .await
            {
                Ok(response) => {
                    let (state, error) = firmware_job_status_result(response, &job_id);
                    self.finish_firmware_action(
                        *pmc_mac,
                        &RmsTrackedFirmwareJob::FirmwareObject(job_id.clone()),
                        state,
                    )
                    .await;
                    statuses.push(PowerShelfFirmwareUpdateStatus {
                        pmc_mac: *pmc_mac,
                        state,
                        target_version: String::new(),
                        error,
                    });
                }
                Err(e) => {
                    tracing::warn!(
                        pmc_mac_address = %pmc_mac,
                        job_id = %job_id,
                        error = %e,
                        "RMS firmware job status query failed"
                    );
                    statuses.push(PowerShelfFirmwareUpdateStatus {
                        pmc_mac: *pmc_mac,
                        state: FirmwareState::Unknown,
                        target_version: String::new(),
                        error: Some(match &e {
                            RackManagerError::ApiInvocationError(status)
                                if status.code() == tonic::Code::NotFound =>
                            {
                                format!(
                                    "RMS could not report status for firmware job {job_id}: {e}"
                                )
                            }
                            _ => e.to_string(),
                        }),
                    });
                }
            }
        }

        Ok(statuses)
    }

    #[instrument(skip(self, endpoints), fields(backend = "rms"))]
    async fn list_firmware(
        &self,
        endpoints: &[PowerShelfEndpoint],
    ) -> Result<Vec<PowerShelfFirmwareVersions>, ComponentManagerError> {
        let macs: Vec<MacAddress> = endpoints.iter().map(|ep| ep.pmc_mac).collect();
        let mut ids = resolve_power_shelf_identities(&self.db, &macs).await?;
        // Power shelves with no `power_shelves` row yet (pre-ingestion) fall back
        // to the expected inventory keyed by PMC MAC. Every power shelf is
        // rack-scale, so a declared rack_id is expected; the PMC MAC doubles as
        // the RMS node id since no power shelf id exists.
        let pre_ingestion_macs: Vec<MacAddress> = macs
            .iter()
            .copied()
            .filter(|m| !ids.contains_key(m))
            .collect();
        ids.extend(
            resolve_pre_ingestion_power_shelf_identities(&self.db, &pre_ingestion_macs).await?,
        );

        let mut results = Vec::with_capacity(endpoints.len());

        for ep in endpoints {
            let resolved = match self.resolve_switch_or_power_shelf_node(
                &ids,
                ep.pmc_mac,
                SwitchOrPowerShelfRole::PowerShelf,
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    results.push(PowerShelfFirmwareVersions {
                        pmc_mac: ep.pmc_mac,
                        versions: vec![],
                        error: Some(error),
                    });

                    continue;
                }
            };

            let request = rms::BatchGetFirmwareInventoryRequest {
                nodes: Some(rms::NodeSet {
                    nodes: vec![build_power_shelf_node_info(ep, &resolved)],
                }),
            };

            // RMS errors can echo endpoint credentials. Sanitize them before
            // RED logs the error or it reaches the per-shelf result.
            let rpc = async {
                self.client
                    .batch_get_firmware_inventory(request)
                    .await
                    .map_err(|_| FirmwareReadError::ReadFailed)
            };

            match red::instrumented(
                &self.instrumentation,
                "rms",
                "batch_get_firmware_inventory",
                rpc,
            )
            .await
            {
                Ok(response) => {
                    // An omitted summary defaults to Unspecified and fails the success check.
                    let batch = response.response.unwrap_or_default();

                    if batch.status != rms::ReturnCode::Success as i32 {
                        results.push(PowerShelfFirmwareVersions {
                            pmc_mac: ep.pmc_mac,
                            versions: vec![],
                            // Batch and node messages can also echo credentials.
                            error: Some("RMS firmware inventory query failed".into()),
                        });

                        continue;
                    }

                    let mut inventories = response
                        .nodes
                        .into_iter()
                        .filter(|node| node.node_id == resolved.identity.node_id);

                    let inventory = inventories.next();

                    if inventories.next().is_some() {
                        results.push(PowerShelfFirmwareVersions {
                            pmc_mac: ep.pmc_mac,
                            versions: vec![],
                            error: Some(
                                "RMS returned duplicate firmware inventories for power shelf"
                                    .into(),
                            ),
                        });

                        continue;
                    }

                    let Some(inventory) = inventory else {
                        results.push(PowerShelfFirmwareVersions {
                            pmc_mac: ep.pmc_mac,
                            versions: vec![],
                            error: Some(
                                "RMS returned no firmware inventory for power shelf".into(),
                            ),
                        });

                        continue;
                    };

                    let versions = inventory
                        .firmware_list
                        .into_iter()
                        .map(|fi| fi.version)
                        .collect();

                    results.push(PowerShelfFirmwareVersions {
                        pmc_mac: ep.pmc_mac,
                        versions,
                        error: None,
                    });
                }
                Err(e) => {
                    tracing::warn!(
                        pmc_mac_address = %ep.pmc_mac,
                        error = %e,
                        "RMS firmware inventory query failed for power shelf"
                    );
                    results.push(PowerShelfFirmwareVersions {
                        pmc_mac: ep.pmc_mac,
                        versions: vec![],
                        error: Some(e.to_string()),
                    });
                }
            }
        }

        Ok(results)
    }

    #[instrument(skip(self, endpoints), fields(backend = "rms"))]
    async fn get_power_state(
        &self,
        endpoints: &[PowerShelfEndpoint],
    ) -> Result<Vec<ComponentPowerStateResult>, ComponentManagerError> {
        let deadline = Instant::now() + RMS_POWER_READ_TIMEOUT;
        let macs: Vec<_> = endpoints.iter().map(|ep| ep.pmc_mac).collect();
        let prepare_nodes = async {
            let mut identities = resolve_power_shelf_identities(&self.db, &macs).await?;
            let pre_ingestion_macs: Vec<_> = macs
                .iter()
                .copied()
                .filter(|mac| !identities.contains_key(mac))
                .collect();
            identities.extend(
                resolve_pre_ingestion_power_shelf_identities(&self.db, &pre_ingestion_macs).await?,
            );
            Ok(endpoints
                .iter()
                .map(|ep| {
                    self.resolve_switch_or_power_shelf_node(
                        &identities,
                        ep.pmc_mac,
                        SwitchOrPowerShelfRole::PowerShelf,
                    )
                    .map(|resolved| build_power_shelf_node_info(ep, &resolved))
                })
                .collect())
        };
        Ok(query_rms_power_states(
            &self.instrumentation,
            self.client.as_ref(),
            &macs,
            prepare_nodes,
            deadline,
        )
        .await)
    }
}

/// Query all firmware object IDs from RMS.
async fn list_firmware_object_ids(
    instrumentation: &carbide_instrument::Instrumentation,
    client: &dyn RmsApi,
) -> Result<Vec<String>, ComponentManagerError> {
    let response = red::instrumented(
        instrumentation,
        "rms",
        "list_firmware_objects",
        client.list_firmware_objects(rms::ListFirmwareObjectsRequest {
            only_available: false,
            hardware_type: String::new(),
        }),
    )
    .await
    .map_err(|e| {
        ComponentManagerError::Internal(format!("failed to list firmware objects from RMS: {e}"))
    })?;

    Ok(response.objects.into_iter().map(|fw| fw.id).collect())
}

/// Default BMC HTTPS port used when populating `rms::Endpoint` for
/// switches. Mirrors the value used by `crate::rack::firmware_update`.
const SWITCH_BMC_PORT: u32 = 443;

/// Default BMC HTTPS port used when populating `rms::Endpoint` for compute
/// trays.
const COMPUTE_TRAY_BMC_PORT: u32 = 443;

fn credentials_to_rms(creds: &Credentials) -> rms::Credentials {
    let Credentials::UsernamePassword { username, password } = creds;
    rms::Credentials {
        auth: Some(rms::credentials::Auth::UserPass(rms::UsernamePassword {
            username: username.clone(),
            password: password.clone(),
        })),
    }
}

/// Builds the `rms::NodeInfo` used by switch operations that require endpoint
/// details instead of RMS inventory.
fn build_switch_node_info(
    ep: &SwitchEndpoint,
    resolved: &ResolvedRmsNode<'_>,
    nvos_host_name: Option<String>,
) -> rms::NodeInfo {
    let mut node = rms::NodeInfo {
        additional_host_endpoints: Vec::new(),
        node_id: resolved.identity.node_id.clone(),
        rack_id: resolved.identity.rack_id.clone(),
        r#type: None,
        bmc_endpoint: Some(rms::Endpoint {
            interface: Some(rms::NetworkInterface {
                ip_address: ep.bmc_ip.to_string(),
                mac_address: ep.bmc_mac.to_string(),
                host_name: None,
            }),
            port: SWITCH_BMC_PORT,
            credentials: Some(credentials_to_rms(&ep.bmc_credentials)),
        }),
        host_endpoint: Some(rms::Endpoint {
            interface: Some(rms::NetworkInterface {
                ip_address: ep.nvos_ip.to_string(),
                mac_address: ep.nvos_mac.to_string(),
                host_name: nvos_host_name,
            }),
            port: 0,
            credentials: Some(credentials_to_rms(&ep.nvos_credentials)),
        }),
        node_descriptor: None,
    };

    resolved.node_identity.apply_to_node_info(&mut node);

    node
}

/// Builds the host-only endpoint description required for password rotation.
///
/// Rotation does not use BMC access, so excluding the BMC endpoint prevents
/// its credentials from crossing this backend boundary.
fn build_switch_password_rotation_node_info(
    ep: &SwitchEndpoint,
    resolved: &ResolvedRmsNode<'_>,
    nvos_host_name: Option<String>,
) -> rms::NodeInfo {
    let node = build_switch_node_info(ep, resolved, nvos_host_name);

    rms::NodeInfo {
        bmc_endpoint: None,
        ..node
    }
}

/// Builds the host-only node description required for certificate rotation.
///
/// RMS installs certificate material through NVOS, so the request must not
/// include a BMC endpoint or BMC credentials.
fn build_switch_certificate_node_info(
    endpoint: &SwitchCertificateEndpoint,
    resolved: &ResolvedRmsNode<'_>,
) -> rms::NodeInfo {
    let mut node = rms::NodeInfo {
        additional_host_endpoints: Vec::new(),
        node_id: resolved.identity.node_id.clone(),
        rack_id: resolved.identity.rack_id.clone(),
        r#type: None,
        bmc_endpoint: None,
        host_endpoint: Some(rms::Endpoint {
            interface: Some(rms::NetworkInterface {
                ip_address: endpoint.nvos_ip.to_string(),
                mac_address: endpoint.nvos_mac.to_string(),
                host_name: endpoint.nvos_host_name.clone(),
            }),
            port: 0,
            credentials: Some(credentials_to_rms(&endpoint.nvos_credentials)),
        }),
        node_descriptor: None,
    };

    resolved.node_identity.apply_to_node_info(&mut node);

    node
}

async fn resolve_switch_machine_interface_hostnames(
    db: &PgPool,
    endpoints: &[SwitchEndpoint],
) -> Result<HashMap<MacAddress, String>, ComponentManagerError> {
    let mut hostnames = HashMap::new();
    let mut macs_to_lookup = Vec::new();

    for ep in endpoints {
        if let Some(name) = ep.nvos_host_name.as_ref().filter(|name| !name.is_empty()) {
            hostnames.insert(ep.nvos_mac, name.clone());
        } else {
            macs_to_lookup.push(ep.nvos_mac);
        }
    }

    macs_to_lookup.sort_unstable();
    macs_to_lookup.dedup();

    if !macs_to_lookup.is_empty() {
        let from_db = db::machine_interface::find_hostnames_by_mac_addresses(db, &macs_to_lookup)
            .await
            .map_err(|e| {
                ComponentManagerError::Internal(format!(
                    "failed to resolve switch machine interface hostnames: {e}"
                ))
            })?;
        hostnames.extend(from_db);
    }

    Ok(hostnames)
}

/// Summarize a `NodeBatchResponse` into a `(success, error)` pair for a
/// single-node `BatchSetPowerState` call. Prefers per-node error
/// messages, then the batch-level message, and finally a generic fallback.
fn summarize_power_batch(batch: rms::NodeBatchResponse) -> (bool, Option<String>) {
    let stats = batch.stats.unwrap_or_default();
    let success = batch.status == rms::ReturnCode::Success as i32 && stats.failed_nodes == 0;

    if success {
        return (true, None);
    }

    let node_error = batch
        .node_results
        .into_iter()
        .find(|r| r.status != rms::ReturnCode::Success as i32 || !r.error_message.is_empty())
        .and_then(|r| {
            if r.error_message.is_empty() {
                None
            } else {
                Some(r.error_message)
            }
        });

    let error = node_error
        .or({
            if batch.message.is_empty() {
                None
            } else {
                Some(batch.message)
            }
        })
        .unwrap_or_else(|| "RMS power control failed".to_owned());

    (false, Some(error))
}

struct RmsPowerRead {
    node: rms::NodeInfo,
    input_indexes: Vec<usize>,
    conflicting: bool,
}

/// `query_rms_power_states` keeps one observation slot per requested MAC.
/// `prepare_nodes` must return one entry per MAC in the same order, retaining
/// individual preparation errors as entries. Whole-preparation errors fail all
/// slots; failures after dispatch preserve observations from completed batches.
async fn query_rms_power_states(
    instrumentation: &carbide_instrument::Instrumentation,
    client: &dyn RmsApi,
    macs: &[MacAddress],
    prepare_nodes: impl Future<
        Output = Result<Vec<Result<rms::NodeInfo, String>>, ComponentManagerError>,
    >,
    deadline: Instant,
) -> Vec<ComponentPowerStateResult> {
    // Keep one slot per input, including duplicates. Completed observations
    // replace these errors and remain intact if a later request times out.
    let mut results: Vec<_> = macs
        .iter()
        .map(|mac| ComponentPowerStateResult {
            mac_address: *mac,
            power_state: Err(RMS_POWER_READ_TIMEOUT_ERROR.to_owned()),
        })
        .collect();
    if macs.is_empty() {
        return results;
    }
    let nodes = match timeout_at(deadline, prepare_nodes).await {
        Ok(Ok(nodes)) => nodes,
        Ok(Err(error)) => {
            // Keep the failed stage visible without dumping persisted values
            // that a database decoding error could include.
            tracing::debug!(
                component_count = macs.len(),
                "RMS power inventory preparation failed"
            );
            for result in &mut results {
                result.power_state = Err(error.to_string());
            }
            return results;
        }
        Err(_) => {
            tracing::debug!(
                component_count = macs.len(),
                "RMS power inventory preparation timed out"
            );
            return results;
        }
    };

    // RMS node IDs are rack-local, but response entries omit the rack ID.
    // Keep racks in separate calls so a response identifies exactly one node.
    let mut racks: BTreeMap<String, BTreeMap<String, RmsPowerRead>> = BTreeMap::new();
    for (index, node) in nodes.into_iter().enumerate() {
        let node = match node {
            Ok(node) => node,
            Err(error) => {
                // Identify the failed local identity/profile step. Neither
                // arbitrary error text nor credential-bearing NodeInfo is safe
                // to include in the diagnostic.
                tracing::debug!(management_mac_address = %macs[index], "RMS power node identity/profile preparation failed");
                results[index].power_state = Err(error);
                continue;
            }
        };
        let reads = racks.entry(node.rack_id.clone()).or_default();
        match reads.entry(node.node_id.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(RmsPowerRead {
                    node,
                    input_indexes: vec![index],
                    conflicting: false,
                });
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let read = entry.get_mut();
                read.conflicting |= read.node != node;
                read.input_indexes.push(index);
            }
        }
    }

    for reads in racks.values_mut() {
        reads.retain(|_, read| {
            if read.conflicting {
                tracing::debug!(
                    rack_id = %read.node.rack_id,
                    node_id = %read.node.node_id,
                    "RMS power read has conflicting request descriptors"
                );
                for index in &read.input_indexes {
                    results[*index].power_state = Err(format!(
                        "conflicting RMS request descriptors for rack {} node {}",
                        read.node.rack_id, read.node.node_id
                    ));
                }
            }
            !read.conflicting
        });
    }
    for reads in racks.values() {
        let reads: Vec<_> = reads.values().collect();
        for chunk in reads.chunks(RMS_POWER_READ_BATCH_SIZE) {
            // `timeout_at` polls its future first. Check before creating an RPC
            // so an expired budget cannot start another batch.
            if Instant::now() >= deadline {
                return results;
            }
            let request = rms::BatchGetPowerStateRequest {
                nodes: Some(rms::NodeSet {
                    nodes: chunk.iter().map(|read| read.node.clone()).collect(),
                }),
            };
            let response =
                red::instrumented(instrumentation, "rms", "batch_get_power_state", async {
                    timeout_at(deadline, client.batch_get_power_state(request))
                        .await
                        .map_err(|_| RMS_POWER_READ_TIMEOUT_ERROR.to_owned())?
                        // RMS can echo endpoint credentials in a transport error.
                        // Strip that text before RED logs and returns the failure.
                        .map_err(|error| match error {
                            RackManagerError::ApiInvocationError(status) => {
                                format!("RMS power read RPC failed: {:?}", status.code())
                            }
                            RackManagerError::TlsError(_) => "RMS power read TLS failed".to_owned(),
                        })
                })
                .await;
            for read in chunk {
                let observed = match &response {
                    Ok(response) => rms_power_state_for_node(response, &read.node.node_id),
                    Err(error) => Err(error.clone()),
                };
                for index in &read.input_indexes {
                    results[*index].power_state = observed.clone();
                }
            }
        }
    }
    results
}

/// Validate one node's evidence independently of its peers. Diagnostics keep
/// the failure category and node identity, excluding untrusted response text.
fn rms_power_state_for_node(
    response: &rms::BatchGetPowerStateResponse,
    node_id: &str,
) -> Result<Option<PowerState>, String> {
    let batch = response.response.as_ref().ok_or_else(|| {
        tracing::debug!(node_id, "RMS power response envelope is missing");
        "missing RMS power response envelope".to_owned()
    })?;
    let mut states = response
        .node_power_states
        .iter()
        .filter(|node| node.node_id == node_id);
    let state = states.next();
    if states.next().is_some() {
        tracing::debug!(node_id, "RMS power response has duplicate states");
        return Err(format!("duplicate RMS power states for node {node_id}"));
    }
    let mut node_results = batch
        .node_results
        .iter()
        .filter(|result| result.node_id == node_id);
    let node_result = node_results.next();
    if node_results.next().is_some() {
        tracing::debug!(
            node_id,
            "RMS power response has duplicate operation results"
        );
        return Err(format!(
            "duplicate RMS operation results for node {node_id}"
        ));
    }
    if let Some(result) = node_result
        && (result.status != rms::ReturnCode::Success as i32 || !result.error_message.is_empty())
    {
        tracing::debug!(
            node_id,
            rms_return_code = result.status,
            has_error_message = !result.error_message.is_empty(),
            has_conflicting_state = state.is_some(),
            "RMS power node reported failure"
        );
        let mut detail = format!("status {}", result.status);
        let message = if result.error_message.is_empty() {
            &batch.message
        } else {
            &result.error_message
        };
        if !message.is_empty() {
            detail.push_str(": ");
            detail.push_str(message);
        }
        if state.is_some() {
            return Err(format!(
                "conflicting RMS power state and failure for node {node_id}: {detail}"
            ));
        }
        return Err(format!(
            "RMS power read failed for node {node_id}: {detail}"
        ));
    }

    // The SDK defines this list as successful observations. Aggregate failure
    // can describe a different node and must not erase this node's evidence.
    let Some(state) = state else {
        tracing::debug!(node_id, "RMS power response has no node state");
        let mut error = format!("missing RMS power state for node {node_id}");
        if !batch.message.is_empty() {
            error.push_str(": ");
            error.push_str(&batch.message);
        }
        return Err(error);
    };
    let power_state = match state.pstate.to_ascii_lowercase().as_str() {
        "on" => PowerState::On,
        "off" => PowerState::Off,
        "poweringon" => PowerState::PoweringOn,
        "poweringoff" => PowerState::PoweringOff,
        "paused" => PowerState::Paused,
        "reset" => PowerState::Reset,
        "unknown" => PowerState::Unknown,
        _ => {
            tracing::debug!(node_id, "RMS power response has an unrecognized state");
            return Err(format!("unrecognized RMS power state: {:?}", state.pstate));
        }
    };
    Ok(Some(power_state))
}

fn apply_firmware_object_request(
    device: rms::NodeInfo,
    resolved: &ResolvedRmsNode<'_>,
    config_json: &str,
    options: &FirmwareUpdateOptions,
    components: &[String],
) -> Result<rms::ApplyFirmwareObjectRequest, ComponentManagerError> {
    // Callers normalize interactive API input before constructing the options.
    // Stored artifact tokens are opaque and must reach RMS byte-for-byte.
    let access_token = Some(
        options
            .access_token
            .clone()
            .unwrap_or_else(|| RMS_NOAUTH_ACCESS_TOKEN.to_string()),
    );

    if config_json.trim().is_empty() {
        return Err(ComponentManagerError::InvalidArgument(
            "target_version must contain firmware-object JSON for direct RMS updates".into(),
        ));
    }

    let (component_filters, node_descriptor_component_filters) =
        firmware_object_component_filters_for_node_identities(
            components,
            [&resolved.node_identity],
        );

    Ok(rms::ApplyFirmwareObjectRequest {
        rack_id: resolved.identity.rack_id.clone(),
        config_json: config_json.to_owned(),
        access_token,
        firmware_type: RMS_FIRMWARE_OBJECT_FIRMWARE_TYPE.to_owned(),
        hardware_type: RMS_FIRMWARE_OBJECT_HARDWARE_TYPE.to_owned(),
        nodes: Some(rms::NodeSet {
            nodes: vec![device],
        }),
        force_update: options.force_update,
        component_filters,
        node_descriptor_component_filters,
    })
}

fn apply_switch_system_image_request(
    device: rms::NodeInfo,
    identity: &RmsIdentity,
    config_json: &str,
    options: &FirmwareUpdateOptions,
) -> Result<rms::ApplySwitchSystemImageRequest, ComponentManagerError> {
    let access_token = Some(rms_access_token_or_noauth(options.access_token.as_deref()));

    if config_json.trim().is_empty() {
        return Err(ComponentManagerError::InvalidArgument(
            "target_version must contain firmware-object JSON for direct RMS updates".into(),
        ));
    }

    Ok(rms::ApplySwitchSystemImageRequest {
        allow_onie_recovery: false,
        rack_id: identity.rack_id.clone(),
        config_json: config_json.to_owned(),
        access_token,
        software_type: RMS_SWITCH_SYSTEM_IMAGE_SOFTWARE_TYPE.to_owned(),
        hardware_type: RMS_FIRMWARE_OBJECT_HARDWARE_TYPE.to_owned(),
        nodes: Some(rms::NodeSet {
            nodes: vec![device],
        }),
        // RMS does not expose force_update on switch system-image JSON updates.
    })
}

fn power_shelf_firmware_object_component_filters(
    components: &[PowerShelfComponent],
) -> Vec<String> {
    if components.is_empty() {
        Vec::new()
    } else {
        vec!["PowerShelfFW".to_owned()]
    }
}

fn switch_update_includes_firmware_object(components: &[NvSwitchComponent]) -> bool {
    components.is_empty()
        || components
            .iter()
            .any(|component| !matches!(component, NvSwitchComponent::Nvos))
}

fn switch_update_includes_system_image(components: &[NvSwitchComponent]) -> bool {
    components.is_empty()
        || components
            .iter()
            .any(|component| matches!(component, NvSwitchComponent::Nvos))
}

fn switch_firmware_object_component_filters(components: &[NvSwitchComponent]) -> Vec<String> {
    components
        .iter()
        .filter_map(|c| match c {
            NvSwitchComponent::Bmc => Some("BMC".to_owned()),
            NvSwitchComponent::Cpld => Some("CPLD".to_owned()),
            NvSwitchComponent::Bios => Some("BIOS".to_owned()),
            NvSwitchComponent::Nvos => None,
        })
        .collect()
}

fn compute_tray_firmware_object_component_filters(
    components: &[ComputeTrayComponent],
) -> Vec<String> {
    if components.is_empty() {
        Vec::new()
    } else {
        components
            .iter()
            .map(|component| component.to_string())
            .collect()
    }
}

fn build_compute_tray_node_info(
    ep: &ComputeTrayEndpoint,
    resolved: &ResolvedRmsNode<'_>,
    bmc_mac: MacAddress,
) -> rms::NodeInfo {
    let mut node = rms::NodeInfo {
        additional_host_endpoints: Vec::new(),
        node_id: resolved.identity.node_id.clone(),
        rack_id: resolved.identity.rack_id.clone(),
        r#type: None,
        bmc_endpoint: Some(rms::Endpoint {
            interface: Some(rms::NetworkInterface {
                ip_address: ep.bmc_ip.to_string(),
                mac_address: bmc_mac.to_string(),
                host_name: None,
            }),
            port: COMPUTE_TRAY_BMC_PORT,
            credentials: Some(credentials_to_rms(&ep.bmc_credentials)),
        }),
        host_endpoint: None,
        node_descriptor: None,
    };

    resolved.node_identity.apply_to_node_info(&mut node);

    node
}

fn summarize_firmware_object_apply_response(
    response: rms::ApplyFirmwareObjectResponse,
    node_id: &str,
) -> (bool, Option<String>, Option<String>) {
    let node_job_id = response
        .jobs
        .iter()
        .find(|j| j.node_id == node_id && !j.job_id.is_empty())
        .map(|j| j.job_id.clone());

    summarize_firmware_batch(
        response.response,
        node_job_id,
        node_id,
        "RMS firmware update failed",
    )
}

fn summarize_switch_system_image_apply_response(
    response: rms::ApplySwitchSystemImageResponse,
    node_id: &str,
) -> (bool, Option<String>, Option<String>) {
    let node_job_id = response
        .jobs
        .iter()
        .find(|j| j.node_id == node_id && !j.job_id.is_empty())
        .map(|j| j.job_id.clone());

    summarize_firmware_batch(
        response.response,
        node_job_id,
        node_id,
        "RMS switch system image update failed",
    )
}

fn summarize_firmware_batch(
    batch: Option<rms::NodeBatchResponse>,
    node_job_id: Option<String>,
    node_id: &str,
    default_error: &str,
) -> (bool, Option<String>, Option<String>) {
    let Some(batch) = batch else {
        return (false, Some(default_error.to_owned()), node_job_id);
    };
    let node_failure = batch
        .node_results
        .iter()
        .find(|r| r.node_id == node_id && r.status != rms::ReturnCode::Success as i32)
        .or_else(|| {
            batch
                .node_results
                .iter()
                .find(|r| r.status != rms::ReturnCode::Success as i32)
        });
    let stats = batch.stats.unwrap_or_default();
    let success = batch.status == rms::ReturnCode::Success as i32
        && stats.failed_nodes == 0
        && node_failure.is_none();
    let job_id = node_job_id.or_else(|| (!batch.job_id.is_empty()).then(|| batch.job_id.clone()));

    if success {
        return (true, None, job_id);
    }

    let error = node_failure
        .and_then(|r| {
            if r.error_message.is_empty() {
                None
            } else {
                Some(r.error_message.clone())
            }
        })
        .or({
            if batch.message.is_empty() {
                None
            } else {
                Some(batch.message)
            }
        })
        .unwrap_or_else(|| default_error.to_owned());

    (false, Some(error), job_id)
}

/// Normalizes ordinary firmware polling while retaining the selected job's diagnostic.
fn firmware_job_status_result(
    response: rms::GetJobStatusResponse,
    job_id: &str,
) -> (FirmwareState, Option<String>) {
    let Some(job) = select_firmware_job_status(response, job_id) else {
        return (
            FirmwareState::Unknown,
            Some(format!(
                "RMS could not report status for firmware job {job_id}"
            )),
        );
    };

    let state = map_rms_firmware_job_state(job.execution_state);

    let error = if !job.error_message.is_empty() {
        Some(job.error_message)
    } else if state == FirmwareState::Unknown {
        Some(format!(
            "Unknown RMS firmware job state {} for job {job_id}",
            job.execution_state
        ))
    } else {
        None
    };

    (state, error)
}

async fn query_tracked_firmware_job_status(
    instrumentation: &carbide_instrument::Instrumentation,
    client: &dyn RmsApi,
    switch_system_image_client: Option<&dyn RmsSwitchSystemImageStatusApi>,
    job: &RmsTrackedFirmwareJob,
) -> (FirmwareState, Option<String>) {
    match job {
        RmsTrackedFirmwareJob::FirmwareObject(job_id) => {
            let request = rms::GetJobStatusRequest {
                job_id: job_id.clone(),
                include_child_job_states: false,
            };

            match red::instrumented(
                instrumentation,
                "rms",
                "get_job_status",
                client.get_job_status(request),
            )
            .await
            {
                Ok(response) => firmware_job_status_result(response, job_id),
                Err(RackManagerError::ApiInvocationError(status))
                    if status.code() == tonic::Code::NotFound =>
                {
                    (
                        FirmwareState::Failed,
                        Some(format!(
                            "RMS could not report status for firmware job {job_id}: {status}"
                        )),
                    )
                }
                Err(e) => (FirmwareState::Unknown, Some(e.to_string())),
            }
        }
        RmsTrackedFirmwareJob::SwitchSystemImage(job_id) => {
            let Some(client) = switch_system_image_client else {
                return (
                    FirmwareState::Unknown,
                    Some("RMS switch system-image status client is not configured".to_owned()),
                );
            };
            let request = rms::GetSwitchSystemImageJobStatusRequest {
                job_id: job_id.clone(),
            };

            match red::instrumented(
                instrumentation,
                "rms",
                "get_switch_system_image_job_status",
                client.get_switch_system_image_job_status(request),
            )
            .await
            {
                Ok(response) if response.status == rms::ReturnCode::Success as i32 => {
                    let state = map_rms_switch_system_image_job_state(&response.state);
                    let error = if response.error_message.is_empty() {
                        (!response.message.is_empty()
                            && matches!(state, FirmwareState::Failed | FirmwareState::Unknown))
                        .then_some(response.message)
                    } else {
                        Some(response.error_message)
                    };
                    (state, error)
                }
                Ok(response) => {
                    let error = if response.error_message.is_empty() {
                        if response.message.is_empty() {
                            format!(
                                "RMS could not report status for switch system-image job {job_id}"
                            )
                        } else {
                            response.message
                        }
                    } else {
                        response.error_message
                    };
                    (FirmwareState::Unknown, Some(error))
                }
                Err(e) => (FirmwareState::Unknown, Some(e.to_string())),
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RmsSwitchSlotAndTrayObservation {
    slot_number: Option<i32>,
    tray_index: Option<i32>,
    error: Option<String>,
}

fn rms_switch_location_value(value: Option<u32>) -> Result<Option<i32>, u32> {
    value
        .map(|value| i32::try_from(value).map_err(|_| value))
        .transpose()
}

/// `classify_rms_switch_slot_and_tray` keeps each usable location field.
/// Missing details and conversion failures become one diagnostic so the
/// switch controller emits one `Event` without dropping the other valid field.
fn classify_rms_switch_slot_and_tray(
    details: Option<&rms::NodeDeviceInfo>,
) -> RmsSwitchSlotAndTrayObservation {
    let Some(details) = details else {
        return RmsSwitchSlotAndTrayObservation {
            slot_number: None,
            tray_index: None,
            error: Some("RMS returned no device info".to_string()),
        };
    };

    let slot_number = rms_switch_location_value(details.slot_number);
    let tray_index = rms_switch_location_value(details.tray_index);
    let slot_number_out_of_range = slot_number.is_err();
    let tray_index_out_of_range = tray_index.is_err();
    let error = match (slot_number_out_of_range, tray_index_out_of_range) {
        (false, false) => None,
        (true, false) => Some("RMS returned slot_number outside the supported range".to_string()),
        (false, true) => Some("RMS returned tray_index outside the supported range".to_string()),
        (true, true) => {
            Some("RMS returned slot_number and tray_index outside the supported range".to_string())
        }
    };

    RmsSwitchSlotAndTrayObservation {
        slot_number: slot_number.ok().flatten(),
        tray_index: tray_index.ok().flatten(),
        error,
    }
}

fn scale_up_fabric_response_status_from_rms(status: i32) -> ScaleUpFabricResponseStatus {
    match rms::ReturnCode::try_from(status) {
        Ok(rms::ReturnCode::Success) => ScaleUpFabricResponseStatus::Success,
        Ok(rms::ReturnCode::Failure) => ScaleUpFabricResponseStatus::Failure,
        Ok(rms::ReturnCode::Unspecified) | Err(_) => ScaleUpFabricResponseStatus::Unknown(status),
    }
}

fn scale_up_fabric_job_status_from_rms(
    job_id: &str,
    response: rms::GetJobStatusResponse,
) -> Option<ScaleUpFabricManagerJobStatus> {
    let job = response
        .job_states
        .into_iter()
        .find(|job| job.job_id == job_id)?;

    Some(
        match rms::JobExecutionState::try_from(job.execution_state) {
            Ok(rms::JobExecutionState::Queued | rms::JobExecutionState::Running) => {
                ScaleUpFabricManagerJobStatus::Pending {
                    description: job.state_description,
                }
            }
            Ok(rms::JobExecutionState::Completed) => ScaleUpFabricManagerJobStatus::Completed,
            Ok(rms::JobExecutionState::Failed) => ScaleUpFabricManagerJobStatus::Failed {
                error: (!job.error_message.trim().is_empty()).then_some(job.error_message),
            },
            Ok(rms::JobExecutionState::Unspecified) | Err(_) => {
                ScaleUpFabricManagerJobStatus::Unknown {
                    execution_state: job.execution_state,
                }
            }
        },
    )
}

fn scale_up_fabric_status_from_rms(
    response: rms::GetScaleUpFabricStatusResponse,
) -> ScaleUpFabricStatus {
    ScaleUpFabricStatus {
        status: scale_up_fabric_response_status_from_rms(response.status),
        switches: response.fabric_status.map(|status| {
            status
                .switches
                .into_iter()
                .map(|switch| ScaleUpFabricSwitchStatus {
                    node_id: switch.node_id,
                    enabled: switch.enabled,
                    error_message: switch.error_message,
                })
                .collect()
        }),
        error_message: response.error_message,
    }
}

fn scale_up_fabric_manager_job_id_from_rms(
    response: rms_v2::ConfigureScaleUpFabricManagerResponse,
) -> Result<String, ComponentManagerError> {
    if response.job_id.trim().is_empty() {
        return Err(ComponentManagerError::OperationOutcomeUnknown(
            "RMS ConfigureScaleUpFabricManagerV2 returned an empty job ID".to_string(),
        ));
    }

    Ok(response.job_id)
}

#[derive(Debug, Deserialize)]
struct RmsFabricManagerStatusPayload {
    status: Option<String>,
    #[serde(rename = "addition-info")]
    addition_info: Option<String>,
    reason: Option<String>,
}

fn fabric_manager_status_from_rms(
    node_id: &str,
    entry: rms::ScaleUpFabricServiceStatusEntry,
) -> FabricManagerStatus {
    // A per-switch RMS error is authoritative; its JSON may be absent or stale.
    if !entry.error_message.trim().is_empty() {
        return FabricManagerStatus {
            fabric_manager_state: FabricManagerState::Unknown,
            addition_info: None,
            reason: None,
            error_message: Some(entry.error_message),
        };
    }

    if entry.status_json.trim().is_empty() {
        return FabricManagerStatus {
            fabric_manager_state: FabricManagerState::Unknown,
            addition_info: None,
            reason: None,
            error_message: None,
        };
    }

    let status_json =
        match serde_json::from_str::<RmsFabricManagerStatusPayload>(&entry.status_json) {
            Ok(status_json) => status_json,
            Err(error) => {
                tracing::warn!(
                    switch_id = %node_id,
                    %error,
                    status_json = %entry.status_json,
                    "Failed to parse RMS fabric-manager status JSON"
                );

                return FabricManagerStatus {
                    fabric_manager_state: FabricManagerState::Unknown,
                    addition_info: None,
                    reason: None,
                    error_message: None,
                };
            }
        };

    let fabric_manager_state = match status_json.status.as_deref().unwrap_or_default() {
        "ok" => FabricManagerState::Ok,
        "not ok" => FabricManagerState::NotOk,
        _ => FabricManagerState::Unknown,
    };

    FabricManagerStatus {
        fabric_manager_state,
        addition_info: status_json.addition_info,
        reason: status_json.reason,
        error_message: None,
    }
}

/// Converts an RMS Fabric Manager service response into typed controller observations.
///
/// The RMS-backed V1 and V2 workflows share this conversion so both persist
/// identical service state. Aggregate statistics are not used by the controller
/// and are discarded.
pub fn scale_up_fabric_service_statuses_from_rms(
    response: rms::BatchGetScaleUpFabricServiceStatusResponse,
) -> ScaleUpFabricServiceStatuses {
    ScaleUpFabricServiceStatuses {
        status: scale_up_fabric_response_status_from_rms(response.status),
        service_statuses: response
            .service_statuses
            .into_iter()
            .map(|(node_id, status)| {
                let observation = fabric_manager_status_from_rms(&node_id, status);
                (node_id, observation)
            })
            .collect(),
    }
}

#[async_trait::async_trait]
impl NvSwitchManager for RmsBackend {
    async fn reset_bmc(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<BmcOperationResult>, ComponentManagerError> {
        self.core_component_manager
            .as_ref()
            .ok_or_else(|| {
                ComponentManagerError::Unsupported(
                    "BMC reset requires the Core Redfish manager".into(),
                )
            })?
            .reset_switch_bmc(endpoints)
            .await
    }

    fn firmware_inventory_source(&self) -> Option<FirmwareInventorySource> {
        Some(FirmwareInventorySource::Rms)
    }

    async fn get_firmware_inventory(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<ComponentFirmwareInventoryResult>, ComponentManagerError> {
        self.read_switch_firmware(endpoints).await
    }

    fn power_state_source(&self) -> Option<crate::component_common::PowerStateSource> {
        Some(crate::component_common::PowerStateSource::Rms)
    }

    fn name(&self) -> &str {
        "rms"
    }

    fn firmware_job_source(&self) -> Option<FirmwareJobSource> {
        Some(FirmwareJobSource::Rms)
    }

    #[instrument(skip(self, macs), fields(backend = "rms"))]
    async fn get_firmware_jobs(
        &self,
        macs: &[MacAddress],
    ) -> Result<Vec<ComponentFirmwareJobsResult>, ComponentManagerError> {
        let deadline = Instant::now() + firmware_jobs::READ_TIMEOUT;
        self.observe_firmware_jobs(macs, true, deadline).await
    }

    fn supports_password_rotation(&self) -> bool {
        true
    }

    fn supports_firmware_object_json(&self) -> bool {
        true
    }

    #[instrument(skip(self), fields(backend = "rms"))]
    async fn power_control(
        &self,
        endpoints: &[SwitchEndpoint],
        action: PowerAction,
    ) -> Result<Vec<SwitchComponentResult>, ComponentManagerError> {
        let operation = to_rms_power_operation(action)?;
        let macs: Vec<MacAddress> = endpoints.iter().map(|ep| ep.bmc_mac).collect();
        let mut ids = resolve_switch_identities(&self.db, &macs).await?;
        // Switches with no `switches` row yet (pre-ingestion) fall back to the
        // expected inventory keyed by BMC MAC. Every switch is rack-scale, so a
        // declared rack_id is expected; the BMC MAC doubles as the RMS node id
        // since no switch id exists.
        let pre_ingestion_macs: Vec<MacAddress> = macs
            .iter()
            .copied()
            .filter(|m| !ids.contains_key(m))
            .collect();
        ids.extend(resolve_pre_ingestion_switch_identities(&self.db, &pre_ingestion_macs).await?);
        let mut results = Vec::with_capacity(endpoints.len());
        let hostnames = resolve_switch_machine_interface_hostnames(&self.db, endpoints).await?;

        for ep in endpoints {
            let resolved = match self.resolve_switch_or_power_shelf_node(
                &ids,
                ep.bmc_mac,
                SwitchOrPowerShelfRole::Switch,
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    results.push(SwitchComponentResult {
                        bmc_mac: ep.bmc_mac,
                        success: false,
                        error: Some(ComponentManagerError::Internal(error)),
                    });
                    continue;
                }
            };

            let device =
                build_switch_node_info(ep, &resolved, hostnames.get(&ep.nvos_mac).cloned());

            let request = rms::BatchSetPowerStateRequest {
                nodes: Some(rms::NodeSet {
                    nodes: vec![device],
                }),
                operation,
            };

            match red::instrumented(
                &self.instrumentation,
                "rms",
                "batch_set_power_state",
                self.power_client.batch_set_power_state(request),
            )
            .await
            {
                Ok(response) => {
                    let (success, error) =
                        summarize_power_batch(response.response.unwrap_or_default());
                    results.push(SwitchComponentResult {
                        bmc_mac: ep.bmc_mac,
                        success,
                        error: error.map(ComponentManagerError::Internal),
                    });
                }
                Err(e) => {
                    tracing::warn!(
                        bmc_mac_address = %ep.bmc_mac,
                        error = %e,
                        "RMS power control failed for switch"
                    );
                    results.push(SwitchComponentResult {
                        bmc_mac: ep.bmc_mac,
                        success: false,
                        error: Some(ComponentManagerError::Internal(e.to_string())),
                    });
                }
            }
        }

        Ok(results)
    }

    #[instrument(skip(self, bundle_version, options), fields(backend = "rms", force_update = options.force_update))]
    async fn queue_firmware_updates(
        &self,
        endpoints: &[SwitchEndpoint],
        bundle_version: &str,
        components: &[NvSwitchComponent],
        options: &FirmwareUpdateOptions,
    ) -> Result<Vec<SwitchComponentResult>, ComponentManagerError> {
        let macs: Vec<MacAddress> = endpoints.iter().map(|ep| ep.bmc_mac).collect();
        let mut ids = resolve_switch_identities(&self.db, &macs).await?;
        // Pre-ingestion (row-less) switches fall back to the expected inventory
        // keyed by BMC MAC. Every switch is rack-scale, so a declared rack_id is
        // expected; the BMC MAC doubles as the RMS node id.
        let pre_ingestion_macs: Vec<MacAddress> = macs
            .iter()
            .copied()
            .filter(|m| !ids.contains_key(m))
            .collect();
        ids.extend(resolve_pre_ingestion_switch_identities(&self.db, &pre_ingestion_macs).await?);
        let include_firmware_object = switch_update_includes_firmware_object(components);
        let include_system_image = switch_update_includes_system_image(components);
        let component_filters = switch_firmware_object_component_filters(components);
        // RMS runs one job per node, so an update covering both kinds cannot
        // submit both applies here: the second would be rejected while the
        // first is still active. NVOS goes first, because a BMC upgraded ahead
        // of it can expose a management port the running NVOS does not know
        // about, leaving NVOS unable to reach the BMC until it is itself
        // upgraded. Submit the NVOS apply and stage the firmware-object one for
        // the status poll that observes NVOS finish.
        let stage_firmware_object = include_firmware_object && include_system_image;

        let mut results = Vec::with_capacity(endpoints.len());
        let hostnames = resolve_switch_machine_interface_hostnames(&self.db, endpoints).await?;

        for ep in endpoints {
            let resolved = match self.resolve_switch_or_power_shelf_node(
                &ids,
                ep.bmc_mac,
                SwitchOrPowerShelfRole::Switch,
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    results.push(SwitchComponentResult {
                        bmc_mac: ep.bmc_mac,
                        success: false,
                        error: Some(ComponentManagerError::Internal(error)),
                    });
                    continue;
                }
            };

            let nvos_host_name = hostnames.get(&ep.nvos_mac).cloned();
            let mut success = true;
            let mut errors = Vec::new();
            let mut tracked_jobs = Vec::new();

            if include_system_image {
                let device = build_switch_node_info(ep, &resolved, nvos_host_name.clone());
                match apply_switch_system_image_request(
                    device,
                    resolved.identity,
                    bundle_version,
                    options,
                ) {
                    Ok(request) => match red::instrumented(
                        &self.instrumentation,
                        "rms",
                        "apply_switch_system_image",
                        self.client.apply_switch_system_image(request),
                    )
                    .await
                    {
                        Ok(response) => {
                            let (operation_success, error, job_id) =
                                summarize_switch_system_image_apply_response(
                                    response,
                                    &resolved.identity.node_id,
                                );

                            if !operation_success {
                                success = false;
                            }
                            if let Some(error) = error {
                                errors.push(error);
                            }
                            if operation_success {
                                if let Some(job_id) = job_id {
                                    tracked_jobs
                                        .push(RmsTrackedFirmwareJob::SwitchSystemImage(job_id));
                                }
                            } else if job_id.is_some() {
                                tracing::debug!(
                                    bmc_mac_address = %ep.bmc_mac,
                                    "RMS returned a switch system-image job id for a failed switch update; not tracking it"
                                );
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                bmc_mac_address = %ep.bmc_mac,
                                error = %e,
                                "RMS switch system-image update failed for switch"
                            );
                            success = false;
                            errors.push(e.to_string());
                        }
                    },
                    Err(e) => {
                        success = false;
                        errors.push(e.to_string());
                    }
                }
            }

            let mut staged_firmware_object = None;
            if stage_firmware_object {
                let system_image_job = tracked_jobs.iter().find_map(|job| match job {
                    RmsTrackedFirmwareJob::SwitchSystemImage(job_id) => Some(job_id.clone()),
                    _ => None,
                });
                if let Some(system_image_job) = system_image_job {
                    staged_firmware_object = Some(StagedFirmwareObject::Staged {
                        system_image_job,
                        trace_id: trace_propagation::correlation::current_id(),
                        config_json: bundle_version.to_owned(),
                        component_filters: component_filters.clone(),
                        options: options.clone(),
                    });
                } else {
                    // Nothing to sequence the firmware-object apply behind, so
                    // it would race the node's lock exactly as before. Report
                    // it instead.
                    success = false;
                    errors.push(
                        "firmware-object update was not submitted: the NVOS update for this \
                         switch produced no job to sequence it behind"
                            .to_owned(),
                    );
                }
            }

            if include_firmware_object && !stage_firmware_object {
                let device = build_switch_node_info(ep, &resolved, nvos_host_name);
                match apply_firmware_object_request(
                    device,
                    &resolved,
                    bundle_version,
                    options,
                    &component_filters,
                ) {
                    Ok(request) => match red::instrumented(
                        &self.instrumentation,
                        "rms",
                        "apply_firmware_object",
                        self.client.apply_firmware_object(request),
                    )
                    .await
                    {
                        Ok(response) => {
                            let (operation_success, error, job_id) =
                                summarize_firmware_object_apply_response(
                                    response,
                                    &resolved.identity.node_id,
                                );

                            if !operation_success {
                                success = false;
                            }
                            if let Some(error) = error {
                                errors.push(error);
                            }
                            if operation_success {
                                if let Some(job_id) = job_id {
                                    tracked_jobs
                                        .push(RmsTrackedFirmwareJob::FirmwareObject(job_id));
                                }
                            } else if job_id.is_some() {
                                tracing::debug!(
                                    bmc_mac_address = %ep.bmc_mac,
                                    "RMS returned a firmware-object job id for a failed switch update; not tracking it"
                                );
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                bmc_mac_address = %ep.bmc_mac,
                                error = %e,
                                "RMS firmware-object update failed for switch"
                            );
                            success = false;
                            errors.push(e.to_string());
                        }
                    },
                    Err(e) => {
                        success = false;
                        errors.push(e.to_string());
                    }
                }
            }

            // Persist the tracked jobs keyed by BMC MAC + kind (replacing any
            // prior set for this switch, including clearing it when empty) so
            // status queries survive a nico-api restart, for both ingested and
            // pre-ingestion switches.
            //
            // TODO: modify the behavior of the in memory map to only delete the relevant job and not clear all jobs for a given switch on every fw update.
            // For example, if we want to just update the System Image, we shouldnt clear the firmware object job ID from the in memory table (or in the DB)
            // Leave it as is for now.
            self.track_switch_firmware_jobs(ep.bmc_mac, tracked_jobs)
                .await;

            // The staged firmware-object phase is per switch and the latest
            // update owns it: install this update's, or clear one a superseded
            // update left behind, so the switch never has more than one
            // pending.
            {
                let mut staged = self.staged_firmware_objects.lock().unwrap();
                match staged_firmware_object {
                    Some(phase) => staged.insert(ep.bmc_mac, phase),
                    None => staged.remove(&ep.bmc_mac),
                };
            }

            results.push(SwitchComponentResult {
                bmc_mac: ep.bmc_mac,
                success,
                error: (!errors.is_empty())
                    .then(|| ComponentManagerError::Internal(errors.join("; "))),
            });
        }

        Ok(results)
    }

    #[instrument(skip(self), fields(backend = "rms"))]
    async fn get_firmware_status(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<SwitchFirmwareUpdateStatus>, ComponentManagerError> {
        let endpoint_jobs: Vec<Vec<RmsTrackedFirmwareJob>> = {
            let jobs = self.firmware_jobs.lock().unwrap();
            endpoints
                .iter()
                .map(|ep| jobs.get(&ep.bmc_mac).cloned().unwrap_or_default())
                .collect()
        };

        let mut statuses = Vec::with_capacity(endpoints.len());

        for (ep, in_memory_jobs) in endpoints.iter().zip(&endpoint_jobs) {
            let bmc_mac = ep.bmc_mac;
            // When the in-memory map has no jobs (e.g. after a pod restart), fall
            // back to the DB-persisted set written by queue_firmware_updates,
            // keyed by BMC MAC for both ingested and pre-ingestion switches.
            let jobs: Vec<RmsTrackedFirmwareJob> = if !in_memory_jobs.is_empty() {
                in_memory_jobs.clone()
            } else {
                match db::direct_dispatch_rms_job::get_firmware_jobs(&self.db, bmc_mac).await {
                    Ok(rows) => rows
                        .into_iter()
                        .filter_map(|(kind, job_id)| {
                            RmsTrackedFirmwareJob::from_persisted(kind, job_id)
                        })
                        .collect(),
                    Err(e) => {
                        tracing::warn!(
                            bmc_mac_address = %bmc_mac,
                            error = %e,
                            "failed to fetch persisted switch firmware job IDs from database"
                        );
                        Vec::new()
                    }
                }
            };

            let mut states = Vec::with_capacity(jobs.len());
            let mut errors = Vec::new();
            for job in &jobs {
                let (state, error) = self.poll_firmware_job(bmc_mac, job).await;
                states.push(state);
                if let Some(error) = error {
                    errors.push(error);
                }
            }

            // This poll owns the second half of an NVOS-then-firmware update:
            // it is the only place that observes the NVOS job finish and can
            // release the firmware-object apply staged behind it.
            let system_image_state = jobs
                .iter()
                .position(|job| matches!(job, RmsTrackedFirmwareJob::SwitchSystemImage(_)))
                .map(|index| states[index]);
            match self
                .advance_staged_firmware_object(ep, system_image_state)
                .await
            {
                Some(StagedFirmwareObjectOutcome::Submitted(job)) => {
                    let (state, error) = self.poll_firmware_job(bmc_mac, &job).await;
                    states.push(state);
                    if let Some(error) = error {
                        errors.push(error);
                    }
                }
                Some(StagedFirmwareObjectOutcome::Abandoned(error)) => {
                    states.push(FirmwareState::Failed);
                    errors.push(error);
                }
                // The firmware-object apply has not finished. Say so, because
                // the NVOS job stops speaking for the switch the moment it
                // completes, and the switch is not done until its
                // firmware-object half is submitted and tracked.
                Some(StagedFirmwareObjectOutcome::Waiting) => {
                    states.push(FirmwareState::InProgress)
                }
                None => {
                    // A concurrent poll may have published a follow-up after
                    // our snapshot. Its state has not been polled here yet.
                    if self
                        .firmware_jobs
                        .lock()
                        .unwrap()
                        .get(&bmc_mac)
                        .is_some_and(|current| current.iter().any(|job| !jobs.contains(job)))
                    {
                        states.push(FirmwareState::InProgress);
                    }
                }
            }

            if states.is_empty() {
                continue;
            }

            statuses.push(SwitchFirmwareUpdateStatus {
                bmc_mac,
                state: aggregate_firmware_job_states(&states),
                target_version: String::new(),
                error: (!errors.is_empty()).then(|| errors.join("; ")),
            });
        }

        Ok(statuses)
    }

    #[instrument(skip(self), fields(backend = "rms"))]
    async fn list_firmware_bundles(&self) -> Result<Vec<String>, ComponentManagerError> {
        list_firmware_object_ids(&self.instrumentation, self.client.as_ref()).await
    }

    #[instrument(skip(self, endpoints), fields(backend = "rms"))]
    async fn get_power_state(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<ComponentPowerStateResult>, ComponentManagerError> {
        let deadline = Instant::now() + RMS_POWER_READ_TIMEOUT;
        let macs: Vec<_> = endpoints.iter().map(|ep| ep.bmc_mac).collect();
        let prepare_nodes = async {
            let identities = resolve_switch_identities(&self.db, &macs).await?;
            let hostnames = resolve_switch_machine_interface_hostnames(&self.db, endpoints).await?;
            Ok(endpoints
                .iter()
                .map(|ep| {
                    self.resolve_switch_or_power_shelf_node(
                        &identities,
                        ep.bmc_mac,
                        SwitchOrPowerShelfRole::Switch,
                    )
                    .map(|resolved| {
                        build_switch_node_info(ep, &resolved, hostnames.get(&ep.nvos_mac).cloned())
                    })
                })
                .collect())
        };
        Ok(query_rms_power_states(
            &self.instrumentation,
            self.client.as_ref(),
            &macs,
            prepare_nodes,
            deadline,
        )
        .await)
    }

    #[instrument(skip(self), fields(backend = "rms"))]
    async fn get_slot_and_tray(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<SwitchSlotAndTrayResult>, ComponentManagerError> {
        let macs: Vec<MacAddress> = endpoints.iter().map(|ep| ep.bmc_mac).collect();
        let ids = resolve_switch_identities(&self.db, &macs).await?;
        let mut results = Vec::with_capacity(endpoints.len());
        let hostnames = resolve_switch_machine_interface_hostnames(&self.db, endpoints).await?;

        for ep in endpoints {
            let resolved = match self.resolve_switch_or_power_shelf_node(
                &ids,
                ep.bmc_mac,
                SwitchOrPowerShelfRole::Switch,
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    results.push(SwitchSlotAndTrayResult {
                        bmc_mac: ep.bmc_mac,
                        slot_number: None,
                        tray_index: None,
                        error: Some(error),
                    });
                    continue;
                }
            };

            let device =
                build_switch_node_info(ep, &resolved, hostnames.get(&ep.nvos_mac).cloned());

            let request = rms::BatchGetNodeDeviceInfoRequest {
                nodes: Some(rms::NodeSet {
                    nodes: vec![device],
                }),
            };

            match red::instrumented(
                &self.instrumentation,
                "rms",
                "batch_get_node_device_info",
                self.client.batch_get_node_device_info(request),
            )
            .await
            {
                Ok(info) => {
                    if info.status != rms::ReturnCode::Success as i32 {
                        let summary = if info.message.is_empty() {
                            format!("status {}", info.status)
                        } else {
                            info.message
                        };
                        results.push(SwitchSlotAndTrayResult {
                            bmc_mac: ep.bmc_mac,
                            slot_number: None,
                            tray_index: None,
                            error: Some(summary),
                        });
                        continue;
                    }

                    let observation =
                        classify_rms_switch_slot_and_tray(info.node_device_details.first());
                    results.push(SwitchSlotAndTrayResult {
                        bmc_mac: ep.bmc_mac,
                        slot_number: observation.slot_number,
                        tray_index: observation.tray_index,
                        error: observation.error,
                    });
                }
                Err(error) => {
                    tracing::warn!(
                        bmc_mac_address = %ep.bmc_mac,
                        error = %error,
                        "RMS get slot and tray failed for switch"
                    );
                    results.push(SwitchSlotAndTrayResult {
                        bmc_mac: ep.bmc_mac,
                        slot_number: None,
                        tray_index: None,
                        error: Some(error.to_string()),
                    });
                }
            }
        }

        Ok(results)
    }

    #[instrument(skip(self, domain_name), fields(backend = "rms"))]
    async fn configure_switch_certificate(
        &self,
        endpoint: &SwitchEndpoint,
        domain_name: Option<&str>,
        services: Option<&[i32]>,
    ) -> Result<String, ComponentManagerError> {
        let ids = resolve_switch_certificate_identities(
            &self.db,
            std::slice::from_ref(&endpoint.bmc_mac),
        )
        .await?;

        let resolved = match self.resolve_switch_or_power_shelf_node(
            &ids,
            endpoint.bmc_mac,
            SwitchOrPowerShelfRole::Switch,
        ) {
            Ok(resolved) => resolved,
            Err(error) => {
                return Err(ComponentManagerError::Internal(error));
            }
        };

        let hostnames =
            resolve_switch_machine_interface_hostnames(&self.db, std::slice::from_ref(endpoint))
                .await?;

        let device = build_switch_node_info(
            endpoint,
            &resolved,
            hostnames.get(&endpoint.nvos_mac).cloned(),
        );

        let node_id = device.node_id.clone();

        rms_configure_switch_certificate(
            &self.instrumentation,
            self.client.as_ref(),
            vec![device],
            Some(&node_id),
            domain_name,
            services,
        )
        .await
    }

    #[instrument(skip(self, endpoints, domain_name, services), fields(backend = "rms"))]
    async fn batch_configure_switch_certificate(
        &self,
        endpoints: &[SwitchCertificateEndpoint],
        domain_name: Option<&str>,
        services: Option<&[i32]>,
    ) -> Result<String, ComponentManagerError> {
        if endpoints.is_empty() {
            return Err(ComponentManagerError::RejectedBeforeDispatch(
                "switch certificate configuration requires at least one endpoint".to_string(),
            ));
        }

        // Node resolution completes before RMS receives the mutation, so a
        // preparation failure is safe for the rack controller to retry.
        let nodes = self
            .resolve_switch_certificate_nodes(endpoints)
            .await
            .map_err(|error| ComponentManagerError::RejectedBeforeDispatch(error.to_string()))?;

        rms_configure_switch_certificate(
            &self.instrumentation,
            self.client.as_ref(),
            nodes,
            None,
            domain_name,
            services,
        )
        .await
    }

    #[instrument(skip(self), fields(backend = "rms", job_id))]
    async fn get_configure_switch_certificate_job_status(
        &self,
        job_id: &str,
    ) -> Result<ConfigureSwitchCertificateJobStatus, ComponentManagerError> {
        rms_get_configure_switch_certificate_job_status(
            self.client.as_ref(),
            job_id,
            &self.instrumentation,
        )
        .await
    }

    #[instrument(skip(self, endpoints, domain_name), fields(backend = "rms"))]
    async fn batch_reset_sdn_factory_default(
        &self,
        endpoints: &[SwitchEndpoint],
        domain_name: Option<&str>,
    ) -> Result<Vec<SwitchResetResponse>, ComponentManagerError> {
        self.submit_switch_reset_batch(endpoints, RmsJobKind::SwitchSdnFactoryReset, domain_name)
            .await
    }

    #[instrument(skip(self, bmc_macs), fields(backend = "rms"))]
    async fn get_sdn_factory_reset_status(
        &self,
        bmc_macs: &[MacAddress],
    ) -> Result<Vec<ComponentResetStatus>, ComponentManagerError> {
        self.get_component_reset_status(bmc_macs, RmsJobKind::SwitchSdnFactoryReset)
            .await
    }

    #[instrument(skip(self, bmc_macs), fields(backend = "rms"))]
    async fn get_nvos_factory_reset_status(
        &self,
        bmc_macs: &[MacAddress],
    ) -> Result<Vec<ComponentResetStatus>, ComponentManagerError> {
        self.get_component_reset_status(bmc_macs, RmsJobKind::SwitchNvosFactoryReset)
            .await
    }

    #[instrument(skip(self, endpoints, tls_server_domain), fields(backend = "rms"))]
    async fn batch_reset_switch_factory_default(
        &self,
        endpoints: &[SwitchEndpoint],
        tls_server_domain: Option<&str>,
    ) -> Result<Vec<SwitchResetResponse>, ComponentManagerError> {
        self.submit_switch_reset_batch(
            endpoints,
            RmsJobKind::SwitchNvosFactoryReset,
            tls_server_domain,
        )
        .await
    }

    #[instrument(skip(self), fields(backend = "rms", job_id))]
    async fn get_switch_factory_reset_job_status(
        &self,
        job_id: &str,
    ) -> Result<SwitchFactoryResetJobStatus, ComponentManagerError> {
        rms_get_switch_factory_reset_job_status(&self.instrumentation, self.client.as_ref(), job_id)
            .await
    }

    #[instrument(skip(self, endpoints, services), fields(backend = "rms"))]
    async fn batch_disable_switch_mtls(
        &self,
        endpoints: &[SwitchEndpoint],
        services: &[i32],
    ) -> Result<String, ComponentManagerError> {
        if endpoints.is_empty() {
            return Err(ComponentManagerError::RejectedBeforeDispatch(
                "switch mTLS disable requires at least one endpoint".to_string(),
            ));
        }

        if services.is_empty() {
            return Err(ComponentManagerError::RejectedBeforeDispatch(
                "switch mTLS disable requires at least one service".to_string(),
            ));
        }

        // Node resolution completes before RMS receives the mutation, so a
        // preparation failure is safe for the caller to retry.
        let reject = |error: ComponentManagerError| {
            ComponentManagerError::RejectedBeforeDispatch(error.to_string())
        };
        let macs: Vec<MacAddress> = endpoints.iter().map(|endpoint| endpoint.bmc_mac).collect();
        let identities = resolve_switch_certificate_identities(&self.db, &macs)
            .await
            .map_err(reject)?;
        let hostnames = resolve_switch_machine_interface_hostnames(&self.db, endpoints)
            .await
            .map_err(reject)?;
        let mut nodes = Vec::with_capacity(endpoints.len());

        for endpoint in endpoints {
            let resolved = self
                .resolve_switch_or_power_shelf_node(
                    &identities,
                    endpoint.bmc_mac,
                    SwitchOrPowerShelfRole::Switch,
                )
                .map_err(ComponentManagerError::RejectedBeforeDispatch)?;

            nodes.push(build_switch_node_info(
                endpoint,
                &resolved,
                hostnames.get(&endpoint.nvos_mac).cloned(),
            ));
        }

        rms_batch_disable_switch_mtls(&self.instrumentation, self.client.as_ref(), nodes, services)
            .await
    }

    #[instrument(skip(self), fields(backend = "rms", job_id))]
    async fn get_disable_switch_mtls_job_status(
        &self,
        job_id: &str,
    ) -> Result<SwitchMtlsDisableJobStatus, ComponentManagerError> {
        rms_get_switch_mtls_disable_job_status(&self.instrumentation, self.client.as_ref(), job_id)
            .await
    }

    #[instrument(skip(self, endpoints, topology), fields(backend = "rms"))]
    async fn configure_scale_up_fabric_manager(
        &self,
        endpoints: &[SwitchEndpoint],
        topology: RackHardwareTopology,
    ) -> Result<String, ComponentManagerError> {
        let nodes = self.resolve_scale_up_fabric_nodes(endpoints).await?;

        let response = red::instrumented(
            &self.instrumentation,
            "rms",
            "configure_scale_up_fabric_manager_v2",
            self.client.configure_scale_up_fabric_manager_v2(
                rms_v2::ConfigureScaleUpFabricManagerRequest {
                    layout: None,
                    nodes: Some(rms::NodeSet { nodes }),
                    // RMS selects the V2 primary across the supplied fabric.
                    primary_switch_node_id: None,
                    domain: None,
                    config: Some(rms_v2::ScaleUpFabricConfig {
                        topology_type: topology.to_string(),
                        extra_static_configs: Vec::new(),
                        ha_config: None,
                    }),
                },
            ),
        )
        .await?;

        scale_up_fabric_manager_job_id_from_rms(response)
    }

    #[instrument(skip(self), fields(backend = "rms", job_id))]
    async fn get_scale_up_fabric_manager_job_status(
        &self,
        job_id: &str,
    ) -> Result<Option<ScaleUpFabricManagerJobStatus>, ComponentManagerError> {
        let response = match red::instrumented(
            &self.instrumentation,
            "rms",
            "get_job_status",
            self.client.get_job_status(rms::GetJobStatusRequest {
                job_id: job_id.to_string(),
                include_child_job_states: false,
            }),
        )
        .await
        {
            Err(RackManagerError::ApiInvocationError(status))
                if status.code() == tonic::Code::NotFound =>
            {
                return Ok(None);
            }
            result => result?,
        };

        Ok(scale_up_fabric_job_status_from_rms(job_id, response))
    }

    #[instrument(skip(self, endpoints), fields(backend = "rms"))]
    async fn get_scale_up_fabric_status(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<ScaleUpFabricStatus, ComponentManagerError> {
        let nodes = self.resolve_scale_up_fabric_nodes(endpoints).await?;

        let response = red::instrumented(
            &self.instrumentation,
            "rms",
            "get_scale_up_fabric_status",
            self.client
                .get_scale_up_fabric_status(rms::GetScaleUpFabricStatusRequest {
                    nodes: Some(rms::NodeSet { nodes }),
                    domain: None,
                }),
        )
        .await?;

        Ok(scale_up_fabric_status_from_rms(response))
    }

    #[instrument(skip(self, endpoints), fields(backend = "rms"))]
    async fn batch_get_scale_up_fabric_service_status(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<ScaleUpFabricServiceStatuses, ComponentManagerError> {
        let nodes = self.resolve_scale_up_fabric_nodes(endpoints).await?;

        let response = red::instrumented(
            &self.instrumentation,
            "rms",
            "batch_get_scale_up_fabric_service_status",
            self.client.batch_get_scale_up_fabric_service_status(
                rms::BatchGetScaleUpFabricServiceStatusRequest {
                    nodes: Some(rms::NodeSet { nodes }),
                },
            ),
        )
        .await?;

        Ok(scale_up_fabric_service_statuses_from_rms(response))
    }

    #[instrument(skip(self, endpoint, next_password), fields(backend = "rms", bmc_mac = %endpoint.bmc_mac))]
    async fn ensure_password_rotation(
        &self,
        endpoint: &SwitchEndpoint,
        next_password: &str,
    ) -> Result<String, ComponentManagerError> {
        let macs = std::slice::from_ref(&endpoint.bmc_mac);
        let mut identities = resolve_switch_identities(&self.db, macs).await?;
        // Initial password rotation precedes managed switch creation. A managed
        // row with missing rack metadata must not fall back to expected inventory.
        if !identities.contains_key(&endpoint.bmc_mac)
            && db::switch::find_ids_by_bmc_macs(&self.db, macs)
                .await
                .map_err(|error| {
                    ComponentManagerError::Internal(format!(
                        "failed to look up switch for password rotation: {error}"
                    ))
                })?
                .is_empty()
        {
            identities.extend(resolve_pre_ingestion_switch_identities(&self.db, macs).await?);
        }

        let resolved = self
            .resolve_switch_or_power_shelf_node(
                &identities,
                endpoint.bmc_mac,
                SwitchOrPowerShelfRole::Switch,
            )
            .map_err(ComponentManagerError::Internal)?;

        let hostnames =
            resolve_switch_machine_interface_hostnames(&self.db, std::slice::from_ref(endpoint))
                .await?;

        let device = build_switch_password_rotation_node_info(
            endpoint,
            &resolved,
            hostnames.get(&endpoint.nvos_mac).cloned(),
        );

        rms_ensure_switch_password_rotation(
            &self.instrumentation,
            self.client.as_ref(),
            device,
            &endpoint.nvos_credentials,
            next_password,
        )
        .await
    }

    #[instrument(skip(self), fields(backend = "rms", job_id))]
    async fn get_password_rotation_job_status(
        &self,
        job_id: &str,
    ) -> Result<SwitchPasswordRotationState, ComponentManagerError> {
        rms_get_switch_password_rotation_job_status(
            &self.instrumentation,
            self.client.as_ref(),
            job_id,
        )
        .await
    }
}

/// Submits one resumable password-convergence attempt.
///
/// A returned job ID is the handle for later reconciliation. A successful RMS
/// response without a job ID is not accepted as convergence evidence because
/// older RMS builds used that shape for non-resumable synchronous work.
async fn rms_ensure_switch_password_rotation(
    instrumentation: &carbide_instrument::Instrumentation,
    client: &dyn RmsApi,
    device: rms::NodeInfo,
    current_credentials: &Credentials,
    next_password: &str,
) -> Result<String, ComponentManagerError> {
    let Credentials::UsernamePassword {
        username,
        password: current_password,
    } = current_credentials;

    if username.is_empty() || current_password.is_empty() || next_password.is_empty() {
        return Err(ComponentManagerError::RejectedBeforeDispatch(
            "switch password rotation requires non-empty username, current password, and next password"
                .to_string(),
        ));
    }

    let request = rms::UpdateSwitchSystemPasswordRequest {
        nodes: Some(rms::NodeSet {
            nodes: vec![device],
        }),
        username: username.clone(),
        password: next_password.to_string(),
    };

    let response = red::instrumented(
        instrumentation,
        "rms",
        "update_switch_system_password",
        client.update_switch_system_password(request),
    )
    .await
    .map_err(|error| match error {
        RackManagerError::ApiInvocationError(status)
            if status.code() == tonic::Code::InvalidArgument =>
        {
            ComponentManagerError::RejectedBeforeDispatch(
                "RMS rejected the switch password rotation request".to_string(),
            )
        }
        RackManagerError::ApiInvocationError(status)
            if status.code() == tonic::Code::Unimplemented =>
        {
            ComponentManagerError::Unsupported(
                "RMS does not support switch password rotation".to_string(),
            )
        }
        _ => ComponentManagerError::OperationOutcomeUnknown(
            "RMS switch password request returned no durable job ID".to_string(),
        ),
    })?;

    let batch = response.response.ok_or_else(|| {
        ComponentManagerError::OperationOutcomeUnknown(
            "RMS switch password rotation returned no operation response or job ID".to_string(),
        )
    })?;

    // A job ID enables early completion observation. NICo retains the exact
    // current-to-target credential transition because RMS can lose this handle
    // after a restart and safely resume the same request.
    if !batch.job_id.is_empty() {
        return Ok(batch.job_id);
    }

    Err(ComponentManagerError::OperationOutcomeUnknown(format!(
        "RMS switch password rotation returned no job ID (status {}); the operation outcome is unknown",
        batch.status
    )))
}

/// Maps a backend job record to the backend-neutral rotation state.
fn map_rms_password_rotation_state(job: &rms::JobStatus) -> SwitchPasswordRotationState {
    match rms::JobExecutionState::try_from(job.execution_state) {
        Ok(rms::JobExecutionState::Queued | rms::JobExecutionState::Running) => {
            SwitchPasswordRotationState::Pending
        }
        Ok(rms::JobExecutionState::Completed) => SwitchPasswordRotationState::Completed,
        Ok(rms::JobExecutionState::Failed) => SwitchPasswordRotationState::Failed,
        Ok(rms::JobExecutionState::Unspecified) | Err(_) => SwitchPasswordRotationState::Unknown,
    }
}

/// Submits switch resets and associates each admission result with its BMC MAC.
async fn rms_batch_reset_switch(
    instrumentation: &carbide_instrument::Instrumentation,
    client: &dyn RmsApi,
    switches: Vec<(MacAddress, rms::NodeInfo)>,
    job_kind: RmsJobKind,
    domain_name: Option<&str>,
) -> Result<Vec<SwitchResetResponse>, ComponentManagerError> {
    let submitted_switches: Vec<_> = switches
        .iter()
        .map(|(bmc_mac, node)| (*bmc_mac, node.node_id.clone()))
        .collect();
    let nodes = Some(rms::NodeSet {
        nodes: switches.into_iter().map(|(_, node)| node).collect(),
    });
    let domain = domain_name.map(str::to_owned);
    let job_labels = job_kind.to_labels()?;
    let response = match job_kind {
        RmsJobKind::SwitchSdnFactoryReset => red::instrumented(
            instrumentation,
            "rms",
            "batch_reset_switch_sdn_factory_default",
            client.batch_reset_switch_sdn_factory_default(
                rms::BatchResetSwitchSdnFactoryDefaultRequest { nodes, domain },
            ),
        )
        .await
        .map(|response| response.response),
        RmsJobKind::SwitchNvosFactoryReset => red::instrumented(
            instrumentation,
            "rms",
            "batch_reset_switch_factory_default",
            client.batch_reset_switch_factory_default(rms::BatchResetSwitchFactoryDefaultRequest {
                nodes,
                domain,
                allow_ssh_fallback: true,
            }),
        )
        .await
        .map(|response| response.response),
        RmsJobKind::FirmwareObject | RmsJobKind::SwitchSystemImage => {
            return Err(ComponentManagerError::Internal(format!(
                "expected a reset job kind, got {job_kind:?}"
            )));
        }
    };
    let batch = response
        .map_err(|error| match error {
            // Only Unimplemented proves that the submission accepted no reset work.
            RackManagerError::ApiInvocationError(status)
                if status.code() == tonic::Code::Unimplemented =>
            {
                ComponentManagerError::Unsupported(format!(
                    "RMS does not support {}",
                    job_labels.operation
                ))
            }
            error => ComponentManagerError::OperationOutcomeUnknown(format!(
                "RMS {} submission returned no observable result: {error}",
                job_labels.operation
            )),
        })?
        .ok_or_else(|| {
            ComponentManagerError::OperationOutcomeUnknown(format!(
                "RMS {} response is missing its batch response",
                job_labels.operation
            ))
        })?;
    interpret_switch_reset_response(batch, submitted_switches, job_kind)
}

/// Interprets action-specific RMS admission records into common per-switch results.
fn interpret_switch_reset_response(
    batch: rms::NodeBatchResponse,
    submitted_switches: Vec<(MacAddress, String)>,
    job_kind: RmsJobKind,
) -> Result<Vec<SwitchResetResponse>, ComponentManagerError> {
    let job_labels = job_kind.to_labels()?;
    let node_results_by_id: HashMap<_, _> = batch
        .node_results
        .iter()
        .map(|result| (result.node_id.as_str(), result))
        .collect();
    let validation = if job_kind == RmsJobKind::SwitchSdnFactoryReset {
        let submitted_node_ids: Vec<_> = submitted_switches
            .iter()
            .map(|(_, node_id)| node_id.clone())
            .collect();
        validate_sdn_reset_batch_response(&batch, &submitted_node_ids)
    } else if node_results_by_id.len() != batch.node_results.len() {
        Err("contains duplicate node IDs")
    } else {
        Ok(())
    };
    if let Err(error) = validation {
        // Preserve a candidate handle for investigation without recording
        // it as an accepted reset.
        if !batch.job_id.trim().is_empty() {
            tracing::warn!(
                rms_job_id = %batch.job_id,
                operation = job_labels.operation,
                error,
                "RMS reset response was ambiguous; inspect candidate job before retrying"
            );
        }
        return Err(ComponentManagerError::OperationOutcomeUnknown(format!(
            "RMS {} response {error}",
            job_labels.operation
        )));
    }
    let all_rejected = batch
        .stats
        .as_ref()
        .is_some_and(|stats| stats.successful_nodes == 0);
    let parent_job_id = (!batch.job_id.trim().is_empty()).then_some(batch.job_id.as_str());

    Ok(submitted_switches
        .into_iter()
        .map(|(bmc_mac, node_id)| {
            let node_result = node_results_by_id.get(node_id.as_str());
            let status = match job_kind {
                // SDN lists only rejections. Validated counts establish whether
                // an omitted node was accepted or the entire batch was rejected.
                RmsJobKind::SwitchSdnFactoryReset => {
                    Some(if all_rejected || node_result.is_some() {
                        rms::ReturnCode::Failure
                    } else {
                        rms::ReturnCode::Success
                    })
                }
                // NVOS explicitly reports every accepted or rejected node.
                RmsJobKind::SwitchNvosFactoryReset => {
                    node_result.and_then(|result| rms::ReturnCode::try_from(result.status).ok())
                }
                RmsJobKind::FirmwareObject | RmsJobKind::SwitchSystemImage => None,
            };
            let error = match status {
                Some(rms::ReturnCode::Failure) => {
                    let reason = node_result
                        .map(|result| result.error_message.as_str())
                        .filter(|message| !message.is_empty())
                        .unwrap_or(&batch.message);
                    Some(ComponentManagerError::RejectedBeforeDispatch(format!(
                        "RMS rejected {} for node {node_id}: {reason}",
                        job_labels.operation
                    )))
                }
                Some(rms::ReturnCode::Success) if parent_job_id.is_some() => None,
                Some(rms::ReturnCode::Success) => {
                    Some(ComponentManagerError::OperationOutcomeUnknown(
                        "RMS accepted the reset but returned no job reference".into(),
                    ))
                }
                _ => Some(ComponentManagerError::OperationOutcomeUnknown(format!(
                    "RMS did not establish {} acceptance for node {node_id}",
                    job_labels.operation
                ))),
            };
            SwitchResetResponse {
                result: SwitchComponentResult {
                    bmc_mac,
                    success: error.is_none(),
                    error,
                },
                parent_job_id: parent_job_id.map(str::to_owned),
            }
        })
        .collect())
}

/// Verifies that RMS accounts for every submitted node before acceptance is inferred.
fn validate_sdn_reset_batch_response(
    batch: &rms::NodeBatchResponse,
    submitted_node_ids: &[String],
) -> Result<(), &'static str> {
    let stats = batch.stats.as_ref().ok_or("is missing node counts")?;
    if stats.total_nodes as usize != submitted_node_ids.len()
        || stats.successful_nodes.checked_add(stats.failed_nodes) != Some(stats.total_nodes)
    {
        return Err("has inconsistent node counts");
    }
    let expected_status = if stats.failed_nodes == 0 {
        rms::ReturnCode::Success
    } else {
        rms::ReturnCode::Failure
    };
    if batch.status != expected_status as i32 {
        return Err("has a status that contradicts its node counts");
    }

    let mut unreported_node_ids: HashSet<_> =
        submitted_node_ids.iter().map(String::as_str).collect();
    if unreported_node_ids.len() != submitted_node_ids.len() {
        return Err("cannot distinguish duplicate submitted node IDs");
    }
    for result in &batch.node_results {
        let node_id = result.node_id.as_str();
        if !unreported_node_ids.remove(node_id) {
            return Err("contains unknown or duplicate node IDs");
        }
        if result.status != rms::ReturnCode::Failure as i32 {
            return Err("contains a node result that is not a rejection");
        }
    }

    // RMS lists only rejections. Partial acceptance requires every rejection
    // to be identified. Parent-job creation can fail before RMS lists every
    // rejected node, in which case the zero successful count rejects the batch.
    if stats.successful_nodes > 0 && batch.node_results.len() != stats.failed_nodes as usize {
        return Err("does not identify every rejected node");
    }
    Ok(())
}

/// Names an asynchronous switch operation in aggregated RMS job diagnostics.
#[derive(Clone, Copy)]
struct RmsSwitchJobLabels {
    /// Operation description used in messages, such as `switch factory-reset`.
    operation: &'static str,

    /// Noun for the outcome that cannot be established, such as `reset`.
    outcome: &'static str,
}

trait RmsJobKindExt {
    fn to_labels(self) -> Result<RmsSwitchJobLabels, ComponentManagerError>;
}

impl RmsJobKindExt for RmsJobKind {
    fn to_labels(self) -> Result<RmsSwitchJobLabels, ComponentManagerError> {
        match self {
            Self::SwitchSdnFactoryReset => Ok(SDN_RESET_JOB_LABELS),
            Self::SwitchNvosFactoryReset => Ok(FACTORY_RESET_JOB_LABELS),
            Self::FirmwareObject | Self::SwitchSystemImage => Err(ComponentManagerError::Internal(
                format!("expected a reset job kind, got {self:?}"),
            )),
        }
    }
}

const SDN_RESET_JOB_LABELS: RmsSwitchJobLabels = RmsSwitchJobLabels {
    operation: "switch SDN factory-reset",
    outcome: "reset",
};

const FACTORY_RESET_JOB_LABELS: RmsSwitchJobLabels = RmsSwitchJobLabels {
    operation: "switch factory-reset",
    outcome: "reset",
};

const MTLS_DISABLE_JOB_LABELS: RmsSwitchJobLabels = RmsSwitchJobLabels {
    operation: "switch mTLS-disable",
    outcome: "disable",
};

/// Aggregate state of an RMS parent job and its per-switch children.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RmsSwitchJobTreeState {
    Pending,
    Completed,
    Failed,
}

impl From<RmsSwitchJobTreeState> for SwitchFactoryResetState {
    fn from(state: RmsSwitchJobTreeState) -> Self {
        match state {
            RmsSwitchJobTreeState::Pending => Self::Pending,
            RmsSwitchJobTreeState::Completed => Self::Completed,
            RmsSwitchJobTreeState::Failed => Self::Failed,
        }
    }
}

impl From<RmsSwitchJobTreeState> for SwitchMtlsDisableState {
    fn from(state: RmsSwitchJobTreeState) -> Self {
        match state {
            RmsSwitchJobTreeState::Pending => Self::Pending,
            RmsSwitchJobTreeState::Completed => Self::Completed,
            RmsSwitchJobTreeState::Failed => Self::Failed,
        }
    }
}

fn rms_switch_job_failure(labels: RmsSwitchJobLabels, job: &rms::JobStatus) -> String {
    let error_code = rms::JobError::try_from(job.error_code).map_or_else(
        |_| format!("unknown({})", job.error_code),
        |error| error.as_str_name().to_string(),
    );

    let node = job
        .node_id
        .as_deref()
        .map(|node_id| format!(" for node {node_id}"))
        .unwrap_or_default();

    let message = if job.error_message.trim().is_empty() {
        "no error message".to_string()
    } else {
        job.error_message.clone()
    };

    format!(
        "{} job {}{node} failed with {error_code}: {message}",
        labels.operation, job.job_id
    )
}

/// Aggregates the parent and per-switch RMS jobs into one backend-neutral state.
///
/// A completed parent is not sufficient evidence of success. RMS creates one child
/// job per target switch, so completion requires every child declared by the parent to
/// be present and completed. A missing child remains pending because RMS may expose it
/// on a later poll. A missing parent or unknown execution state cannot establish the
/// outcome and is reported as [`ComponentManagerError::OperationOutcomeUnknown`].
fn summarize_rms_switch_job_tree(
    labels: RmsSwitchJobLabels,
    job_id: &str,
    jobs: &[rms::JobStatus],
) -> Result<(RmsSwitchJobTreeState, Option<String>), ComponentManagerError> {
    let parent = jobs
        .iter()
        .find(|job| job.job_id == job_id)
        .ok_or_else(|| {
            ComponentManagerError::OperationOutcomeUnknown(format!(
                "RMS returned no state for {} job {job_id}; the {} outcome is unknown",
                labels.operation, labels.outcome
            ))
        })?;

    let children: Vec<&rms::JobStatus> = jobs
        .iter()
        .filter(|job| {
            job.job_id != job_id
                && (job.parent_job_id.as_deref() == Some(job_id)
                    || parent
                        .child_job_ids
                        .iter()
                        .any(|child_job_id| child_job_id == &job.job_id))
        })
        .collect();

    // Child failures identify the affected switch and therefore provide more useful
    // diagnostics than the aggregate parent failure.
    if let Some(failed) = children.iter().find(|job| {
        matches!(
            rms::JobExecutionState::try_from(job.execution_state),
            Ok(rms::JobExecutionState::Failed)
        )
    }) {
        return Ok((
            RmsSwitchJobTreeState::Failed,
            Some(rms_switch_job_failure(labels, failed)),
        ));
    }

    if matches!(
        rms::JobExecutionState::try_from(parent.execution_state),
        Ok(rms::JobExecutionState::Failed)
    ) {
        return Ok((
            RmsSwitchJobTreeState::Failed,
            Some(rms_switch_job_failure(labels, parent)),
        ));
    }

    // A successful reset must include per-switch evidence. Keep polling when RMS has
    // not exposed any children yet or omits a child declared by the parent.
    let mut pending = children.is_empty()
        || parent.child_job_ids.iter().any(|child_job_id| {
            !children
                .iter()
                .any(|job| job.job_id.as_str() == child_job_id)
        });

    for job in std::iter::once(parent).chain(children) {
        match rms::JobExecutionState::try_from(job.execution_state) {
            Ok(rms::JobExecutionState::Queued | rms::JobExecutionState::Running) => {
                pending = true;
            }
            Ok(rms::JobExecutionState::Completed) => {}
            Ok(rms::JobExecutionState::Failed) => {
                return Ok((
                    RmsSwitchJobTreeState::Failed,
                    Some(rms_switch_job_failure(labels, job)),
                ));
            }
            Ok(rms::JobExecutionState::Unspecified) | Err(_) => {
                return Err(ComponentManagerError::OperationOutcomeUnknown(format!(
                    "RMS {} job {} returned unknown execution state {}; the {} outcome is unknown",
                    labels.operation, job.job_id, job.execution_state, labels.outcome
                )));
            }
        }
    }

    let state = if pending {
        RmsSwitchJobTreeState::Pending
    } else {
        RmsSwitchJobTreeState::Completed
    };

    Ok((state, None))
}

fn summarize_rms_switch_factory_reset_jobs(
    job_id: &str,
    jobs: &[rms::JobStatus],
) -> Result<SwitchFactoryResetJobStatus, ComponentManagerError> {
    let (state, error) = summarize_rms_switch_job_tree(FACTORY_RESET_JOB_LABELS, job_id, jobs)?;

    Ok(SwitchFactoryResetJobStatus {
        state: state.into(),
        error,
    })
}

fn summarize_rms_switch_mtls_disable_jobs(
    job_id: &str,
    jobs: &[rms::JobStatus],
) -> Result<SwitchMtlsDisableJobStatus, ComponentManagerError> {
    let (state, error) = summarize_rms_switch_job_tree(MTLS_DISABLE_JOB_LABELS, job_id, jobs)?;

    Ok(SwitchMtlsDisableJobStatus {
        state: state.into(),
        error,
    })
}

/// Reads the RMS parent and child job states for one asynchronous switch operation.
///
/// Once submission returned a durable handle, a rejected or missing observation does
/// not prove that the operation never started, so those cases preserve the unknown
/// outcome.
async fn rms_get_switch_job_tree(
    instrumentation: &carbide_instrument::Instrumentation,
    client: &dyn RmsApi,
    labels: RmsSwitchJobLabels,
    job_id: &str,
) -> Result<Vec<rms::JobStatus>, ComponentManagerError> {
    if job_id.trim().is_empty() {
        return Err(ComponentManagerError::InvalidArgument(format!(
            "{} job ID must be non-empty",
            labels.operation
        )));
    }

    let request = rms::GetJobStatusRequest {
        job_id: job_id.to_string(),
        include_child_job_states: true,
    };

    match red::instrumented(
        instrumentation,
        "rms",
        "get_job_status",
        client.get_job_status(request),
    )
    .await
    {
        Ok(response) => Ok(response.job_states),
        Err(RackManagerError::ApiInvocationError(status)) => match status.code() {
            tonic::Code::NotFound => Err(ComponentManagerError::OperationOutcomeUnknown(format!(
                "RMS has no state for {} job {job_id}; the {} outcome is unknown",
                labels.operation, labels.outcome
            ))),
            tonic::Code::InvalidArgument => {
                Err(ComponentManagerError::OperationOutcomeUnknown(format!(
                    "RMS rejected observation of {} job {job_id}; the {} outcome is unknown",
                    labels.operation, labels.outcome
                )))
            }
            tonic::Code::Unimplemented => Err(ComponentManagerError::Unsupported(format!(
                "RMS does not support {} job status",
                labels.operation
            ))),
            tonic::Code::Unavailable
            | tonic::Code::DeadlineExceeded
            | tonic::Code::Cancelled
            | tonic::Code::ResourceExhausted => Err(ComponentManagerError::Unavailable(format!(
                "RMS {} job status is temporarily unavailable",
                labels.operation
            ))),
            _ => Err(ComponentManagerError::Rms(format!(
                "RMS could not read {} job {job_id}: {status}",
                labels.operation
            ))),
        },
        Err(RackManagerError::TlsError(_)) => Err(ComponentManagerError::Unavailable(format!(
            "RMS {} job status is temporarily unavailable",
            labels.operation
        ))),
    }
}

/// Reads and aggregates the RMS parent and child states for a factory reset.
async fn rms_get_switch_factory_reset_job_status(
    instrumentation: &carbide_instrument::Instrumentation,
    client: &dyn RmsApi,
    job_id: &str,
) -> Result<SwitchFactoryResetJobStatus, ComponentManagerError> {
    let jobs =
        rms_get_switch_job_tree(instrumentation, client, FACTORY_RESET_JOB_LABELS, job_id).await?;

    summarize_rms_switch_factory_reset_jobs(job_id, &jobs)
}

/// Reads and aggregates the RMS parent and child states for an mTLS disable.
async fn rms_get_switch_mtls_disable_job_status(
    instrumentation: &carbide_instrument::Instrumentation,
    client: &dyn RmsApi,
    job_id: &str,
) -> Result<SwitchMtlsDisableJobStatus, ComponentManagerError> {
    let jobs =
        rms_get_switch_job_tree(instrumentation, client, MTLS_DISABLE_JOB_LABELS, job_id).await?;

    summarize_rms_switch_mtls_disable_jobs(job_id, &jobs)
}

/// Submits one mTLS-disable batch and requires a durable job handle.
async fn rms_batch_disable_switch_mtls(
    instrumentation: &carbide_instrument::Instrumentation,
    client: &dyn RmsApi,
    nodes: Vec<rms::NodeInfo>,
    services: &[i32],
) -> Result<String, ComponentManagerError> {
    let request = rms::BatchDisableSwitchMtlsRequest {
        nodes: Some(rms::NodeSet { nodes }),
        services: services.to_vec(),
    };

    let response = red::instrumented(
        instrumentation,
        "rms",
        "batch_disable_switch_mtls",
        client.batch_disable_switch_mtls(request),
    )
    .await
    .map_err(|error| match error {
        // The contract guarantees that an unimplemented RPC accepted no work. Other
        // status or transport failures can arrive after dispatch, so they must not
        // invite an automatic retry.
        RackManagerError::ApiInvocationError(status)
            if status.code() == tonic::Code::Unimplemented =>
        {
            ComponentManagerError::Unsupported(
                "RMS does not support switch mTLS disable".to_string(),
            )
        }
        // Report the full RMS error: callers have no other way to judge why the
        // outcome is unknown. This relies on RMS not echoing credentials in its
        // error text.
        error => ComponentManagerError::OperationOutcomeUnknown(format!(
            "RMS switch mTLS-disable submission failed and returned no durable job ID: {error}"
        )),
    })?;

    let batch = response.response.ok_or_else(|| {
        ComponentManagerError::OperationOutcomeUnknown(
            "RMS switch mTLS-disable submission returned no operation response or job ID"
                .to_string(),
        )
    })?;

    let status = batch.status;
    let (success, error, job_id) = summarize_firmware_batch(
        Some(batch),
        None,
        "",
        "RMS switch mTLS-disable batch failed",
    );
    let job_id = job_id.filter(|job_id| !job_id.trim().is_empty());

    if !success {
        // A failed batch can still have accepted work. Its parent job covers only
        // accepted children, so completion cannot prove every requested switch was
        // reset. Retain the ID for operator reconciliation without letting
        // certificate installation proceed.
        let error = error.unwrap_or_else(|| "RMS switch mTLS-disable batch failed".to_owned());

        return Err(ComponentManagerError::OperationOutcomeUnknown(
            match job_id {
                Some(job_id) => format!("{error}; RMS job ID: {job_id}"),
                None => error,
            },
        ));
    }

    job_id.ok_or_else(|| {
        ComponentManagerError::OperationOutcomeUnknown(format!(
            "RMS switch mTLS-disable submission returned no job ID (status {status}); the operation outcome is unknown"
        ))
    })
}

/// Summarizes parent and child job observations for one password rotation.
///
/// Child failures are preferred because they describe the individual switch,
/// while an absent job remains an observation rather than proof of no mutation.
fn summarize_password_rotation_jobs(
    job_id: &str,
    jobs: &[rms::JobStatus],
) -> SwitchPasswordRotationState {
    let related_jobs: Vec<&rms::JobStatus> = jobs
        .iter()
        .filter(|job| job.job_id == job_id || job.parent_job_id.as_deref() == Some(job_id))
        .collect();

    if related_jobs.is_empty() {
        return SwitchPasswordRotationState::NotFound;
    }

    // A child carries the device-specific failure. Prefer it over the parent,
    // whose error may only summarize the batch.
    if let Some(failed) = related_jobs.iter().find(|job| {
        job.parent_job_id.as_deref() == Some(job_id)
            && matches!(
                map_rms_password_rotation_state(job),
                SwitchPasswordRotationState::Failed
            )
    }) {
        return map_rms_password_rotation_state(failed);
    }

    if let Some(failed) = related_jobs.iter().find(|job| {
        job.job_id == job_id
            && matches!(
                map_rms_password_rotation_state(job),
                SwitchPasswordRotationState::Failed
            )
    }) {
        return map_rms_password_rotation_state(failed);
    }

    let states: Vec<SwitchPasswordRotationState> = related_jobs
        .iter()
        .map(|job| map_rms_password_rotation_state(job))
        .collect();

    if states
        .iter()
        .all(|state| *state == SwitchPasswordRotationState::Completed)
    {
        SwitchPasswordRotationState::Completed
    } else if states.contains(&SwitchPasswordRotationState::Pending) {
        SwitchPasswordRotationState::Pending
    } else {
        SwitchPasswordRotationState::Unknown
    }
}

/// Reads and classifies the latest password-rotation job observation.
async fn rms_get_switch_password_rotation_job_status(
    instrumentation: &carbide_instrument::Instrumentation,
    client: &dyn RmsApi,
    job_id: &str,
) -> Result<SwitchPasswordRotationState, ComponentManagerError> {
    if job_id.is_empty() {
        return Err(ComponentManagerError::InvalidArgument(
            "switch password rotation job ID must be non-empty".to_string(),
        ));
    }

    let request = rms::GetJobStatusRequest {
        job_id: job_id.to_string(),
        include_child_job_states: true,
    };

    match red::instrumented(
        instrumentation,
        "rms",
        "get_job_status",
        client.get_job_status(request),
    )
    .await
    {
        Ok(response) => Ok(summarize_password_rotation_jobs(
            job_id,
            &response.job_states,
        )),
        Err(RackManagerError::ApiInvocationError(status))
            if status.code() == tonic::Code::NotFound =>
        {
            Ok(SwitchPasswordRotationState::NotFound)
        }
        Err(RackManagerError::ApiInvocationError(status))
            if status.code() == tonic::Code::InvalidArgument =>
        {
            Err(ComponentManagerError::InvalidArgument(
                "RMS rejected the switch password-rotation job status request".to_string(),
            ))
        }
        Err(RackManagerError::ApiInvocationError(status))
            if status.code() == tonic::Code::Unimplemented =>
        {
            Err(ComponentManagerError::Unsupported(
                "RMS does not support switch password-rotation job status".to_string(),
            ))
        }
        Err(RackManagerError::ApiInvocationError(status))
            if matches!(
                status.code(),
                tonic::Code::Unavailable
                    | tonic::Code::DeadlineExceeded
                    | tonic::Code::Cancelled
                    | tonic::Code::ResourceExhausted
            ) =>
        {
            Err(ComponentManagerError::Unavailable(
                "RMS switch password-rotation job status is temporarily unavailable".to_string(),
            ))
        }
        Err(RackManagerError::TlsError(_)) => Err(ComponentManagerError::Unavailable(
            "RMS switch password-rotation job status is temporarily unavailable".to_string(),
        )),
        Err(_) => Err(ComponentManagerError::Internal(
            "RMS switch password-rotation job status could not be read".to_string(),
        )),
    }
}

/// RMS may add certificate job states before Carbide knows about them. Count
/// each fallback, but keep it metric-only because polling can see the same
/// state indefinitely while waiting for RMS to move on.
#[derive(Event)]
#[event(
    event_name = "rms_switch_certificate_job_state_unrecognized",
    metric_name = "carbide_rms_switch_certificate_unrecognized_job_states_total",
    component = "component-manager",
    log = off,
    metric = counter,
    describe = "Number of unrecognized RMS switch certificate job states."
)]
struct RmsSwitchCertificateJobStateUnrecognized;

fn map_rms_configure_switch_certificate_job_state(
    state: &str,
) -> Option<ConfigureSwitchCertificateState> {
    match state.to_ascii_lowercase().as_str() {
        "queued" | "pending" => Some(ConfigureSwitchCertificateState::Started),
        "running" | "in_progress" | "active" => Some(ConfigureSwitchCertificateState::InProgress),
        "completed" | "success" | "done" => Some(ConfigureSwitchCertificateState::Completed),
        "failed" | "error" => Some(ConfigureSwitchCertificateState::Failed),
        _ => None,
    }
}

async fn rms_configure_switch_certificate(
    instrumentation: &carbide_instrument::Instrumentation,
    client: &dyn RmsApi,
    nodes: Vec<rms::NodeInfo>,
    node_id: Option<&str>,
    domain_name: Option<&str>,
    services: Option<&[i32]>,
) -> Result<String, ComponentManagerError> {
    // RMS has no Hello probe for a telemetry-only certificate binding.
    let test_hello = !matches!(
        services,
        Some([service]) if *service == rms::SwitchService::ScaleUpFabricTelemetry as i32
    );

    let request = rms::ConfigureSwitchCertificateRequest {
        nodes: Some(rms::NodeSet { nodes }),
        services: services.map(<[i32]>::to_vec).unwrap_or_default(),
        test_hello,
        domain: domain_name.map(str::to_owned),
    };

    let response = red::instrumented(
        instrumentation,
        "rms",
        "configure_switch_certificate",
        client.configure_switch_certificate(request),
    )
    .await
    .map_err(|e| {
        ComponentManagerError::OperationOutcomeUnknown(format!(
            "failed to start RMS switch certificate configuration: {e}"
        ))
    })?;

    let node_job_id = node_id.and_then(|node_id| {
        response
            .jobs
            .iter()
            .find(|job| job.node_id == node_id && !job.job_id.is_empty())
            .map(|job| job.job_id.clone())
    });

    let batch = response.response.ok_or_else(|| {
        let mut message = "RMS switch certificate submission returned no batch result".to_string();
        for (index, job) in response
            .jobs
            .iter()
            .filter(|job| !job.job_id.trim().is_empty())
            .enumerate()
        {
            message.push_str(if index == 0 {
                "; returned node jobs: "
            } else {
                ", "
            });
            write!(message, "node {}: job {}", job.node_id, job.job_id)
                .expect("writing to a String cannot fail");
        }
        ComponentManagerError::OperationOutcomeUnknown(message)
    })?;
    let job_id = node_job_id
        .or_else(|| (!batch.job_id.trim().is_empty()).then_some(batch.job_id))
        .filter(|id| !id.trim().is_empty());
    let mut node_failures: Vec<_> = batch
        .node_results
        .into_iter()
        .filter(|result| result.status != rms::ReturnCode::Success as i32)
        .map(|result| SwitchCertificateNodeFailure {
            job_id: response
                .jobs
                .iter()
                .find(|job| job.node_id == result.node_id && !job.job_id.is_empty())
                .map(|job| job.job_id.clone()),
            node_id: result.node_id,
            error_code: None,
            message: result.error_message,
        })
        .collect();
    node_failures.sort_by(|a, b| {
        (&a.node_id, &a.job_id, a.error_code, &a.message).cmp(&(
            &b.node_id,
            &b.job_id,
            b.error_code,
            &b.message,
        ))
    });
    if batch.status == rms::ReturnCode::Success as i32
        && batch.stats.is_none_or(|stats| stats.failed_nodes == 0)
        && node_failures.is_empty()
    {
        job_id.ok_or_else(|| {
            ComponentManagerError::OperationOutcomeUnknown(
                "RMS switch certificate configuration succeeded but returned no job id".into(),
            )
        })
    } else {
        // The parent may cover accepted children only. Retain its handle for
        // reconciliation without treating partial acceptance as a successful batch.
        Err(ComponentManagerError::SwitchCertificateSubmission {
            summary: batch.message,
            failure: Box::new(SwitchCertificateFailure {
                job_id,
                node_failures,
            }),
        })
    }
}

fn certificate_node_failures(
    job_id: &str,
    jobs: &[rms::JobStatus],
) -> Result<Vec<SwitchCertificateNodeFailure>, ComponentManagerError> {
    let mut pending = vec![job_id];
    let mut visited = HashSet::new();
    let mut failures = Vec::new();
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        let Some(job) = jobs.iter().find(|job| job.job_id == id) else {
            if id == job_id {
                return Err(ComponentManagerError::Unavailable(format!(
                    "RMS certificate job {id} results are not yet available"
                )));
            }
            failures.push(SwitchCertificateNodeFailure {
                node_id: String::new(),
                job_id: Some(id.to_string()),
                error_code: None,
                message: "RMS returned no status for this child job".to_string(),
            });
            continue;
        };
        match rms::JobExecutionState::try_from(job.execution_state) {
            Ok(rms::JobExecutionState::Completed | rms::JobExecutionState::Failed) => {}
            state => {
                let state_name = state.map_or("unknown", |state| state.as_str_name());
                return Err(ComponentManagerError::Unavailable(format!(
                    "RMS certificate job {id} has execution state {state_name} ({}); waiting for a known terminal state",
                    job.execution_state
                )));
            }
        }
        pending.extend(job.child_job_ids.iter().map(String::as_str));
        pending.extend(
            jobs.iter()
                .filter(|child| child.parent_job_id.as_deref() == Some(id))
                .map(|child| child.job_id.as_str()),
        );
        if job.execution_state == rms::JobExecutionState::Failed as i32
            && (job.node_id.as_ref().is_some_and(|id| !id.is_empty())
                || (id != job_id && job.child_job_ids.is_empty()))
        {
            failures.push(SwitchCertificateNodeFailure {
                node_id: job.node_id.clone().unwrap_or_default(),
                job_id: Some(job.job_id.clone()),
                error_code: Some(job.error_code),
                message: job.error_message.clone(),
            });
        }
    }
    failures.sort_by(|a, b| {
        (&a.node_id, &a.job_id, a.error_code, &a.message).cmp(&(
            &b.node_id,
            &b.job_id,
            b.error_code,
            &b.message,
        ))
    });
    Ok(failures)
}

async fn rms_get_configure_switch_certificate_job_status(
    client: &dyn RmsApi,
    job_id: &str,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Result<ConfigureSwitchCertificateJobStatus, ComponentManagerError> {
    let request = rms::GetConfigureSwitchCertificateJobStatusRequest {
        job_id: job_id.to_owned(),
    };

    let response = red::instrumented(
        instrumentation,
        "rms",
        "get_configure_switch_certificate_job_status",
        client.get_configure_switch_certificate_job_status(request),
    )
    .await
    .map_err(|e| {
        ComponentManagerError::Internal(format!(
            "failed to get RMS switch certificate job status: {e}"
        ))
    })?;

    if response.status != rms::ReturnCode::Success as i32 {
        let detail = if response.error_message.is_empty() {
            if response.message.is_empty() {
                "job was not found".to_string()
            } else {
                response.message
            }
        } else {
            response.error_message
        };
        return Err(ComponentManagerError::NotFound(format!(
            "RMS could not report status for switch certificate job {job_id}: {detail}"
        )));
    }

    let state =
        map_rms_configure_switch_certificate_job_state(&response.state).unwrap_or_else(|| {
            instrumentation.emit(RmsSwitchCertificateJobStateUnrecognized);
            ConfigureSwitchCertificateState::InProgress
        });
    let (error, failure) = if state == ConfigureSwitchCertificateState::Failed {
        let jobs = red::instrumented(
            instrumentation,
            "rms",
            "get_job_status",
            client.get_job_status(rms::GetJobStatusRequest {
                job_id: job_id.to_string(),
                include_child_job_states: true,
            }),
        )
        .await
        .map_err(|error| {
            ComponentManagerError::Unavailable(format!(
                "failed to read RMS certificate node failures; retrying observation: {error}"
            ))
        })?;
        let node_failures = certificate_node_failures(job_id, &jobs.job_states)?;
        let error = (!response.error_message.is_empty())
            .then_some(response.error_message)
            .or_else(|| (!response.message.is_empty()).then_some(response.message));
        (
            error,
            Some(SwitchCertificateFailure {
                job_id: Some(job_id.to_string()),
                node_failures,
            }),
        )
    } else {
        (None, None)
    };

    Ok(ConfigureSwitchCertificateJobStatus {
        state,
        error,
        failure,
    })
}

impl RmsBackend {
    /// Resolve RMS identities for pre-ingestion (row-less) compute trays from
    /// the expected inventory, keyed by BMC MAC.
    ///
    /// Only rack-scale trays (those whose expected record declares a rack_id)
    /// resolve; the BMC MAC is used as the RMS node id because no machine id
    /// exists yet.
    async fn resolve_pre_ingestion_compute_identities(
        db: impl DbReader<'_>,
        bmc_macs: &[MacAddress],
    ) -> Result<HashMap<MacAddress, ComputeTrayRmsIdentity>, ComponentManagerError> {
        if bmc_macs.is_empty() {
            return Ok(HashMap::new());
        }

        let rows = db::expected_machine::find_rms_identities_by_bmc_macs(db, bmc_macs)
            .await
            .map_err(|e| {
                ComponentManagerError::Internal(format!(
                    "failed to resolve pre-ingestion compute tray RMS identities: {e}"
                ))
            })?;

        Ok(rows
            .into_iter()
            .map(|row| (row.bmc_mac_address, row.into()))
            .collect())
    }

    /// Apply a firmware object to one compute node and record the resulting job.
    ///
    /// Shared by the ingested and pre-ingestion paths of `update_firmware`. The
    /// resulting backend job id is persisted to
    /// `direct_dispatch_rms_jobs` under the BMC MAC and
    /// `RmsJobKind::FirmwareObject`, so status queries survive a nico-api
    /// restart whether or not the tray has a `machines` row yet.
    async fn apply_compute_firmware_object(
        &self,
        ep: &ComputeTrayEndpoint,
        identity: &ComputeTrayRmsIdentity,
        target_version: &str,
        options: &FirmwareUpdateOptions,
        component_filters: &[String],
    ) -> ComputeTrayResult {
        let resolved = match self.resolve_compute_node(identity) {
            Ok(resolved) => resolved,
            Err(error) => {
                return ComputeTrayResult {
                    bmc_ip: ep.bmc_ip,
                    bmc_mac: ep.bmc_mac,
                    success: false,
                    error: Some(error),
                    backend_job_id: None,
                };
            }
        };

        let device = build_compute_tray_node_info(ep, &resolved, identity.bmc_mac);

        let request = match apply_firmware_object_request(
            device,
            &resolved,
            target_version,
            options,
            component_filters,
        ) {
            Ok(request) => request,
            Err(e) => {
                return ComputeTrayResult {
                    bmc_ip: ep.bmc_ip,
                    bmc_mac: ep.bmc_mac,
                    success: false,
                    error: Some(e.to_string()),
                    backend_job_id: None,
                };
            }
        };

        match red::instrumented(
            &self.instrumentation,
            "rms",
            "apply_firmware_object",
            self.client.apply_firmware_object(request),
        )
        .await
        {
            Ok(response) => {
                let (success, error, job_id) =
                    summarize_firmware_object_apply_response(response, &resolved.identity.node_id);

                if success {
                    if let Some(ref job_id) = job_id {
                        // Track both in memory and in the DB keyed by BMC MAC so
                        // status queries survive a nico-api restart, for both
                        // ingested and pre-ingestion trays.
                        self.firmware_jobs.lock().unwrap().insert(
                            ep.bmc_mac,
                            vec![RmsTrackedFirmwareJob::FirmwareObject(job_id.clone())],
                        );
                        if let Err(e) = db::direct_dispatch_rms_job::save(
                            &self.db,
                            ep.bmc_mac,
                            RmsJobKind::FirmwareObject,
                            job_id,
                        )
                        .await
                        {
                            tracing::warn!(
                                node_id = %identity.identity.node_id,
                                bmc_ip_address = %ep.bmc_ip,
                                bmc_mac_address = %ep.bmc_mac,
                                job_id = %job_id,
                                error = %e,
                                "failed to persist backend firmware job ID to database"
                            );
                        }
                    } else {
                        self.firmware_jobs.lock().unwrap().remove(&ep.bmc_mac);
                    }
                } else {
                    self.firmware_jobs.lock().unwrap().remove(&ep.bmc_mac);
                }

                ComputeTrayResult {
                    bmc_ip: ep.bmc_ip,
                    bmc_mac: ep.bmc_mac,
                    success,
                    error,
                    backend_job_id: job_id,
                }
            }
            Err(e) => {
                tracing::warn!(
                    bmc_ip_address = %ep.bmc_ip,
                    error = %e,
                    "RMS firmware update failed for compute tray"
                );
                ComputeTrayResult {
                    bmc_ip: ep.bmc_ip,
                    bmc_mac: ep.bmc_mac,
                    success: false,
                    error: Some(e.to_string()),
                    backend_job_id: None,
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl ComputeTrayManager for RmsBackend {
    async fn reset_bmc(
        &self,
        endpoints: &[BmcEndpoint],
    ) -> Result<Vec<BmcOperationResult>, ComponentManagerError> {
        self.core_component_manager
            .as_ref()
            .ok_or_else(|| {
                ComponentManagerError::Unsupported(
                    "BMC reset requires the Core Redfish manager".into(),
                )
            })?
            .reset_bmc(endpoints)
            .await
    }

    fn firmware_inventory_source(&self) -> Option<FirmwareInventorySource> {
        Some(FirmwareInventorySource::Rms)
    }

    async fn get_firmware_inventory(
        &self,
        endpoints: &[ComputeTrayEndpoint],
    ) -> Result<Vec<ComponentFirmwareInventoryResult>, ComponentManagerError> {
        self.read_compute_firmware(endpoints).await
    }

    fn power_state_source(&self) -> Option<crate::component_common::PowerStateSource> {
        Some(crate::component_common::PowerStateSource::Rms)
    }

    fn name(&self) -> &str {
        "rms"
    }

    fn firmware_job_source(&self) -> Option<FirmwareJobSource> {
        Some(FirmwareJobSource::Rms)
    }

    #[instrument(skip(self, macs), fields(backend = "rms"))]
    async fn get_firmware_jobs(
        &self,
        macs: &[MacAddress],
    ) -> Result<Vec<ComponentFirmwareJobsResult>, ComponentManagerError> {
        let deadline = Instant::now() + firmware_jobs::READ_TIMEOUT;
        self.observe_firmware_jobs(macs, false, deadline).await
    }

    fn backend(&self) -> ComputeTrayBackend {
        ComputeTrayBackend::Rms
    }

    #[instrument(skip(self, endpoints), fields(backend = "rms"))]
    async fn get_power_state(
        &self,
        endpoints: &[ComputeTrayEndpoint],
    ) -> Result<Vec<ComponentPowerStateResult>, ComponentManagerError> {
        let deadline = Instant::now() + RMS_POWER_READ_TIMEOUT;
        let macs: Vec<_> = endpoints.iter().map(|ep| ep.bmc_mac).collect();
        let prepare_nodes = async {
            let bmc_ips: Vec<_> = endpoints.iter().map(|ep| ep.bmc_ip).collect();
            let ingested = resolve_compute_tray_identities(&self.db, &bmc_ips).await?;
            let pre_ingestion_macs: Vec<_> = endpoints
                .iter()
                .filter(|ep| !ingested.rms_identities.contains_key(&ep.bmc_ip))
                .map(|ep| ep.bmc_mac)
                .collect();
            let pre_ingestion =
                Self::resolve_pre_ingestion_compute_identities(&self.db, &pre_ingestion_macs)
                    .await?;
            Ok(endpoints
                .iter()
                .map(|ep| {
                    ingested.check_owner(ep)?;

                    let identity = ingested
                        .rms_identities
                        .get(&ep.bmc_ip)
                        .or_else(|| pre_ingestion.get(&ep.bmc_mac))
                        .ok_or_else(|| RMS_IDENTITY_LOOKUP_ERROR.to_owned())?;
                    self.resolve_compute_node(identity).map(|resolved| {
                        build_compute_tray_node_info(ep, &resolved, identity.bmc_mac)
                    })
                })
                .collect())
        };
        Ok(query_rms_power_states(
            &self.instrumentation,
            self.client.as_ref(),
            &macs,
            prepare_nodes,
            deadline,
        )
        .await)
    }

    #[instrument(skip(self), fields(backend = "rms"))]
    async fn power_control(
        &self,
        endpoints: &[ComputeTrayEndpoint],
        action: PowerAction,
    ) -> Result<Vec<ComputeTrayResult>, ComponentManagerError> {
        if action == PowerAction::AcPowercycle {
            let core = self.core_component_manager.as_ref().ok_or_else(|| {
                ComponentManagerError::Unsupported(
                    "compute AC power cycle requires the Core Redfish manager".into(),
                )
            })?;
            return core.power_control(endpoints, action).await;
        }
        let operation = to_rms_power_operation(action)?;
        // Ingested trays resolve their RMS identity from the machine row by BMC
        // IP.
        let bmc_ips: Vec<IpAddr> = endpoints.iter().map(|ep| ep.bmc_ip).collect();
        let ingested = resolve_compute_tray_identities(&self.db, &bmc_ips).await?;

        // Trays without a managed rack identity fall back to expected inventory
        // keyed by BMC MAC, including matching owners without a rack. Expected
        // inventory must declare a rack; its BMC MAC becomes the RMS node ID.
        let pre_ingestion_macs: Vec<MacAddress> = endpoints
            .iter()
            .filter(|ep| !ingested.rms_identities.contains_key(&ep.bmc_ip))
            .map(|ep| ep.bmc_mac)
            .collect();
        let pre_ingestion =
            Self::resolve_pre_ingestion_compute_identities(&self.db, &pre_ingestion_macs).await?;

        let mut results = Vec::with_capacity(endpoints.len());

        for ep in endpoints {
            if let Err(error) = ingested.check_owner(ep) {
                results.push(ComputeTrayResult {
                    bmc_ip: ep.bmc_ip,
                    bmc_mac: ep.bmc_mac,
                    success: false,
                    error: Some(error),
                    backend_job_id: None,
                });
                continue;
            }

            let identity = match ingested
                .rms_identities
                .get(&ep.bmc_ip)
                .or_else(|| pre_ingestion.get(&ep.bmc_mac))
            {
                Some(identity) => identity,
                None => {
                    results.push(ComputeTrayResult {
                        bmc_ip: ep.bmc_ip,
                        bmc_mac: ep.bmc_mac,
                        success: false,
                        error: Some(
                            "could not resolve RMS identity from database or expected inventory"
                                .into(),
                        ),
                        backend_job_id: None,
                    });
                    continue;
                }
            };

            let resolved = match self.resolve_compute_node(identity) {
                Ok(resolved) => resolved,
                Err(error) => {
                    results.push(ComputeTrayResult {
                        bmc_ip: ep.bmc_ip,
                        bmc_mac: ep.bmc_mac,
                        success: false,
                        error: Some(error),
                        backend_job_id: None,
                    });
                    continue;
                }
            };

            let device = build_compute_tray_node_info(ep, &resolved, identity.bmc_mac);

            let request = rms::BatchSetPowerStateRequest {
                nodes: Some(rms::NodeSet {
                    nodes: vec![device],
                }),
                operation,
            };

            match red::instrumented(
                &self.instrumentation,
                "rms",
                "batch_set_power_state",
                self.power_client.batch_set_power_state(request),
            )
            .await
            {
                Ok(response) => {
                    let (success, error) =
                        summarize_power_batch(response.response.unwrap_or_default());
                    results.push(ComputeTrayResult {
                        bmc_ip: ep.bmc_ip,
                        bmc_mac: ep.bmc_mac,
                        success,
                        error,
                        backend_job_id: None,
                    });
                }
                Err(e) => {
                    tracing::warn!(
                        bmc_ip_address = %ep.bmc_ip,
                        error = %e,
                        "RMS power control failed for compute tray"
                    );
                    results.push(ComputeTrayResult {
                        bmc_ip: ep.bmc_ip,
                        bmc_mac: ep.bmc_mac,
                        success: false,
                        error: Some(e.to_string()),
                        backend_job_id: None,
                    });
                }
            }
        }

        Ok(results)
    }

    #[instrument(skip(self, target_version, options), fields(backend = "rms", force_update = options.force_update))]
    async fn update_firmware(
        &self,
        endpoints: &[ComputeTrayEndpoint],
        target_version: &str,
        components: &[ComputeTrayComponent],
        options: &FirmwareUpdateOptions,
    ) -> Result<Vec<ComputeTrayResult>, ComponentManagerError> {
        // Ingested trays resolve their RMS identity from the machine row by BMC
        // IP.
        let bmc_ips: Vec<IpAddr> = endpoints.iter().map(|ep| ep.bmc_ip).collect();
        let ingested = resolve_compute_tray_identities(&self.db, &bmc_ips).await?;

        // Trays without a managed rack identity fall back to expected inventory
        // keyed by BMC MAC, including matching owners without a rack. Expected
        // inventory must declare a rack; its BMC MAC becomes the RMS node ID.
        let pre_ingestion_macs: Vec<MacAddress> = endpoints
            .iter()
            .filter(|ep| !ingested.rms_identities.contains_key(&ep.bmc_ip))
            .map(|ep| ep.bmc_mac)
            .collect();
        let pre_ingestion =
            Self::resolve_pre_ingestion_compute_identities(&self.db, &pre_ingestion_macs).await?;

        let component_filters = compute_tray_firmware_object_component_filters(components);
        let mut results = Vec::with_capacity(endpoints.len());

        for ep in endpoints {
            // Reject a stale endpoint before dispatch can replace the job
            // tracked under its requested MAC.
            if let Err(error) = ingested.check_owner(ep) {
                results.push(ComputeTrayResult {
                    bmc_ip: ep.bmc_ip,
                    bmc_mac: ep.bmc_mac,
                    success: false,
                    error: Some(error),
                    backend_job_id: None,
                });
                continue;
            }

            // Either identity source persists the resulting job ID to
            // `direct_dispatch_rms_jobs`, keyed by BMC MAC and
            // `RmsJobKind::FirmwareObject`.
            let identity = match ingested
                .rms_identities
                .get(&ep.bmc_ip)
                .or_else(|| pre_ingestion.get(&ep.bmc_mac))
            {
                Some(identity) => identity,
                None => {
                    results.push(ComputeTrayResult {
                        bmc_ip: ep.bmc_ip,
                        bmc_mac: ep.bmc_mac,
                        success: false,
                        error: Some(
                            "could not resolve RMS identity from database or expected inventory"
                                .into(),
                        ),
                        backend_job_id: None,
                    });
                    continue;
                }
            };

            results.push(
                self.apply_compute_firmware_object(
                    ep,
                    identity,
                    target_version,
                    options,
                    &component_filters,
                )
                .await,
            );
        }

        Ok(results)
    }

    #[instrument(skip(self), fields(backend = "rms"))]
    async fn get_firmware_status(
        &self,
        endpoints: &[ComputeTrayEndpoint],
    ) -> Result<Vec<ComputeTrayFirmwareUpdateStatus>, ComponentManagerError> {
        // Snapshot the in-memory job id per endpoint (keyed by BMC MAC) before
        // any awaits, so the lock is not held across the RMS calls below.
        let in_memory_jobs: Vec<Option<String>> = {
            let jobs = self.firmware_jobs.lock().unwrap();
            endpoints
                .iter()
                .map(|ep| {
                    jobs.get(&ep.bmc_mac).and_then(|jobs| {
                        jobs.iter().find_map(|job| match job {
                            RmsTrackedFirmwareJob::FirmwareObject(job_id) => Some(job_id.clone()),
                            RmsTrackedFirmwareJob::SwitchSystemImage(_) => None,
                        })
                    })
                })
                .collect()
        };

        let mut statuses = Vec::with_capacity(endpoints.len());

        for (ep, in_memory_job) in endpoints.iter().zip(in_memory_jobs) {
            // When the in-memory map has no job (e.g. after a pod restart), fall
            // back to the DB-persisted job id written by update_firmware, keyed
            // by BMC MAC for both ingested and pre-ingestion trays.
            let resolved_job_id: Option<String> = if in_memory_job.is_some() {
                in_memory_job
            } else {
                match db::direct_dispatch_rms_job::get(
                    &self.db,
                    ep.bmc_mac,
                    RmsJobKind::FirmwareObject,
                )
                .await
                {
                    Ok(db_job_id) => db_job_id,
                    Err(e) => {
                        tracing::warn!(
                            bmc_ip_address = %ep.bmc_ip,
                            bmc_mac_address = %ep.bmc_mac,
                            error = %e,
                            "failed to fetch persisted backend firmware job ID from database"
                        );
                        None
                    }
                }
            };
            let Some(job_id) = resolved_job_id else {
                statuses.push(ComputeTrayFirmwareUpdateStatus {
                    bmc_ip: ep.bmc_ip,
                    bmc_mac: ep.bmc_mac,
                    state: FirmwareState::Unknown,
                    target_version: String::new(),
                    error: Some("no firmware job tracked for this compute tray".into()),
                });

                continue;
            };

            let job = RmsTrackedFirmwareJob::FirmwareObject(job_id);

            let (state, error) = self.poll_firmware_job(ep.bmc_mac, &job).await;

            statuses.push(ComputeTrayFirmwareUpdateStatus {
                bmc_ip: ep.bmc_ip,
                bmc_mac: ep.bmc_mac,
                state,
                target_version: String::new(),
                error,
            });
        }

        Ok(statuses)
    }

    #[instrument(skip(self), fields(backend = "rms", %job_id))]
    async fn get_firmware_job_status(
        &self,
        bmc_ip: IpAddr,
        bmc_mac: MacAddress,
        job_id: &str,
    ) -> Result<ComputeTrayFirmwareUpdateStatus, ComponentManagerError> {
        let job = RmsTrackedFirmwareJob::FirmwareObject(job_id.to_string());

        let (state, error) = self.poll_firmware_job(bmc_mac, &job).await;

        Ok(ComputeTrayFirmwareUpdateStatus {
            bmc_ip,
            bmc_mac,
            state,
            target_version: String::new(),
            error,
        })
    }

    #[instrument(skip(self), fields(backend = "rms"))]
    async fn list_firmware_bundles(&self) -> Result<Vec<String>, ComponentManagerError> {
        list_firmware_object_ids(&self.instrumentation, self.client.as_ref()).await
    }
}

#[cfg(test)]
mod tests {
    use api_test_helper::mock_rms::MockRmsApi;
    use carbide_instrument::testing::{MetricsCapture, capture_logs_async};
    use carbide_test_support::Outcome::{FailsWith, Yields};
    use carbide_test_support::{Case, Check, check_cases, check_values, value_scenarios};
    use carbide_uuid::machine::MachineId;
    use carbide_uuid::power_shelf::PowerShelfId;
    use carbide_uuid::rack::RackId;
    use carbide_uuid::switch::SwitchId;
    use db::TransactionVending as _;
    use db::db_read::PgPoolReader;
    use model::rack::FirmwareUpgradeDeviceInfo;
    use model::rack_type::{
        RackCapabilitiesSet, RackCapabilityCompute, RackCapabilityPowerShelf, RackCapabilitySwitch,
        RackHardwareTopology, RackProductFamily, RackProfile, RackProfileConfig,
    };

    use super::*;
    use crate::compute_tray_manager::{ComputeTrayManager, ComputeTrayVendor};
    use crate::config::SwitchMtlsService;
    use crate::power_shelf_manager::PowerShelfVendor;

    const KEY_ROLE: &str = "role";
    const ROLE_COMPUTE: &str = "compute";
    const ROLE_POWER_SHELF: &str = "power_shelf";
    const ROLE_SWITCH: &str = "switch";

    #[async_trait::async_trait]
    impl RmsSwitchSystemImageStatusApi for MockRmsApi {
        async fn get_switch_system_image_job_status(
            &self,
            cmd: rms::GetSwitchSystemImageJobStatusRequest,
        ) -> Result<rms::GetSwitchSystemImageJobStatusResponse, RackManagerError> {
            self.get_switch_system_image_job_status_for_test(cmd).await
        }
    }
    use crate::test_support::{
        CT_IP_1, CT_IP_2, CT_MAC_1, CT_MAC_2, PS_MAC_1, PS_MAC_2, SW_MAC_1, SW_MAC_2,
        TEST_RACK_PROFILE_ID, UNKNOWN_MAC, seed_machine, seed_test_data,
    };

    // ---- Mapping unit tests ----

    #[tokio::test]
    async fn firmware_polling_preserves_consumer_failure_policies() {
        use FirmwareState::{Completed, Failed, Unknown};
        use rms::JobExecutionState as Execution;

        let cases = [
            (
                "completed",
                Ok(MockRmsApi::job_status_ok("tracked", Execution::Completed)),
                Completed,
                Completed,
            ),
            (
                "failed execution",
                Ok(MockRmsApi::job_status_ok("tracked", Execution::Failed)),
                Failed,
                Failed,
            ),
            (
                "invalid evidence",
                Ok(rms::GetJobStatusResponse::default()),
                Unknown,
                Unknown,
            ),
            (
                "absent",
                Err(tonic::Status::not_found("absent")),
                Unknown,
                Failed,
            ),
            (
                "transport",
                Err(tonic::Status::unavailable("unavailable")),
                Unknown,
                Unknown,
            ),
            (
                "invalid ID",
                Err(tonic::Status::invalid_argument("job ID is required")),
                Unknown,
                Unknown,
            ),
        ];

        for (label, response, shelf_state, tracked_state) in cases {
            let mock = Arc::new(MockRmsApi::new());

            let pool = sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgresql://localhost/unused")
                .unwrap();

            let backend = RmsBackend::new(
                mock.clone(),
                Some(mock.clone()),
                pool,
                Arc::default(),
                true,
                carbide_instrument::Instrumentation::noop(),
            );

            for mac in [PS_MAC_1, SW_MAC_1, CT_MAC_1] {
                backend.firmware_jobs.lock().unwrap().insert(
                    mac.parse().unwrap(),
                    vec![RmsTrackedFirmwareJob::FirmwareObject("tracked".into())],
                );
            }

            for _ in 0..4 {
                mock.enqueue_get_job_status(response.clone().map_err(Into::into))
                    .await;
            }

            let shelf =
                PowerShelfManager::get_firmware_status(&backend, &[make_ps_endpoint(PS_MAC_1)])
                    .await
                    .unwrap();

            let switch =
                NvSwitchManager::get_firmware_status(&backend, &[make_sw_endpoint(SW_MAC_1)])
                    .await
                    .unwrap();

            let tray = ComputeTrayManager::get_firmware_status(
                &backend,
                &[make_ct_endpoint(CT_IP_1, CT_MAC_1)],
            )
            .await
            .unwrap();

            let explicit = ComputeTrayManager::get_firmware_job_status(
                &backend,
                CT_IP_1.parse().unwrap(),
                CT_MAC_1.parse().unwrap(),
                "tracked",
            )
            .await
            .unwrap();

            for (state, error, expected) in [
                (shelf[0].state, &shelf[0].error, shelf_state),
                (switch[0].state, &switch[0].error, tracked_state),
                (tray[0].state, &tray[0].error, tracked_state),
                (explicit.state, &explicit.error, tracked_state),
            ] {
                assert_eq!(state, expected, "{label}");

                assert_eq!(
                    error.is_some(),
                    expected == Unknown || label == "absent",
                    "{label}"
                );
            }

            let calls = mock.get_job_status_calls().await;

            assert_eq!(calls.len(), 4, "{label}");

            assert!(
                calls
                    .iter()
                    .all(|call| call.job_id == "tracked" && !call.include_child_job_states),
                "{label}"
            );
        }
    }

    #[test]
    fn firmware_status_rejects_invalid_evidence() {
        let completed = MockRmsApi::job_status_ok("tracked", rms::JobExecutionState::Completed);

        let cases = [
            ("empty", rms::GetJobStatusResponse::default()),
            (
                "mismatched",
                MockRmsApi::job_status_ok("other", rms::JobExecutionState::Completed),
            ),
            (
                "duplicate",
                rms::GetJobStatusResponse {
                    job_states: completed.job_states.into_iter().cycle().take(2).collect(),
                },
            ),
            (
                "unspecified",
                MockRmsApi::job_status_ok("tracked", rms::JobExecutionState::Unspecified),
            ),
            (
                "unknown",
                rms::GetJobStatusResponse {
                    job_states: vec![rms::JobStatus {
                        job_id: "tracked".into(),
                        execution_state: i32::MAX,
                        ..Default::default()
                    }],
                },
            ),
        ];

        for (label, response) in cases {
            let (state, error) = firmware_job_status_result(response, "tracked");

            assert_eq!(state, FirmwareState::Unknown, "{label}");
            assert!(error.is_some(), "{label}");
        }
    }

    #[test]
    fn firmware_status_selects_exact_record_and_preserves_diagnostics() {
        let response = rms::GetJobStatusResponse {
            job_states: vec![
                rms::JobStatus {
                    job_id: "unrelated".into(),
                    execution_state: rms::JobExecutionState::Completed as i32,
                    ..Default::default()
                },
                rms::JobStatus {
                    job_id: "tracked".into(),
                    execution_state: rms::JobExecutionState::Failed as i32,
                    error_message: "checksum mismatch".into(),
                    ..Default::default()
                },
            ],
        };

        let (state, error) = firmware_job_status_result(response, "tracked");

        assert_eq!(state, FirmwareState::Failed);
        assert_eq!(error.as_deref(), Some("checksum mismatch"));
    }

    #[tokio::test]
    async fn rack_firmware_polling_retains_progress_and_recovers() {
        let mock = Arc::new(MockRmsApi::new());

        let manager = RmsRackFirmwareUpdateManager {
            instrumentation: carbide_instrument::Instrumentation::noop(),
            client: mock.clone(),
        };

        let mut job = FirmwareUpgradeJob {
            machines: ["child", "parent"]
                .into_iter()
                .map(|id| FirmwareUpgradeDeviceStatus {
                    node_id: "original-node".into(),
                    mac: "00:11:22:33:44:55".into(),
                    bmc_ip: "192.0.2.1".into(),
                    status: FirmwareProgressState::InProgress,
                    job_id: Some(id.into()),
                    parent_job_id: Some("parent".into()),
                    error_message: None,
                })
                .collect(),
            ..Default::default()
        };

        let duplicate = rms::GetJobStatusResponse {
            job_states: MockRmsApi::job_status_ok("child", rms::JobExecutionState::Completed)
                .job_states
                .into_iter()
                .cycle()
                .take(2)
                .collect(),
        };

        let cases = [
            ("absent", Err(tonic::Status::not_found("absent"))),
            (
                "absent without a message",
                Err(tonic::Status::not_found("")),
            ),
            ("transport", Err(tonic::Status::unavailable("unavailable"))),
            ("empty", Ok(rms::GetJobStatusResponse::default())),
            (
                "mismatched",
                Ok(MockRmsApi::job_status_ok(
                    "other",
                    rms::JobExecutionState::Completed,
                )),
            ),
            ("duplicate", Ok(duplicate)),
            (
                "unspecified",
                Ok(MockRmsApi::job_status_ok(
                    "child",
                    rms::JobExecutionState::Unspecified,
                )),
            ),
            (
                "unknown",
                Ok(rms::GetJobStatusResponse {
                    job_states: vec![rms::JobStatus {
                        job_id: "child".into(),
                        execution_state: i32::MAX,
                        ..Default::default()
                    }],
                }),
            ),
        ];

        for (label, response) in cases {
            for _ in 0..2 {
                mock.enqueue_get_job_status(response.clone().map_err(Into::into))
                    .await;
            }

            job = manager.get_firmware_update_status(&job).await.unwrap();

            assert_eq!(
                job.status,
                Some(FirmwareProgressState::InProgress),
                "{label}"
            );

            assert!(job.completed_at.is_none(), "{label}");

            assert!(
                job.machines.iter().all(|device| device.status
                    == FirmwareProgressState::InProgress
                    && device
                        .error_message
                        .as_ref()
                        .is_some_and(|message| !message.is_empty())),
                "{label}"
            );
        }

        for id in ["child", "parent"] {
            mock.enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
                id,
                rms::JobExecutionState::Completed,
            )))
            .await;
        }

        let completed = manager.get_firmware_update_status(&job).await.unwrap();
        let calls = mock.get_job_status_calls().await;

        assert_eq!(completed.status, Some(FirmwareProgressState::Completed));
        assert!(completed.completed_at.is_some());

        assert!(
            completed
                .machines
                .iter()
                .all(|device| device.error_message.is_none())
        );

        assert!(
            calls
                .as_chunks::<2>()
                .0
                .iter()
                .all(|pair| pair[0].job_id == "child" && pair[1].job_id == "parent")
        );

        assert!(calls.iter().all(|call| !call.include_child_job_states));
    }

    #[test]
    fn rack_firmware_status_preserves_identity_and_failed_job_diagnostics() {
        use rms::JobExecutionState::{Completed, Failed, Queued, Running};

        let cases = [
            (
                Queued,
                None,
                "",
                FirmwareProgressState::Pending,
                "original",
                None,
            ),
            (
                Running,
                Some(""),
                "",
                FirmwareProgressState::InProgress,
                "original",
                None,
            ),
            (
                Completed,
                Some("updated"),
                "",
                FirmwareProgressState::Completed,
                "updated",
                None,
            ),
            (
                Failed,
                Some("updated"),
                "failure detail",
                FirmwareProgressState::Failed,
                "updated",
                Some("failure detail"),
            ),
            (
                Failed,
                None,
                "",
                FirmwareProgressState::Failed,
                "original",
                Some("failure description"),
            ),
        ];

        for (state, node_id, error_message, expected, expected_node, expected_error) in cases {
            let mut device = FirmwareUpgradeDeviceStatus {
                node_id: "original".into(),
                mac: "00:11:22:33:44:55".into(),
                bmc_ip: "192.0.2.1".into(),
                status: FirmwareProgressState::InProgress,
                job_id: Some("tracked".into()),
                parent_job_id: None,
                error_message: Some("stale diagnostic".into()),
            };

            let response = rms::GetJobStatusResponse {
                job_states: vec![rms::JobStatus {
                    job_id: "tracked".into(),
                    execution_state: state as i32,
                    node_id: node_id.map(str::to_owned),
                    error_message: error_message.into(),
                    state_description: "failure description".into(),
                    ..Default::default()
                }],
            };

            apply_rack_firmware_job_status_response(&mut device, "tracked", Ok(response));

            assert_eq!(device.status, expected, "{state:?}");
            assert_eq!(device.node_id, expected_node, "{state:?}");
            assert_eq!(device.error_message.as_deref(), expected_error, "{state:?}");
        }
    }

    #[test]
    fn rack_firmware_device_status_uses_batch_error_when_child_job_missing() {
        let status = rack_firmware_device_status(
            FirmwareUpgradeDeviceInfo {
                node_id: "node-1".into(),
                mac: "00:11:22:33:44:55".into(),
                bmc_ip: "192.0.2.10".into(),
                bmc_username: "admin".into(),
                bmc_password: "password".into(),
                os_mac: None,
                os_ip: None,
                os_username: None,
                os_password: None,
                os_hostname: None,
            },
            Some("parent-job".into()),
            &HashMap::new(),
            &HashMap::new(),
            Some("invalid SOT JSON"),
        );

        assert_eq!(status.status, FirmwareProgressState::Failed);
        assert_eq!(status.error_message.as_deref(), Some("invalid SOT JSON"));
    }

    #[tokio::test]
    async fn rack_firmware_submission_classifies_invalid_and_rejected_requests() {
        let mock = Arc::new(MockRmsApi::new());

        let manager = RmsRackFirmwareUpdateManager {
            instrumentation: carbide_instrument::Instrumentation::noop(),
            client: mock.clone(),
        };

        let rack_id = RackId::new("rack-1");
        let profile = test_rms_profile();

        let request = || RackFirmwareUpdateRequest {
            rack_id: &rack_id,
            profile: &profile,
            config_json: r#"{"Id":"fw-default"}"#,
            access_token: Some("token"),
            force_update: false,
            components: &[],
            machines: Vec::new(),
            switches: Vec::new(),
        };

        mock.enqueue_apply_firmware_object(Err(RackManagerError::ApiInvocationError(
            tonic::Status::invalid_argument("unsupported node descriptor"),
        )))
        .await;

        let result = manager.start_firmware_update(request()).await;

        assert!(matches!(
            result,
            Err(ComponentManagerError::InvalidArgument(cause))
                if cause.contains("unsupported node descriptor")
        ));

        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_fail(
            "node-1",
            "unsupported firmware object",
        )))
        .await;

        let result = manager.start_firmware_update(request()).await;

        assert!(matches!(
            result,
            Err(ComponentManagerError::RejectedBeforeDispatch(_))
        ));
    }

    #[tokio::test]
    async fn machine_location_maps_request_and_response() -> Result<(), Box<dyn std::error::Error>>
    {
        let mock = Arc::new(MockRmsApi::new());

        let provider = RmsMachineInfoProvider {
            client: mock.clone(),
        };

        let profile = test_rms_profile();
        let rack_id = RackId::new("rack-1");

        mock.enqueue_batch_get_node_device_info(Ok(rms::BatchGetNodeDeviceInfoResponse {
            status: rms::ReturnCode::Failure as i32,
            message: "ignored top-level status".into(),
            node_device_details: vec![rms::NodeDeviceInfo {
                node_id: "node-1".into(),
                slot_number: Some(u32::MAX),
                tray_index: Some(3),
                ..Default::default()
            }],
            ..Default::default()
        }))
        .await;

        let observations = provider
            .get_machine_locations(vec![MachineLocationTarget {
                node_id: "node-1".into(),
                rack_id: rack_id.clone(),
                profile: &profile,
                bmc_ip: CT_IP_1.parse()?,
                bmc_mac: CT_MAC_1.parse()?,
                credentials: Some(Credentials::new("admin", "password")),
            }])
            .await?;

        assert_eq!(
            observations,
            vec![MachineLocationObservation {
                node_id: "node-1".into(),
                slot_number: Some(u32::MAX),
                tray_index: Some(3),
            }]
        );

        let calls = mock.batch_get_node_device_info_calls().await;

        let [call] = calls.as_slice() else {
            panic!("expected one RMS machine-location request");
        };

        let Some(nodes) = &call.nodes else {
            panic!("expected RMS request nodes");
        };

        let [node] = nodes.nodes.as_slice() else {
            panic!("expected one RMS request node");
        };

        assert_eq!(node.node_id, "node-1");
        assert_eq!(node.rack_id, rack_id.to_string());
        assert_eq!(node.r#type, Some(rms::NodeType::ComputeGb200Nvidia as i32));

        let endpoint = node.bmc_endpoint.as_ref().expect("BMC endpoint");
        let interface = endpoint.interface.as_ref().expect("BMC interface");

        assert_eq!(interface.ip_address, CT_IP_1);
        assert_eq!(interface.mac_address, CT_MAC_1);
        assert_eq!(endpoint.port, 443);
        assert!(endpoint.credentials.is_some());

        Ok(())
    }

    #[tokio::test]
    async fn machine_location_preserves_rms_error() -> Result<(), Box<dyn std::error::Error>> {
        let mock = Arc::new(MockRmsApi::new());

        let provider = RmsMachineInfoProvider {
            client: mock.clone(),
        };

        let profile = test_rms_profile();

        let error =
            RackManagerError::ApiInvocationError(tonic::Status::unavailable("RMS unavailable"));

        let expected = error.to_string();

        mock.enqueue_batch_get_node_device_info(Err(error)).await;

        let result = provider
            .get_machine_locations(vec![MachineLocationTarget {
                node_id: "node-1".into(),
                rack_id: RackId::new("rack-1"),
                profile: &profile,
                bmc_ip: CT_IP_1.parse()?,
                bmc_mac: CT_MAC_1.parse()?,
                credentials: None,
            }])
            .await;

        let Err(error) = result else {
            panic!("expected RMS machine-location lookup failure");
        };

        assert_eq!(error.to_string(), expected);

        let source = std::error::Error::source(&error).ok_or_else(|| {
            std::io::Error::other("machine-location error source was not retained")
        })?;

        assert_eq!(source.to_string(), expected);
        assert!(source.downcast_ref::<RackManagerError>().is_some());

        Ok(())
    }

    #[test]
    fn rack_firmware_repoll_preserves_completion_timestamp() {
        let completed_at = chrono::Utc::now();

        let job = FirmwareUpgradeJob {
            completed_at: Some(completed_at),
            machines: vec![FirmwareUpgradeDeviceStatus {
                node_id: "node-1".into(),
                mac: "00:11:22:33:44:55".into(),
                bmc_ip: "192.0.2.10".into(),
                status: FirmwareProgressState::Completed,
                job_id: Some("child-job".into()),
                parent_job_id: Some("parent-job".into()),
                error_message: None,
            }],
            ..Default::default()
        };

        let repolled = finish_rack_firmware_job(job);

        assert_eq!(repolled.completed_at, Some(completed_at));
    }

    #[test]
    fn power_action_maps_to_rms_operation() {
        carbide_test_support::scenarios!(
            run = |action| to_rms_power_operation(action).map_err(|error| error.to_string());
            "power on" {
                PowerAction::On => Yields(rms::PowerOperation::On as i32),
            }

            "power off" {
                PowerAction::GracefulShutdown => Yields(rms::PowerOperation::Off as i32),
                PowerAction::ForceOff => Yields(rms::PowerOperation::ForceOff as i32),
            }

            "reset" {
                PowerAction::GracefulRestart => Yields(rms::PowerOperation::GracefulRestart as i32),
                PowerAction::ForceRestart => Yields(rms::PowerOperation::ForceRestart as i32),
            }
            "unsupported AC cycle" {
                PowerAction::AcPowercycle => FailsWith(
                    "unsupported operation: RMS power control does not support AC power cycle".to_string(),
                ),
            }
        );
    }

    #[tokio::test]
    async fn ac_power_cycle_is_rejected_before_rms_dispatch_for_switches_and_shelves() {
        // A closed pool makes accidental identity lookups fail immediately.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://localhost/unused")
            .unwrap();
        pool.close().await;
        let mock = Arc::new(MockRmsApi::new());
        let backend = RmsBackend::new(
            mock.clone(),
            Some(mock.clone()),
            pool,
            Arc::new(rack_profile_config()),
            true,
            carbide_instrument::Instrumentation::noop(),
        );
        let action = PowerAction::AcPowercycle;
        for (component, error) in [
            (
                "switch",
                NvSwitchManager::power_control(&backend, &[make_sw_endpoint(SW_MAC_1)], action)
                    .await
                    .unwrap_err(),
            ),
            (
                "power shelf",
                PowerShelfManager::power_control(&backend, &[make_ps_endpoint(PS_MAC_1)], action)
                    .await
                    .unwrap_err(),
            ),
        ] {
            assert!(
                matches!(error, ComponentManagerError::Unsupported(_)),
                "{component}: {error}"
            );
        }
        assert!(mock.batch_set_power_state_calls().await.is_empty());
    }

    #[tokio::test]
    async fn compute_ac_power_cycle_uses_core_and_preserves_per_device_results() {
        use carbide_redfish::libredfish::test_support::{RedfishSim, RedfishSimAction};

        use crate::component_manager::build_component_manager;
        use crate::config::ComponentManagerConfig;

        // AC cycles need neither an RMS identity nor an RMS connection.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://localhost/unused")
            .unwrap();
        pool.close().await;
        let mock = Arc::new(MockRmsApi::new());
        let redfish = Arc::new(RedfishSim::default());
        let manager = build_component_manager(
            &ComponentManagerConfig {
                compute_tray_backend: ComputeTrayBackend::Rms,
                nv_switch_backend: NvSwitchBackend::Mock,
                power_shelf_backend: PowerShelfBackend::Mock,
                ..Default::default()
            },
            rack_profile_config(),
            Some(mock.clone()),
            None,
            Some(pool),
            Some(redfish.clone()),
            None,
            carbide_instrument::Instrumentation::noop(),
        )
        .await
        .unwrap();
        let endpoints = [
            make_ct_endpoint(CT_IP_1, CT_MAC_1),
            make_ct_endpoint(CT_IP_2, CT_MAC_2),
        ];
        let before = redfish.timepoint();
        redfish.fail_next_power_action(
            libredfish::SystemPowerControl::ACPowercycle,
            "AC cycle rejected",
        );
        let results = manager
            .compute_tray
            .power_control(&endpoints, PowerAction::AcPowercycle)
            .await
            .unwrap();
        assert_eq!(results.len(), 2);
        for (result, endpoint) in results.iter().zip(&endpoints) {
            assert_eq!(result.bmc_ip, endpoint.bmc_ip);
            assert_eq!(result.bmc_mac, endpoint.bmc_mac);
            assert!(result.backend_job_id.is_none());
        }
        assert!(!results[0].success);
        assert!(
            results[0]
                .error
                .as_deref()
                .unwrap()
                .contains("AC cycle rejected")
        );
        assert!(results[1].success);
        assert!(results[1].error.is_none());
        assert_eq!(
            redfish.actions_since(&before).for_host(CT_IP_1),
            vec![RedfishSimAction::PowerFailed(
                libredfish::SystemPowerControl::ACPowercycle
            )]
        );
        assert_eq!(
            redfish.actions_since(&before).for_host(CT_IP_2),
            vec![RedfishSimAction::Power(
                libredfish::SystemPowerControl::ACPowercycle
            )]
        );
        assert!(mock.batch_set_power_state_calls().await.is_empty());
    }

    #[test]
    fn firmware_job_state_maps_each_variant() {
        value_scenarios!(run = |state: rms::JobExecutionState| map_rms_firmware_job_state(state as i32);
            "states" {
                rms::JobExecutionState::Queued => FirmwareState::Queued,
                rms::JobExecutionState::Running => FirmwareState::InProgress,
                rms::JobExecutionState::Completed => FirmwareState::Completed,
                rms::JobExecutionState::Failed => FirmwareState::Failed,
            }
        );
    }

    #[test]
    fn firmware_job_state_unknown_for_unrecognized_value() {
        value_scenarios!(map_rms_firmware_job_state:
            "unrecognized" {
                0 => FirmwareState::Unknown,
                9999 => FirmwareState::Unknown,
            }
        );
    }

    #[tokio::test]
    async fn nvos_polling_updates_node_id_and_aggregate_status() {
        let mock = Arc::new(MockRmsApi::new());

        mock.enqueue_get_switch_system_image_job_status(Ok(
            rms::GetSwitchSystemImageJobStatusResponse {
                status: rms::ReturnCode::Success as i32,
                state: "RUNNING".into(),
                node_id: "new-node-id".into(),
                ..Default::default()
            },
        ))
        .await;

        let manager = RmsNvosUpdateManager {
            instrumentation: carbide_instrument::Instrumentation::noop(),
            client: mock.clone(),
        };

        let job = NvosUpdateJob {
            request: Some(model::rack::RackNvosUpdateRequest {
                target_version: Some("firmware-id".into()),
                requested_at: chrono::Utc::now(),
                switch_ids: vec![],
                firmware: false,
                skipped: false,
                failure: None,
            }),
            job_id: Some("parent-job".into()),
            firmware_id: "firmware-id".into(),
            image_filename: "nvos.img".into(),
            local_file_path: String::new(),
            version: None,
            status: Some("in_progress".into()),
            started_at: Some(chrono::Utc::now()),
            completed_at: Some(chrono::Utc::now()),
            switches: vec![NvosUpdateSwitchStatus {
                node_id: "old-node-id".into(),
                mac: "00:11:22:33:44:55".into(),
                bmc_ip: "10.0.0.10".into(),
                nvos_ip: "192.168.10.10".into(),
                status: "pending".into(),
                job_id: Some("child-job".into()),
                error_message: Some("stale error".into()),
                ..Default::default()
            }],
        };

        let updated = manager
            .get_nvos_update_status(&job)
            .await
            .expect("NVOS polling should succeed");
        assert_eq!(
            updated.request.as_ref().unwrap().requested_at,
            job.request.as_ref().unwrap().requested_at
        );

        assert_eq!(
            updated.request.as_ref().unwrap().target_version.as_deref(),
            Some("firmware-id")
        );

        assert_eq!(updated.switches[0].node_id, "new-node-id");
        assert_eq!(updated.switches[0].status, "in_progress");
        assert_eq!(updated.switches[0].error_message, None);
        assert_eq!(updated.status.as_deref(), Some("in_progress"));
        assert_eq!(updated.completed_at, None);

        mock.enqueue_get_switch_system_image_job_status(Ok(
            rms::GetSwitchSystemImageJobStatusResponse {
                status: rms::ReturnCode::Success as i32,
                state: "COMPLETED".into(),
                ..Default::default()
            },
        ))
        .await;

        let completed = manager
            .get_nvos_update_status(&updated)
            .await
            .expect("NVOS polling should succeed");

        let repolled = manager
            .get_nvos_update_status(&completed)
            .await
            .expect("completed NVOS polling should succeed");

        assert_eq!(completed.status.as_deref(), Some("completed"));
        assert!(completed.completed_at.is_some());
        assert_eq!(repolled.completed_at, completed.completed_at);

        let calls = mock.get_switch_system_image_job_status_calls().await;

        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call.job_id == "child-job"));
    }

    #[test]
    fn nvos_polling_maps_failed_state_and_uses_error_message() {
        let mut switch = NvosUpdateSwitchStatus {
            node_id: "node-id".into(),
            mac: "00:11:22:33:44:55".into(),
            bmc_ip: "10.0.0.10".into(),
            nvos_ip: "192.168.10.10".into(),
            status: "in_progress".into(),
            job_id: Some("job-2".into()),
            error_message: None,
            ..Default::default()
        };

        apply_nvos_job_status_response(
            &mut switch,
            "job-2",
            Ok(rms::GetSwitchSystemImageJobStatusResponse {
                status: rms::ReturnCode::Success as i32,
                state: "failed".into(),
                error_message: "image install failed".into(),
                ..Default::default()
            }),
        );

        assert_eq!(switch.status, "failed");

        assert_eq!(
            switch.error_message.as_deref(),
            Some("image install failed")
        );
    }

    #[test]
    fn nvos_polling_unknown_state_preserves_status_and_sets_error() {
        let mut switch = NvosUpdateSwitchStatus {
            node_id: "node-id".into(),
            mac: "00:11:22:33:44:55".into(),
            bmc_ip: "10.0.0.10".into(),
            nvos_ip: "192.168.10.10".into(),
            status: "pending".into(),
            job_id: Some("job-3".into()),
            error_message: None,
            ..Default::default()
        };

        apply_nvos_job_status_response(
            &mut switch,
            "job-3",
            Ok(rms::GetSwitchSystemImageJobStatusResponse {
                status: rms::ReturnCode::Success as i32,
                state: "mystery".into(),
                ..Default::default()
            }),
        );

        assert_eq!(switch.status, "pending");

        assert_eq!(
            switch.error_message.as_deref(),
            Some("Unknown RMS switch image job state mystery")
        );
    }

    #[test]
    fn nvos_polling_treats_missing_rms_job_as_unknown_image_failure() {
        let mut switch = NvosUpdateSwitchStatus {
            status: "in_progress".into(),
            job_id: Some("lost-job".into()),
            ..Default::default()
        };

        apply_nvos_job_status_response(
            &mut switch,
            "lost-job",
            Ok(rms::GetSwitchSystemImageJobStatusResponse {
                message: "job lost-job not found".into(),
                ..Default::default()
            }),
        );

        assert_eq!(switch.status, "failed");

        assert_eq!(
            switch.error_message.as_deref(),
            Some("job lost-job not found")
        );
    }

    #[tokio::test]
    async fn rack_nvos_password_recovery_uses_desired_password() {
        let mock = Arc::new(MockRmsApi::new());

        mock.enqueue_update_switch_system_password(Ok(rms::UpdateSwitchSystemPasswordResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "password-job".into(),
                ..Default::default()
            }),
        }))
        .await;

        let manager = RmsNvosUpdateManager {
            instrumentation: carbide_instrument::Instrumentation::noop(),
            client: mock.clone(),
        };

        let credentials = Credentials::UsernamePassword {
            username: "admin".into(),
            password: "desired-password".into(),
        };

        let job_id = manager
            .start_nvos_password_update(
                &RackId::new("rack-1"),
                &test_rms_profile(),
                &crate::test_support::test_switch_id("switch-1"),
                "192.0.2.20".parse().unwrap(),
                &credentials,
            )
            .await
            .unwrap();

        let calls = mock.update_switch_system_password_calls().await;
        let request = &calls[0];

        let endpoint = request.nodes.as_ref().unwrap().nodes[0]
            .host_endpoint
            .as_ref()
            .unwrap();

        assert_eq!(job_id, "password-job");
        assert_eq!(request.password, "desired-password");

        assert!(
            request.nodes.as_ref().unwrap().nodes[0]
                .bmc_endpoint
                .is_none()
        );

        assert!(matches!(
            endpoint.credentials.as_ref().and_then(|value| value.auth.as_ref()),
            Some(rms::credentials::Auth::UserPass(value))
                if value.password == "desired-password"
        ));
    }

    #[tokio::test]
    async fn rack_nvos_submission_builds_request_and_preserves_job_handles() {
        let mock = Arc::new(MockRmsApi::new());
        let rack_id = RackId::new("rack-1");
        let child_node_id = "switch-1";
        let parent_node_id = "switch-2";

        let child_switch = FirmwareUpgradeDeviceInfo {
            node_id: child_node_id.to_string(),
            mac: SW_MAC_1.to_string(),
            bmc_ip: "192.0.2.10".to_string(),
            bmc_username: "admin".to_string(),
            bmc_password: "password".to_string(),
            os_mac: Some("11:22:33:44:55:66".to_string()),
            os_ip: Some("192.0.2.20".to_string()),
            os_username: Some("nvos-admin".to_string()),
            os_password: Some("nvos-password".to_string()),
            os_hostname: None,
        };

        let parent_switch = FirmwareUpgradeDeviceInfo {
            node_id: parent_node_id.to_string(),
            mac: SW_MAC_2.to_string(),
            bmc_ip: "192.0.2.11".to_string(),
            os_mac: Some("22:33:44:55:66:77".to_string()),
            os_ip: Some("192.0.2.21".to_string()),
            ..child_switch.clone()
        };

        mock.enqueue_apply_switch_system_image(Ok(rms::ApplySwitchSystemImageResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "nvos-parent-job".to_string(),
                ..Default::default()
            }),
            jobs: vec![rms::SwitchSystemImageUpdateJobInfo {
                node_id: child_node_id.to_string(),
                job_id: "nvos-child-job".to_string(),
            }],
            object_id: "fw-json".to_string(),
            image_filename: "nvos.img".to_string(),
        }))
        .await;

        let manager = RmsNvosUpdateManager {
            instrumentation: carbide_instrument::Instrumentation::noop(),
            client: mock.clone(),
        };

        let job = manager
            .start_nvos_update(NvosUpdateRequest {
                rack_id: &rack_id,
                profile: &test_rms_profile(),
                config_json: r#"{"Id":"fw-nvos-default"}"#,
                access_token: "token",
                switches: vec![child_switch, parent_switch],
            })
            .await
            .expect("NVOS submission should succeed");

        assert_eq!(job.job_id.as_deref(), Some("nvos-parent-job"));
        assert_eq!(job.switches[0].job_id.as_deref(), Some("nvos-child-job"));
        assert_eq!(job.switches[1].job_id.as_deref(), Some("nvos-parent-job"));
        assert_eq!(job.status.as_deref(), Some("in_progress"));

        let calls = mock.apply_switch_system_image_calls().await;

        let [call] = calls.as_slice() else {
            panic!("expected one ApplySwitchSystemImage request");
        };

        assert_eq!(call.rack_id, rack_id.to_string());
        assert_eq!(call.config_json, r#"{"Id":"fw-nvos-default"}"#);
        assert_eq!(call.access_token.as_deref(), Some("token"));
        assert_eq!(call.software_type, "prod");
        assert_eq!(call.hardware_type, ANY_RACK_HARDWARE_TYPE);
        assert!(!call.allow_onie_recovery);

        let nodes = call.nodes.as_ref().expect("request nodes");

        let [child_node, parent_node] = nodes.nodes.as_slice() else {
            panic!("expected two switch nodes");
        };

        assert_eq!(child_node.node_id, child_node_id);
        assert_eq!(parent_node.node_id, parent_node_id);

        let bmc_endpoint = child_node.bmc_endpoint.as_ref().expect("BMC endpoint");
        let bmc_interface = bmc_endpoint.interface.as_ref().expect("BMC interface");

        assert_eq!(bmc_interface.ip_address, "192.0.2.10");
        assert_eq!(bmc_interface.mac_address, SW_MAC_1);

        assert!(matches!(
            bmc_endpoint
                .credentials
                .as_ref()
                .and_then(|credentials| credentials.auth.as_ref()),
            Some(rms::credentials::Auth::UserPass(credentials))
                if credentials.username == "admin" && credentials.password == "password"
        ));

        let host_endpoint = child_node.host_endpoint.as_ref().expect("NVOS endpoint");
        let host_interface = host_endpoint.interface.as_ref().expect("NVOS interface");

        assert_eq!(host_interface.ip_address, "192.0.2.20");
        assert_eq!(host_interface.mac_address, "11:22:33:44:55:66");

        assert!(matches!(
            host_endpoint
                .credentials
                .as_ref()
                .and_then(|credentials| credentials.auth.as_ref()),
            Some(rms::credentials::Auth::UserPass(credentials))
                if credentials.username == "nvos-admin"
                    && credentials.password == "nvos-password"
        ));
    }

    #[tokio::test]
    async fn rack_nvos_submission_preserves_rms_rpc_error_classification() {
        let mock = Arc::new(MockRmsApi::new());
        let rack_id = RackId::new("rack-1");

        let switch = FirmwareUpgradeDeviceInfo {
            node_id: "switch-1".to_string(),
            mac: SW_MAC_1.to_string(),
            bmc_ip: "192.0.2.10".to_string(),
            bmc_username: "admin".to_string(),
            bmc_password: "password".to_string(),
            os_mac: Some("11:22:33:44:55:66".to_string()),
            os_ip: Some("192.0.2.20".to_string()),
            os_username: Some("nvos-admin".to_string()),
            os_password: Some("nvos-password".to_string()),
            os_hostname: None,
        };

        mock.enqueue_apply_switch_system_image(Err(RackManagerError::ApiInvocationError(
            tonic::Status::invalid_argument("unsupported node descriptor"),
        )))
        .await;

        let manager = RmsNvosUpdateManager {
            instrumentation: carbide_instrument::Instrumentation::noop(),
            client: mock.clone(),
        };

        let result = manager
            .start_nvos_update(NvosUpdateRequest {
                rack_id: &rack_id,
                profile: &test_rms_profile(),
                config_json: r#"{"Id":"fw-nvos-default"}"#,
                access_token: "token",
                switches: vec![switch.clone()],
            })
            .await;

        let Err(ComponentManagerError::InvalidArgument(cause)) = result else {
            panic!("expected RMS InvalidArgument to remain InvalidArgument");
        };

        assert!(cause.contains("unsupported node descriptor"));

        mock.enqueue_apply_switch_system_image(Err(RackManagerError::ApiInvocationError(
            tonic::Status::unavailable("RMS unavailable"),
        )))
        .await;

        let result = manager
            .start_nvos_update(NvosUpdateRequest {
                rack_id: &rack_id,
                profile: &test_rms_profile(),
                config_json: r#"{"Id":"fw-nvos-default"}"#,
                access_token: "token",
                switches: vec![switch],
            })
            .await;

        let Err(ComponentManagerError::Internal(cause)) = result else {
            panic!("expected RMS Unavailable to remain Internal");
        };

        assert!(cause.contains("RMS unavailable"));
    }

    #[test]
    fn switch_system_image_job_state_maps_cancelled_and_verifying() {
        value_scenarios!(map_rms_switch_system_image_job_state:
            "cancelled" {
                "cancelled" => FirmwareState::Cancelled,
            }

            "verifying" {
                "verifying" => FirmwareState::Verifying,
            }
        );
    }

    #[test]
    fn switch_slot_and_tray_response_keeps_partial_values_and_one_diagnostic() {
        let details = |slot_number, tray_index| {
            Some(rms::NodeDeviceInfo {
                slot_number,
                tray_index,
                ..Default::default()
            })
        };
        check_values(
            [
                Check {
                    scenario: "missing device details",
                    input: None,
                    expect: RmsSwitchSlotAndTrayObservation {
                        slot_number: None,
                        tray_index: None,
                        error: Some("RMS returned no device info".to_string()),
                    },
                },
                Check {
                    scenario: "valid values",
                    input: details(Some(12), Some(4)),
                    expect: RmsSwitchSlotAndTrayObservation {
                        slot_number: Some(12),
                        tray_index: Some(4),
                        error: None,
                    },
                },
                Check {
                    scenario: "absent optional field",
                    input: details(Some(12), None),
                    expect: RmsSwitchSlotAndTrayObservation {
                        slot_number: Some(12),
                        tray_index: None,
                        error: None,
                    },
                },
                Check {
                    scenario: "invalid slot keeps tray",
                    input: details(Some(i32::MAX as u32 + 1), Some(4)),
                    expect: RmsSwitchSlotAndTrayObservation {
                        slot_number: None,
                        tray_index: Some(4),
                        error: Some(
                            "RMS returned slot_number outside the supported range".to_string(),
                        ),
                    },
                },
                Check {
                    scenario: "invalid tray keeps slot",
                    input: details(Some(12), Some(u32::MAX)),
                    expect: RmsSwitchSlotAndTrayObservation {
                        slot_number: Some(12),
                        tray_index: None,
                        error: Some(
                            "RMS returned tray_index outside the supported range".to_string(),
                        ),
                    },
                },
                Check {
                    scenario: "invalid fields share one diagnostic",
                    input: details(Some(u32::MAX), Some(u32::MAX)),
                    expect: RmsSwitchSlotAndTrayObservation {
                        slot_number: None,
                        tray_index: None,
                        error: Some(
                            "RMS returned slot_number and tray_index outside the supported range"
                                .to_string(),
                        ),
                    },
                },
            ],
            |details| classify_rms_switch_slot_and_tray(details.as_ref()),
        );
    }

    #[test]
    fn scale_up_fabric_response_status_preserves_unknown_codes() {
        value_scenarios!(scale_up_fabric_response_status_from_rms:
            "known codes" {
                rms::ReturnCode::Success as i32 => ScaleUpFabricResponseStatus::Success,
                rms::ReturnCode::Failure as i32 => ScaleUpFabricResponseStatus::Failure,
            }

            "unknown codes" {
                rms::ReturnCode::Unspecified as i32 => ScaleUpFabricResponseStatus::Unknown(
                    rms::ReturnCode::Unspecified as i32,
                ),
                17 => ScaleUpFabricResponseStatus::Unknown(17),
            }
        );
    }

    #[test]
    fn scale_up_fabric_job_status_maps_lifecycle_and_visibility() {
        let response = |job_id: &str,
                        execution_state: i32,
                        description: &str,
                        error_message: &str| rms::GetJobStatusResponse {
            job_states: vec![rms::JobStatus {
                job_id: job_id.to_string(),
                execution_state,
                state_description: description.to_string(),
                error_message: error_message.to_string(),
                ..Default::default()
            }],
        };

        value_scenarios!(run = |response| scale_up_fabric_job_status_from_rms("job-1", response);
            "job visibility" {
                rms::GetJobStatusResponse::default() => None,
                response("other-job", rms::JobExecutionState::Completed as i32, "", "") => None,
            }

            "pending jobs" {
                response("job-1", rms::JobExecutionState::Queued as i32, "queued", "")
                    => Some(ScaleUpFabricManagerJobStatus::Pending {
                        description: "queued".to_string(),
                    }),
                response("job-1", rms::JobExecutionState::Running as i32, "reconciling", "")
                    => Some(ScaleUpFabricManagerJobStatus::Pending {
                        description: "reconciling".to_string(),
                    }),
            }

            "terminal jobs" {
                response("job-1", rms::JobExecutionState::Completed as i32, "", "")
                    => Some(ScaleUpFabricManagerJobStatus::Completed),
                response("job-1", rms::JobExecutionState::Failed as i32, "", "")
                    => Some(ScaleUpFabricManagerJobStatus::Failed { error: None }),
                response("job-1", rms::JobExecutionState::Failed as i32, "", "fabric rejected")
                    => Some(ScaleUpFabricManagerJobStatus::Failed {
                        error: Some("fabric rejected".to_string()),
                    }),
            }

            "unknown states" {
                response("job-1", rms::JobExecutionState::Unspecified as i32, "", "")
                    => Some(ScaleUpFabricManagerJobStatus::Unknown {
                        execution_state: rms::JobExecutionState::Unspecified as i32,
                    }),
                response("job-1", 17, "", "")
                    => Some(ScaleUpFabricManagerJobStatus::Unknown { execution_state: 17 }),
            }
        );
    }

    #[test]
    fn scale_up_fabric_status_conversion_keeps_required_controller_data() {
        let status = scale_up_fabric_status_from_rms(rms::GetScaleUpFabricStatusResponse {
            status: rms::ReturnCode::Success as i32,
            fabric_status: Some(rms::ScaleUpFabricStatus {
                switches: vec![rms::ScaleUpFabricSwitchStatus {
                    node_id: "switch-1".to_string(),
                    enabled: true,
                    error_message: "inspection warning".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            error_message: "response warning".to_string(),
        });

        assert_eq!(
            status,
            ScaleUpFabricStatus {
                status: ScaleUpFabricResponseStatus::Success,
                switches: Some(vec![ScaleUpFabricSwitchStatus {
                    node_id: "switch-1".to_string(),
                    enabled: true,
                    error_message: "inspection warning".to_string(),
                }]),
                error_message: "response warning".to_string(),
            }
        );

        assert_eq!(
            scale_up_fabric_status_from_rms(rms::GetScaleUpFabricStatusResponse {
                status: rms::ReturnCode::Success as i32,
                fabric_status: None,
                error_message: String::new(),
            })
            .switches,
            None
        );
    }

    #[test]
    fn scale_up_fabric_service_status_conversion_normalizes_rms_payloads() {
        let entry = |status_json: &str, error_message: &str| rms::ScaleUpFabricServiceStatusEntry {
            status_json: status_json.to_string(),
            error_message: error_message.to_string(),
        };

        let status = |fabric_manager_state,
                      addition_info: Option<&str>,
                      reason: Option<&str>,
                      error_message: Option<&str>| FabricManagerStatus {
            fabric_manager_state,
            addition_info: addition_info.map(str::to_string),
            reason: reason.map(str::to_string),
            error_message: error_message.map(str::to_string),
        };

        check_values(
            [
                Check {
                    scenario: "ok preserves service details",
                    input: entry(
                        r#"{"addition-info":"CONTROL_PLANE_STATE_CONFIGURED","reason":"","status":"ok"}"#,
                        "",
                    ),
                    expect: status(
                        FabricManagerState::Ok,
                        Some("CONTROL_PLANE_STATE_CONFIGURED"),
                        Some(""),
                        None,
                    ),
                },
                Check {
                    scenario: "not ok preserves service details",
                    input: entry(
                        r#"{"addition-info":"","reason":"stopped by user","status":"not ok"}"#,
                        "",
                    ),
                    expect: status(
                        FabricManagerState::NotOk,
                        Some(""),
                        Some("stopped by user"),
                        None,
                    ),
                },
                Check {
                    scenario: "unknown status keeps available details",
                    input: entry(
                        r#"{"addition-info":"pending","reason":"new RMS state","status":"unexpected"}"#,
                        "",
                    ),
                    expect: status(
                        FabricManagerState::Unknown,
                        Some("pending"),
                        Some("new RMS state"),
                        None,
                    ),
                },
                Check {
                    scenario: "empty status json is unknown",
                    input: entry("", ""),
                    expect: status(FabricManagerState::Unknown, None, None, None),
                },
                Check {
                    scenario: "error message takes precedence over status json",
                    input: entry(
                        r#"{"addition-info":"CONTROL_PLANE_STATE_CONFIGURED","status":"ok"}"#,
                        "nmx-controller not started",
                    ),
                    expect: status(
                        FabricManagerState::Unknown,
                        None,
                        None,
                        Some("nmx-controller not started"),
                    ),
                },
                Check {
                    scenario: "malformed json is unknown",
                    input: entry("{not-json", ""),
                    expect: status(FabricManagerState::Unknown, None, None, None),
                },
            ],
            |entry| fabric_manager_status_from_rms("switch-1", entry),
        );
    }

    #[test]
    fn scale_up_fabric_configuration_requires_durable_job_id() {
        for job_id in ["", " \t"] {
            let result = scale_up_fabric_manager_job_id_from_rms(
                rms_v2::ConfigureScaleUpFabricManagerResponse {
                    selected_fabrics: Vec::new(),
                    job_id: job_id.to_string(),
                },
            );

            assert!(matches!(
                result,
                Err(ComponentManagerError::OperationOutcomeUnknown(_))
            ));
        }
    }

    #[test]
    fn configure_switch_certificate_job_state_maps_rms_states() {
        value_scenarios!(
            run = map_rms_configure_switch_certificate_job_state;
            "started" {
                "queued" => Some(ConfigureSwitchCertificateState::Started),
                "pending" => Some(ConfigureSwitchCertificateState::Started),
            }

            "in progress" {
                "running" => Some(ConfigureSwitchCertificateState::InProgress),
                "in_progress" => Some(ConfigureSwitchCertificateState::InProgress),
                "active" => Some(ConfigureSwitchCertificateState::InProgress),
            }

            "completed" {
                "completed" => Some(ConfigureSwitchCertificateState::Completed),
                "success" => Some(ConfigureSwitchCertificateState::Completed),
                "done" => Some(ConfigureSwitchCertificateState::Completed),
            }

            "failed" {
                "failed" => Some(ConfigureSwitchCertificateState::Failed),
                "error" => Some(ConfigureSwitchCertificateState::Failed),
            }

            "case insensitive" {
                "RUNNING" => Some(ConfigureSwitchCertificateState::InProgress),
            }

            "unrecognized" {
                "waiting_for_reboot" => None,
                "" => None,
            }
        );
    }

    #[tokio::test]
    async fn unrecognized_switch_certificate_job_state_keeps_polling_and_counts_silently() {
        const METRIC: &str = "carbide_rms_switch_certificate_unrecognized_job_states_total";

        let mock = MockRmsApi::new();
        mock.enqueue_get_configure_switch_certificate_job_status(Ok(
            MockRmsApi::configure_switch_certificate_job_status_ok("waiting_for_reboot"),
        ))
        .await;

        let metrics = MetricsCapture::owned();
        let (status, logs) = capture_logs_async(rms_get_configure_switch_certificate_job_status(
            &mock,
            "cert-job-1",
            metrics.instrumentation(),
        ))
        .await;
        let status = status.expect("unknown RMS state keeps certificate polling active");

        assert_eq!(status.state, ConfigureSwitchCertificateState::InProgress);
        assert!(status.error.is_none());
        assert!(
            logs.iter().all(|log| log.field("event_name")
                != Some("rms_switch_certificate_job_state_unrecognized")),
            "the polling fallback remains metric-only"
        );
        assert_eq!(metrics.counter_delta(METRIC, &[]), 1.0);

        let calls = mock
            .get_configure_switch_certificate_job_status_calls()
            .await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].job_id, "cert-job-1");
    }

    #[tokio::test]
    async fn switch_certificate_submission_error_has_unknown_outcome() {
        let responses = [
            (
                Err(RackManagerError::ApiInvocationError(
                    tonic::Status::unavailable("connection lost"),
                )),
                None,
            ),
            (
                Ok(rms::ConfigureSwitchCertificateResponse {
                    response: Some(rms::NodeBatchResponse {
                        status: rms::ReturnCode::Success as i32,
                        ..Default::default()
                    }),
                    jobs: Vec::new(),
                }),
                None,
            ),
            (
                Ok(rms::ConfigureSwitchCertificateResponse {
                    response: Some(rms::NodeBatchResponse {
                        status: rms::ReturnCode::Failure as i32,
                        message: "certificate configuration failed".to_string(),
                        ..Default::default()
                    }),
                    jobs: Vec::new(),
                }),
                None,
            ),
            (
                Ok(rms::ConfigureSwitchCertificateResponse {
                    response: Some(rms::NodeBatchResponse {
                        status: rms::ReturnCode::Failure as i32,
                        job_id: "partial-certificate-job".to_string(),
                        message: "certificate configuration partially accepted".to_string(),
                        ..Default::default()
                    }),
                    jobs: Vec::new(),
                }),
                Some("partial-certificate-job"),
            ),
        ];

        for (response, expected_job_id) in responses {
            let mock = MockRmsApi::new();

            mock.enqueue_configure_switch_certificate(response).await;

            let error = rms_configure_switch_certificate(
                &carbide_instrument::Instrumentation::noop(),
                &mock,
                vec![rms::NodeInfo::default()],
                None,
                None,
                None,
            )
            .await
            .expect_err("RMS did not accept the complete certificate batch");

            match error {
                ComponentManagerError::OperationOutcomeUnknown(_) => {
                    assert!(expected_job_id.is_none())
                }
                ComponentManagerError::SwitchCertificateSubmission { failure, .. } => {
                    assert_eq!(failure.job_id.as_deref(), expected_job_id);
                }
                other => panic!("unexpected submission error: {other}"),
            }
        }
    }

    #[tokio::test]
    async fn switch_certificate_missing_batch_preserves_returned_job_handles() {
        let mock = MockRmsApi::new();
        mock.enqueue_configure_switch_certificate(Ok(rms::ConfigureSwitchCertificateResponse {
            response: None,
            jobs: vec![
                rms::ConfigureSwitchCertificateJobInfo {
                    node_id: "switch-a".to_string(),
                    job_id: "child-a".to_string(),
                },
                rms::ConfigureSwitchCertificateJobInfo {
                    node_id: "switch-b".to_string(),
                    job_id: "child-b".to_string(),
                },
            ],
        }))
        .await;

        let error = rms_configure_switch_certificate(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            vec![rms::NodeInfo::default()],
            Some("switch-a"),
            None,
            None,
        )
        .await
        .expect_err("child handles alone do not prove successful submission");

        let ComponentManagerError::OperationOutcomeUnknown(message) = error else {
            panic!("missing batch result must preserve the unknown outcome");
        };
        assert!(message.contains("returned no batch result"));
        for expected in ["node switch-a: job child-a", "node switch-b: job child-b"] {
            assert!(message.contains(expected), "missing {expected}: {message}");
        }
    }

    #[test]
    fn switch_certificate_nested_jobs_keep_multiple_failures_for_one_node() {
        let jobs = vec![
            rms::JobStatus {
                job_id: "gateway".into(),
                child_job_ids: vec!["parent".into()],
                execution_state: rms::JobExecutionState::Failed as i32,
                ..Default::default()
            },
            rms::JobStatus {
                job_id: "parent".into(),
                child_job_ids: vec!["a".into(), "b".into()],
                execution_state: rms::JobExecutionState::Failed as i32,
                ..Default::default()
            },
            rms::JobStatus {
                job_id: "b".into(),
                node_id: Some("node".into()),
                execution_state: rms::JobExecutionState::Failed as i32,
                error_code: 999,
                ..Default::default()
            },
            rms::JobStatus {
                job_id: "a".into(),
                node_id: Some("node".into()),
                execution_state: rms::JobExecutionState::Failed as i32,
                error_code: rms::JobError::Timeout as i32,
                ..Default::default()
            },
        ];
        let failures = certificate_node_failures("gateway", &jobs).unwrap();
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].job_id.as_deref(), Some("a"));
        assert_eq!(failures[1].job_id.as_deref(), Some("b"));
        assert_eq!(failures[1].error_code, Some(999));
    }

    #[test]
    fn switch_certificate_children_preserve_each_failure_and_require_terminal_results() {
        let parent = rms::JobStatus {
            job_id: "parent".into(),
            child_job_ids: vec!["a".into(), "b".into()],
            execution_state: rms::JobExecutionState::Failed as i32,
            ..Default::default()
        };
        let child = |id: &str, code: i32| rms::JobStatus {
            job_id: id.into(),
            node_id: Some(format!("node-{id}")),
            parent_job_id: Some("parent".into()),
            execution_state: rms::JobExecutionState::Failed as i32,
            error_code: code,
            error_message: format!("certificate installation failed on node-{id}"),
            ..Default::default()
        };
        let a = child("a", rms::JobError::Timeout as i32);
        let b = child("b", rms::JobError::Unauthenticated as i32);
        let failure_a = SwitchCertificateNodeFailure {
            node_id: "node-a".into(),
            job_id: Some("a".into()),
            error_code: Some(rms::JobError::Timeout as i32),
            message: "certificate installation failed on node-a".into(),
        };
        let failure_b = SwitchCertificateNodeFailure {
            node_id: "node-b".into(),
            job_id: Some("b".into()),
            error_code: Some(rms::JobError::Unauthenticated as i32),
            message: "certificate installation failed on node-b".into(),
        };
        let cases = [
            (
                "both failures despite reversed response order",
                vec![parent.clone(), b.clone(), a.clone()],
                Ok(vec![failure_a.clone(), failure_b]),
            ),
            (
                "missing declared child",
                vec![parent.clone(), a.clone()],
                Ok(vec![
                    SwitchCertificateNodeFailure {
                        node_id: String::new(),
                        job_id: Some("b".into()),
                        error_code: None,
                        message: "RMS returned no status for this child job".into(),
                    },
                    failure_a,
                ]),
            ),
            (
                "child still running",
                vec![
                    parent.clone(),
                    a.clone(),
                    rms::JobStatus {
                        execution_state: rms::JobExecutionState::Running as i32,
                        ..b.clone()
                    },
                ],
                Err("RMS certificate job b has execution state JOB_EXECUTION_STATE_RUNNING (2)"),
            ),
            (
                "parent absent",
                vec![a.clone(), b.clone()],
                Err("RMS certificate job parent results are not yet available"),
            ),
            (
                "unknown child state",
                vec![
                    parent,
                    a,
                    rms::JobStatus {
                        execution_state: 999,
                        ..b
                    },
                ],
                Err("RMS certificate job b has execution state unknown (999)"),
            ),
        ];
        for (scenario, jobs, expected) in cases {
            let result = certificate_node_failures("parent", &jobs);
            match expected {
                Err(expected_error) => {
                    let Err(ComponentManagerError::Unavailable(message)) = result else {
                        panic!("{scenario}: expected a retryable diagnostic lookup failure");
                    };
                    assert!(message.contains(expected_error), "{scenario}: {message}");
                }
                Ok(failures) => assert_eq!(result.unwrap(), failures, "{scenario}"),
            }
        }
    }

    #[tokio::test]
    async fn switch_certificate_job_not_found_is_reported() {
        for (error_message, message, expected) in [
            (
                "job expired from RMS history",
                "lookup failed",
                "job expired from RMS history",
            ),
            (
                "",
                "job not found in RMS history",
                "job not found in RMS history",
            ),
            ("", "", "job was not found"),
        ] {
            let mock = MockRmsApi::new();
            mock.enqueue_get_configure_switch_certificate_job_status(Ok(
                rms::GetConfigureSwitchCertificateJobStatusResponse {
                    status: rms::ReturnCode::Failure as i32,
                    error_message: error_message.to_string(),
                    message: message.to_string(),
                    ..Default::default()
                },
            ))
            .await;

            let error = rms_get_configure_switch_certificate_job_status(
                &mock,
                "cert-job-1",
                &carbide_instrument::Instrumentation::noop(),
            )
            .await
            .expect_err("a missing RMS job must be reported");

            let ComponentManagerError::NotFound(detail) = error else {
                panic!("expected a missing RMS job error");
            };
            assert_eq!(
                detail,
                format!(
                    "RMS could not report status for switch certificate job cert-job-1: {expected}"
                )
            );
        }
    }

    #[test]
    fn password_rotation_job_state_maps_each_rms_variant() {
        value_scenarios!(run = |state: rms::JobExecutionState| map_rms_password_rotation_state(
            &rms::JobStatus {
                execution_state: state as i32,
                ..Default::default()
            }
        );
            "states" {
                rms::JobExecutionState::Unspecified => SwitchPasswordRotationState::Unknown,
                rms::JobExecutionState::Queued => SwitchPasswordRotationState::Pending,
                rms::JobExecutionState::Running => SwitchPasswordRotationState::Pending,
                rms::JobExecutionState::Completed => SwitchPasswordRotationState::Completed,
                rms::JobExecutionState::Failed => SwitchPasswordRotationState::Failed,
            }
        );
    }

    #[test]
    fn password_rotation_job_summary_handles_eventual_visibility_and_child_failure() {
        let job = |job_id: &str,
                   parent_job_id: Option<&str>,
                   execution_state: rms::JobExecutionState,
                   error_code: rms::JobError| rms::JobStatus {
            job_id: job_id.to_string(),
            parent_job_id: parent_job_id.map(str::to_string),
            execution_state: execution_state as i32,
            error_code: error_code as i32,
            ..Default::default()
        };

        let cases = [
            (
                "job not visible",
                Vec::new(),
                SwitchPasswordRotationState::NotFound,
            ),
            (
                "queued parent",
                vec![job(
                    "password-job",
                    None,
                    rms::JobExecutionState::Queued,
                    rms::JobError::Unspecified,
                )],
                SwitchPasswordRotationState::Pending,
            ),
            (
                "completed child visible before parent",
                vec![job(
                    "child-1",
                    Some("password-job"),
                    rms::JobExecutionState::Completed,
                    rms::JobError::Unspecified,
                )],
                SwitchPasswordRotationState::Completed,
            ),
            (
                "running child",
                vec![
                    job(
                        "password-job",
                        None,
                        rms::JobExecutionState::Queued,
                        rms::JobError::Unspecified,
                    ),
                    job(
                        "child-1",
                        Some("password-job"),
                        rms::JobExecutionState::Running,
                        rms::JobError::Unspecified,
                    ),
                ],
                SwitchPasswordRotationState::Pending,
            ),
            (
                "child failure overrides generic parent",
                vec![
                    job(
                        "password-job",
                        None,
                        rms::JobExecutionState::Failed,
                        rms::JobError::Other,
                    ),
                    job(
                        "child-1",
                        Some("password-job"),
                        rms::JobExecutionState::Failed,
                        rms::JobError::Unauthenticated,
                    ),
                ],
                SwitchPasswordRotationState::Failed,
            ),
        ];

        for (scenario, jobs, expected) in cases {
            assert_eq!(
                summarize_password_rotation_jobs("password-job", &jobs),
                expected,
                "{scenario}"
            );
        }
    }

    #[test]
    fn factory_reset_job_summary_requires_parent_and_all_declared_children() {
        let job = |job_id: &str,
                   parent_job_id: Option<&str>,
                   child_job_ids: &[&str],
                   execution_state: rms::JobExecutionState| rms::JobStatus {
            job_id: job_id.to_string(),
            parent_job_id: parent_job_id.map(str::to_string),
            child_job_ids: child_job_ids.iter().map(|id| (*id).to_string()).collect(),
            execution_state: execution_state as i32,
            ..Default::default()
        };

        let missing_child = vec![job(
            "factory-reset-job",
            None,
            &["child-1"],
            rms::JobExecutionState::Completed,
        )];

        assert_eq!(
            summarize_rms_switch_factory_reset_jobs("factory-reset-job", &missing_child)
                .expect("a missing declared child remains pending")
                .state,
            SwitchFactoryResetState::Pending
        );

        let no_children = vec![job(
            "factory-reset-job",
            None,
            &[],
            rms::JobExecutionState::Completed,
        )];

        assert_eq!(
            summarize_rms_switch_factory_reset_jobs("factory-reset-job", &no_children)
                .expect("a completed parent without per-switch state remains pending")
                .state,
            SwitchFactoryResetState::Pending
        );

        let completed = vec![
            job(
                "factory-reset-job",
                None,
                &["child-1"],
                rms::JobExecutionState::Completed,
            ),
            job(
                "child-1",
                Some("factory-reset-job"),
                &[],
                rms::JobExecutionState::Completed,
            ),
        ];

        assert_eq!(
            summarize_rms_switch_factory_reset_jobs("factory-reset-job", &completed)
                .expect("the complete job graph should succeed")
                .state,
            SwitchFactoryResetState::Completed
        );
    }

    #[test]
    fn factory_reset_job_summary_preserves_child_failure_details() {
        let failed_child = rms::JobStatus {
            job_id: "child-1".to_string(),
            parent_job_id: Some("factory-reset-job".to_string()),
            execution_state: rms::JobExecutionState::Failed as i32,
            error_code: rms::JobError::Unauthenticated as i32,
            error_message: "default login failed".to_string(),
            node_id: Some("switch-1".to_string()),
            ..Default::default()
        };

        let jobs = vec![
            rms::JobStatus {
                job_id: "factory-reset-job".to_string(),
                child_job_ids: vec!["child-1".to_string()],
                execution_state: rms::JobExecutionState::Failed as i32,
                ..Default::default()
            },
            failed_child,
        ];

        let status = summarize_rms_switch_factory_reset_jobs("factory-reset-job", &jobs)
            .expect("a failed job should remain an observed terminal status");

        assert_eq!(status.state, SwitchFactoryResetState::Failed);

        assert!(status.error.as_deref().is_some_and(|error| {
            error.contains("child-1")
                && error.contains("switch-1")
                && error.contains("JOB_ERROR_UNAUTHENTICATED")
                && error.contains("default login failed")
        }));
    }

    #[test]
    fn factory_reset_job_summary_preserves_unknown_outcomes() {
        assert!(matches!(
            summarize_rms_switch_factory_reset_jobs("factory-reset-job", &[]),
            Err(ComponentManagerError::OperationOutcomeUnknown(_))
        ));

        let jobs = vec![rms::JobStatus {
            job_id: "factory-reset-job".to_string(),
            execution_state: i32::MAX,
            ..Default::default()
        }];

        assert!(matches!(
            summarize_rms_switch_factory_reset_jobs("factory-reset-job", &jobs),
            Err(ComponentManagerError::OperationOutcomeUnknown(_))
        ));
    }

    #[test]
    fn aggregate_firmware_job_states_prioritizes_active_over_unknown() {
        value_scenarios!(run = |states| aggregate_firmware_job_states(states);
            "active wins over unknown" {
                &[
                    FirmwareState::Completed,
                    FirmwareState::Unknown,
                    FirmwareState::InProgress,
                ] => FirmwareState::InProgress,
                &[
                    FirmwareState::Completed,
                    FirmwareState::Queued,
                    FirmwareState::Unknown,
                ] => FirmwareState::Queued,
            }
        );
    }

    #[test]
    fn aggregate_firmware_job_states_terminal_failures_win() {
        value_scenarios!(run = |states| aggregate_firmware_job_states(states);
            "terminal failures win" {
                &[
                    FirmwareState::Failed,
                    FirmwareState::InProgress,
                    FirmwareState::Unknown,
                ] => FirmwareState::Failed,
                &[
                    FirmwareState::Cancelled,
                    FirmwareState::InProgress,
                    FirmwareState::Unknown,
                ] => FirmwareState::Cancelled,
            }
        );
    }

    #[test]
    fn power_shelf_firmware_object_filter_collapses_components() {
        let filters = power_shelf_firmware_object_component_filters(&[
            PowerShelfComponent::Pmc,
            PowerShelfComponent::Psu,
        ]);

        assert_eq!(filters, ["PowerShelfFW"]);
    }

    #[test]
    fn switch_firmware_object_filters_map_supported_components() {
        let filters = switch_firmware_object_component_filters(&[
            NvSwitchComponent::Bmc,
            NvSwitchComponent::Cpld,
            NvSwitchComponent::Bios,
        ]);

        assert_eq!(filters, ["BMC", "CPLD", "BIOS"]);
    }

    #[test]
    fn switch_firmware_object_filters_skip_nvos() {
        let filters = switch_firmware_object_component_filters(&[
            NvSwitchComponent::Bmc,
            NvSwitchComponent::Nvos,
        ]);

        assert_eq!(filters, ["BMC"]);
        assert!(switch_update_includes_firmware_object(&[
            NvSwitchComponent::Bmc,
            NvSwitchComponent::Nvos,
        ]));
        assert!(switch_update_includes_system_image(&[
            NvSwitchComponent::Bmc,
            NvSwitchComponent::Nvos,
        ]));
    }

    #[test]
    fn switch_empty_component_list_updates_firmware_object_and_system_image() {
        assert!(switch_update_includes_firmware_object(&[]));
        assert!(switch_update_includes_system_image(&[]));
        assert!(switch_firmware_object_component_filters(&[]).is_empty());
    }

    #[test]
    fn compute_tray_component_filters_map_to_rms_names() {
        assert_eq!(
            compute_tray_firmware_object_component_filters(&[
                ComputeTrayComponent::Bmc,
                ComputeTrayComponent::Bios,
            ]),
            vec!["BMC".to_owned(), "BIOS".to_owned()]
        );
        assert!(compute_tray_firmware_object_component_filters(&[]).is_empty());
    }

    #[test]
    fn firmware_update_missing_batch_response_is_failure() {
        let response = rms::ApplyFirmwareObjectResponse {
            response: None,
            object_id: "fw-json".to_owned(),
            jobs: vec![rms::NodeFirmwareJobInfo {
                node_id: "node-1".to_owned(),
                job_id: "job-1".to_owned(),
            }],
        };

        let (success, error, job_id) = summarize_firmware_object_apply_response(response, "node-1");

        assert!(!success);
        assert_eq!(error.as_deref(), Some("RMS firmware update failed"));
        assert_eq!(job_id.as_deref(), Some("job-1"));
    }

    #[test]
    fn rms_power_observations_preserve_states_and_reject_invalid_values() {
        check_cases(
            [
                ("on", "ON", Yields(Some(PowerState::On))),
                ("off", "Off", Yields(Some(PowerState::Off))),
                (
                    "powering on",
                    "pOwErInGoN",
                    Yields(Some(PowerState::PoweringOn)),
                ),
                (
                    "powering off",
                    "PoweringOff",
                    Yields(Some(PowerState::PoweringOff)),
                ),
                ("paused", "Paused", Yields(Some(PowerState::Paused))),
                ("reset", "Reset", Yields(Some(PowerState::Reset))),
                (
                    "explicit unknown",
                    "UNKNOWN",
                    Yields(Some(PowerState::Unknown)),
                ),
                (
                    "unrecognized state",
                    "sleeping",
                    FailsWith("unrecognized RMS power state: \"sleeping\"".to_owned()),
                ),
                (
                    "empty state",
                    "",
                    FailsWith("unrecognized RMS power state: \"\"".to_owned()),
                ),
            ]
            .map(|(scenario, input, expect)| Case {
                scenario,
                input,
                expect,
            }),
            |state| rms_power_state_for_node(&power_read_response(&[("node-1", state)]), "node-1"),
        );
    }

    fn power_read_response(states: &[(&str, &str)]) -> rms::BatchGetPowerStateResponse {
        rms::BatchGetPowerStateResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                node_results: states
                    .iter()
                    .map(|(node_id, _)| rms::NodeOperationResult {
                        node_id: (*node_id).to_owned(),
                        status: rms::ReturnCode::Success as i32,
                        error_message: String::new(),
                    })
                    .collect(),
                ..Default::default()
            }),
            node_power_states: states
                .iter()
                .map(|(node_id, pstate)| rms::NodePowerState {
                    node_id: (*node_id).to_owned(),
                    pstate: (*pstate).to_owned(),
                })
                .collect(),
        }
    }

    /// Exercises firmware wiring once for each role, including expected compute
    /// inventory and an occupied IP that must never receive its credentials.
    #[carbide_macros::sqlx_test]
    async fn firmware_inventory_uses_passive_descriptor_routes(pool: sqlx::PgPool) {
        use crate::firmware_inventory::{
            FirmwareComponent, FirmwareInventoryEntry, FirmwareReadError,
        };

        let (mock, mut backend, rack_id, ps1, _, sw1, _) = make_backend(&pool).await;
        // The expected rack sorts after the managed rack's UUID, fixing RPC order.
        let expected_rack = RackId::new("zz-firmware-expected");
        let capabilities = &mut Arc::make_mut(&mut backend.rack_profiles)
            .rack_profiles
            .get_mut(TEST_RACK_PROFILE_ID)
            .unwrap()
            .rack_capabilities;
        capabilities.compute.count = 1;
        capabilities.switch.count = 2;
        capabilities.power_shelf.count = 2;
        let mut txn = pool.txn_begin().await.unwrap();
        let ct1 = seed_machine(&mut txn, CT_MAC_1, CT_IP_1, "CT-001", &rack_id).await;
        seed_pre_ingestion_compute_tray(&mut txn, CT_MAC_2, &expected_rack, false).await;
        txn.commit().await.unwrap();
        let switch_mac = SW_MAC_1.parse().unwrap();
        let tracked = HashMap::from([(
            switch_mac,
            vec![RmsTrackedFirmwareJob::SwitchSystemImage(
                "system-job".to_owned(),
            )],
        )]);
        *backend.firmware_jobs.lock().unwrap() = tracked.clone();
        backend.staged_firmware_objects.lock().unwrap().insert(
            switch_mac,
            StagedFirmwareObject::Staged {
                system_image_job: "system-job".to_owned(),
                trace_id: None,
                config_json: "private manifest".to_owned(),
                component_filters: vec!["bmc".to_owned()],
                options: FirmwareUpdateOptions {
                    access_token: Some("private access token".to_owned()),
                    force_update: true,
                },
            },
        );
        db::direct_dispatch_rms_job::save(
            &pool,
            switch_mac,
            RmsJobKind::SwitchSystemImage,
            "system-job",
        )
        .await
        .unwrap();
        let saved = db::direct_dispatch_rms_job::get_firmware_jobs(&pool, switch_mac)
            .await
            .unwrap();
        assert_eq!(
            saved,
            [(RmsJobKind::SwitchSystemImage, "system-job".to_owned())]
        );
        let mut switch = make_sw_endpoint(SW_MAC_1);
        switch.nvos_host_name = Some("switch-host.example".to_owned());
        for node_id in [
            sw1.to_string(),
            ps1.to_string(),
            ct1.to_string(),
            CT_MAC_2.parse::<MacAddress>().unwrap().to_string(),
        ] {
            mock.enqueue_batch_get_firmware_inventory(Ok(rms::BatchGetFirmwareInventoryResponse {
                // Declare Success explicitly: proto default means Unspecified.
                response: Some(rms::NodeBatchResponse {
                    status: rms::ReturnCode::Success as i32,
                    ..Default::default()
                }),
                nodes: vec![rms::NodeFirmwareInventory {
                    firmware_list: if node_id == sw1.to_string() {
                        vec![rms::FirmwareInventoryInfo {
                            name: "switch-fw".to_owned(),
                            version: "42".to_owned(),
                            target: "/switch-fw".to_owned(),
                            ..Default::default()
                        }]
                    } else {
                        Vec::new()
                    },
                    node_id,
                }],
            }))
            .await;
        }
        let compute = [
            make_ct_endpoint(CT_IP_2, CT_MAC_2),
            make_ct_endpoint(CT_IP_1, CT_MAC_1),
            make_ct_endpoint(CT_IP_1, CT_MAC_1),
            // Valid expected inventory cannot authorize the occupied BMC IP.
            make_ct_endpoint(CT_IP_1, CT_MAC_2),
        ];

        let switch_results = NvSwitchManager::get_firmware_inventory(&backend, &[switch])
            .await
            .unwrap();
        let shelf_results =
            PowerShelfManager::get_firmware_inventory(&backend, &[make_ps_endpoint(PS_MAC_1)])
                .await
                .unwrap();
        let compute_results = ComputeTrayManager::get_firmware_inventory(&backend, &compute)
            .await
            .unwrap();

        for source in [
            NvSwitchManager::firmware_inventory_source(&backend),
            PowerShelfManager::firmware_inventory_source(&backend),
            ComputeTrayManager::firmware_inventory_source(&backend),
        ] {
            assert_eq!(source, Some(FirmwareInventorySource::Rms));
        }
        for (results, macs) in [
            (&switch_results, vec![SW_MAC_1]),
            (&shelf_results, vec![PS_MAC_1]),
            (
                &compute_results,
                vec![CT_MAC_2, CT_MAC_1, CT_MAC_1, CT_MAC_2],
            ),
        ] {
            assert_eq!(results.len(), macs.len());
            for (result, mac) in results.iter().zip(macs) {
                assert_eq!(result.mac_address, mac.parse::<MacAddress>().unwrap());
            }
        }
        assert_eq!(
            switch_results[0].inventory,
            Ok(vec![FirmwareInventoryEntry {
                inventory_id: None,
                firmware: Ok(FirmwareComponent {
                    id: None,
                    resource_uri: None,
                    name: Some("switch-fw".to_owned()),
                    version: Some("42".to_owned()),
                    update_target: Some("/switch-fw".to_owned()),
                    description: None,
                    release_date: None,
                }),
            }])
        );
        assert_eq!(shelf_results[0].inventory, Ok(Vec::new()));
        assert!(
            compute_results[..3]
                .iter()
                .all(|result| result.inventory == Ok(Vec::new()))
        );
        assert_eq!(
            compute_results[3].inventory,
            Err(FirmwareReadError::ReadFailed)
        );
        let calls = mock.batch_get_firmware_inventory_calls().await;
        assert_eq!(calls.len(), 4);
        for (call, node_id, role, mac, ip, rack) in [
            (
                &calls[0],
                sw1.to_string(),
                ROLE_SWITCH,
                SW_MAC_1,
                "10.0.0.1",
                &rack_id,
            ),
            (
                &calls[1],
                ps1.to_string(),
                ROLE_POWER_SHELF,
                PS_MAC_1,
                "10.0.0.1",
                &rack_id,
            ),
            (
                &calls[2],
                ct1.to_string(),
                ROLE_COMPUTE,
                CT_MAC_1,
                CT_IP_1,
                &rack_id,
            ),
            (
                &calls[3],
                CT_MAC_2.parse::<MacAddress>().unwrap().to_string(),
                ROLE_COMPUTE,
                CT_MAC_2,
                CT_IP_2,
                &expected_rack,
            ),
        ] {
            let nodes = &call.nodes.as_ref().unwrap().nodes;
            assert_eq!(nodes.len(), 1);
            let node = &nodes[0];
            assert_eq!(node.node_id, node_id);
            assert_eq!(node.rack_id, rack.to_string());
            assert_descriptor_node(node, role);
            if role != ROLE_SWITCH {
                assert!(node.host_endpoint.is_none());
            }
            let endpoint = node.bmc_endpoint.as_ref().unwrap();
            assert_eq!(endpoint.interface.as_ref().unwrap().mac_address, mac);
            assert_eq!(endpoint.interface.as_ref().unwrap().ip_address, ip);
            assert_eq!(
                endpoint.credentials,
                Some(credentials_to_rms(&Credentials::UsernamePassword {
                    username: "admin".to_owned(),
                    password: "pass".to_owned(),
                }))
            );
        }
        let host = calls[0].nodes.as_ref().unwrap().nodes[0]
            .host_endpoint
            .as_ref()
            .unwrap();
        assert_eq!(host.interface.as_ref().unwrap().ip_address, "10.0.0.2");
        assert_eq!(
            host.interface.as_ref().unwrap().mac_address,
            "11:22:33:44:55:66"
        );
        assert_eq!(
            host.interface.as_ref().unwrap().host_name.as_deref(),
            Some("switch-host.example")
        );
        assert_eq!(
            host.credentials,
            Some(credentials_to_rms(&Credentials::UsernamePassword {
                username: "nvos-admin".to_owned(),
                password: "nvos-pass".to_owned(),
            }))
        );
        assert!(mock.apply_firmware_object_calls().await.is_empty());
        assert!(mock.apply_switch_system_image_calls().await.is_empty());
        assert!(mock.batch_set_power_state_calls().await.is_empty());
        assert_eq!(*backend.firmware_jobs.lock().unwrap(), tracked);
        {
            let staged = backend.staged_firmware_objects.lock().unwrap();
            assert_eq!(staged.len(), 1);
            let StagedFirmwareObject::Staged {
                system_image_job,
                config_json,
                component_filters,
                options,
                ..
            } = staged.get(&switch_mac).unwrap()
            else {
                panic!("passive read changed the staged phase")
            };
            assert_eq!(
                (
                    system_image_job.as_str(),
                    config_json.as_str(),
                    component_filters.as_slice(),
                    options.access_token.as_deref(),
                    options.force_update
                ),
                (
                    "system-job",
                    "private manifest",
                    &["bmc".to_owned()][..],
                    Some("private access token"),
                    true
                )
            );
        }
        assert_eq!(
            db::direct_dispatch_rms_job::get_firmware_jobs(&pool, switch_mac)
                .await
                .unwrap(),
            saved
        );
    }

    /// Explicit names stay with their slots; missing names come only from DB,
    /// even when another endpoint supplies a name for the same interface MAC.
    #[carbide_macros::sqlx_test]
    async fn firmware_switch_hostnames_preserve_slot_conflicts_and_db_fallback(pool: sqlx::PgPool) {
        use crate::firmware_inventory::FirmwareReadError;
        let (mock, mut backend, rack, _, _, sw1, sw2) = make_backend(&pool).await;
        let capabilities = &mut Arc::make_mut(&mut backend.rack_profiles)
            .rack_profiles
            .get_mut(TEST_RACK_PROFILE_ID)
            .unwrap()
            .rack_capabilities;
        capabilities.compute.count = 1;
        capabilities.switch.count = 2;
        capabilities.power_shelf.count = 2;
        let mut txn = pool.txn_begin().await.unwrap();
        seed_machine(&mut txn, CT_MAC_1, CT_IP_1, "hostname-from-db", &rack).await;
        txn.commit().await.unwrap();
        let mut first = make_sw_endpoint(SW_MAC_1);
        first.nvos_host_name = Some("caller-a".to_owned());
        let mut second = first.clone();
        second.nvos_host_name = Some("caller-b".to_owned());
        let mut healthy = make_sw_endpoint(SW_MAC_2);
        healthy.nvos_host_name = Some("healthy".to_owned());
        mock.enqueue_batch_get_firmware_inventory(Ok(rms::BatchGetFirmwareInventoryResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                ..Default::default()
            }),
            nodes: vec![rms::NodeFirmwareInventory {
                node_id: sw2.to_string(),
                firmware_list: Vec::new(),
            }],
        }))
        .await;

        let results = NvSwitchManager::get_firmware_inventory(
            &backend,
            &[first.clone(), second, first, healthy.clone()],
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 4);
        assert!(
            results[..3]
                .iter()
                .all(|result| result.inventory == Err(FirmwareReadError::ReadFailed))
        );
        assert_eq!(results[3].inventory, Ok(Vec::new()));
        let calls = mock.batch_get_firmware_inventory_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].nodes.as_ref().unwrap().nodes.len(), 1);
        assert_eq!(
            calls[0].nodes.as_ref().unwrap().nodes[0].node_id,
            sw2.to_string()
        );

        // Reuse the seeded interface's hostname as the missing NVUE name. Both
        // endpoints use its MAC, but the healthy slot's explicit name stays local.
        let mut missing = make_sw_endpoint(SW_MAC_1);
        missing.nvos_mac = CT_MAC_1.parse().unwrap();
        healthy.nvos_mac = missing.nvos_mac;
        mock.enqueue_batch_get_firmware_inventory(Ok(rms::BatchGetFirmwareInventoryResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                ..Default::default()
            }),
            nodes: [sw1.to_string(), sw2.to_string()]
                .into_iter()
                .map(|node_id| rms::NodeFirmwareInventory {
                    node_id,
                    firmware_list: Vec::new(),
                })
                .collect(),
        }))
        .await;

        let results = NvSwitchManager::get_firmware_inventory(&backend, &[missing, healthy])
            .await
            .unwrap();

        assert!(
            results
                .iter()
                .all(|result| result.inventory == Ok(Vec::new()))
        );
        let calls = mock.batch_get_firmware_inventory_calls().await;
        let nodes = &calls[1].nodes.as_ref().unwrap().nodes;
        assert_eq!(nodes.len(), 2);
        for (id, name) in [
            (sw1.to_string(), "hostname-from-db"),
            (sw2.to_string(), "healthy"),
        ] {
            let node = nodes.iter().find(|node| node.node_id == id).unwrap();
            assert_eq!(
                node.host_endpoint
                    .as_ref()
                    .unwrap()
                    .interface
                    .as_ref()
                    .unwrap()
                    .host_name
                    .as_deref(),
                Some(name)
            );
        }
    }

    /// Every role releases a healthy snapshot before RMS, drops a blocked
    /// snapshot on caller cancellation, and includes pool waits in its budget.
    #[carbide_macros::sqlx_test]
    async fn firmware_preparation_cancellation_releases_database_capacity(pool: sqlx::PgPool) {
        use crate::firmware_inventory::FirmwareReadError;
        let (mock, mut backend, rack_id, ps1, _, sw1, _) = make_backend(&pool).await;
        let capabilities = &mut Arc::make_mut(&mut backend.rack_profiles)
            .rack_profiles
            .get_mut(TEST_RACK_PROFILE_ID)
            .unwrap()
            .rack_capabilities;
        capabilities.compute.count = 1;
        capabilities.switch.count = 2;
        capabilities.power_shelf.count = 2;
        let mut txn = pool.txn_begin().await.unwrap();
        let ct1 = seed_machine(&mut txn, CT_MAC_1, CT_IP_1, "CT-001", &rack_id).await;
        txn.commit().await.unwrap();
        let compute = [make_ct_endpoint(CT_IP_1, CT_MAC_1)];
        let switches = [make_sw_endpoint(SW_MAC_1)];
        let shelves = [make_ps_endpoint(PS_MAC_1)];
        for (role, table, node_id) in [
            (ROLE_COMPUTE, "machines", ct1.to_string()),
            (ROLE_SWITCH, "switches", sw1.to_string()),
            (ROLE_POWER_SHELF, "power_shelves", ps1.to_string()),
        ] {
            let reader_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(60))
                .connect_with(pool.connect_options().as_ref().clone())
                .await
                .unwrap();
            backend.db = reader_pool.clone();
            // Disable an inherited timeout so it cannot rescue blocked cleanup.
            let _: String =
                sqlx::query_scalar("SELECT set_config('statement_timeout', '0', false)")
                    .fetch_one(&reader_pool)
                    .await
                    .unwrap();
            let reader_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&reader_pool)
                .await
                .unwrap();
            let request = || async {
                match role {
                    ROLE_COMPUTE => {
                        ComputeTrayManager::get_firmware_inventory(&backend, &compute).await
                    }
                    ROLE_SWITCH => {
                        NvSwitchManager::get_firmware_inventory(&backend, &switches).await
                    }
                    _ => PowerShelfManager::get_firmware_inventory(&backend, &shelves).await,
                }
            };
            mock.enqueue_batch_get_firmware_inventory(Ok(rms::BatchGetFirmwareInventoryResponse {
                response: Some(rms::NodeBatchResponse {
                    status: rms::ReturnCode::Success as i32,
                    ..Default::default()
                }),
                nodes: vec![rms::NodeFirmwareInventory {
                    node_id,
                    firmware_list: Vec::new(),
                }],
            }))
            .await;
            let (arrival, release) = mock.block_next_batch_get_firmware_inventory().await;
            let mut read = Box::pin(request());
            tokio::select! {
                arrived = tokio::time::timeout(Duration::from_secs(10), arrival) => arrived.unwrap().unwrap(),
                result = &mut read => panic!("{role} RPC finished before its gate: {result:?}"),
            }

            let reused: i32 = tokio::time::timeout(
                Duration::from_secs(2),
                sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&reader_pool),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                reused, reader_pid,
                "{role} snapshot must commit and return before RMS"
            );
            release.send(()).unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), read)
                    .await
                    .unwrap()
                    .unwrap()[0]
                    .inventory,
                Ok(Vec::new())
            );

            let mut blocker = pool.txn_begin().await.unwrap();
            let lock_statement = match role {
                ROLE_COMPUTE => "LOCK TABLE machines IN ACCESS EXCLUSIVE MODE",
                ROLE_SWITCH => "LOCK TABLE switches IN ACCESS EXCLUSIVE MODE",
                _ => "LOCK TABLE power_shelves IN ACCESS EXCLUSIVE MODE",
            };
            sqlx::query(lock_statement)
                .execute(&mut *blocker)
                .await
                .unwrap();
            let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *blocker)
                .await
                .unwrap();
            let mut read = Box::pin(request());
            let fragment = format!("FROM {table}");
            let mut observer = PgPoolReader::from(pool.clone());
            let blocked_pid = tokio::select! {
                observed = tokio::time::timeout(Duration::from_secs(2), db::test_support::postgres::wait_for_blocked_query(&mut observer, blocker_pid, &fragment)) => observed.unwrap(),
                result = &mut read => panic!("{role} query did not block: {result:?}"),
            };
            assert_eq!(blocked_pid, reader_pid);

            drop(read);

            assert_eq!(
                reader_pool.size(),
                0,
                "{role} caller drop must release capacity synchronously"
            );
            // Keep the lock until a replacement borrower completes, so normal
            // SQLx cleanup cannot conceal a retained local pool slot.
            let recovered = tokio::time::timeout(
                Duration::from_secs(2),
                sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&reader_pool),
            )
            .await;
            blocker.rollback().await.unwrap();
            assert_eq!(recovered.unwrap().unwrap(), 1);

            let held = reader_pool.acquire().await.unwrap();
            tokio::time::pause();
            let start = Instant::now();
            let timed_out = tokio::time::timeout(Duration::from_secs(120), request()).await;
            let finished = Instant::now();
            tokio::time::resume();
            drop(held);
            let deadline = start + Duration::from_secs(30);
            // A timer started after real SQL setup can round up by one tick.
            assert!(
                (deadline..=deadline + Duration::from_millis(1)).contains(&finished),
                "{role}"
            );
            assert_eq!(
                timed_out.unwrap().unwrap()[0].inventory,
                Err(FirmwareReadError::DeadlineExceeded)
            );
            reader_pool.close().await;
        }
        assert_eq!(mock.batch_get_firmware_inventory_calls().await.len(), 3);
    }

    #[carbide_macros::sqlx_test]
    async fn power_observations_identify_management_macs_in_endpoint_order(pool: sqlx::PgPool) {
        let (mock, backend, rack_id, ps1, ps2, sw1, sw2) = make_backend(&pool).await;
        let mut txn = pool.txn_begin().await.expect("begin compute setup");
        let ct1 = seed_machine(&mut txn, CT_MAC_1, CT_IP_1, "CT-001", &rack_id).await;
        let ct2 = seed_machine(&mut txn, CT_MAC_2, CT_IP_2, "CT-002", &rack_id).await;
        txn.commit().await.expect("commit compute setup");
        for (first, second) in [
            (sw1.to_string(), sw2.to_string()),
            (ps1.to_string(), ps2.to_string()),
            (ct1.to_string(), ct2.to_string()),
        ] {
            mock.enqueue_batch_get_power_state(Ok(power_read_response(&[
                (&first, "OFF"),
                (&second, "ON"),
            ])))
            .await;
        }

        let connections = [
            (
                sw2.to_string(),
                SW_MAC_2,
                "10.0.2.2",
                "switch-2",
                "switch-password-2",
            ),
            (
                sw1.to_string(),
                SW_MAC_1,
                "10.0.2.1",
                "switch-1",
                "switch-password-1",
            ),
            (
                ps2.to_string(),
                PS_MAC_2,
                "10.0.3.2",
                "shelf-2",
                "shelf-password-2",
            ),
            (
                ps1.to_string(),
                PS_MAC_1,
                "10.0.3.1",
                "shelf-1",
                "shelf-password-1",
            ),
            (
                ct2.to_string(),
                CT_MAC_2,
                CT_IP_2,
                "compute-2",
                "compute-password-2",
            ),
            (
                ct1.to_string(),
                CT_MAC_1,
                CT_IP_1,
                "compute-1",
                "compute-password-1",
            ),
        ];
        let mut switches = [
            make_sw_endpoint(SW_MAC_2),
            make_sw_endpoint(SW_MAC_1),
            make_sw_endpoint(UNKNOWN_MAC),
        ];
        for (endpoint, (_, _, ip, username, password)) in switches.iter_mut().zip(&connections[..2])
        {
            endpoint.bmc_ip = ip.parse().expect("switch BMC IP");
            endpoint.bmc_credentials = Credentials::UsernamePassword {
                username: (*username).to_owned(),
                password: (*password).to_owned(),
            };
        }
        let mut shelves = [
            make_ps_endpoint(PS_MAC_2),
            make_ps_endpoint(PS_MAC_1),
            make_ps_endpoint(UNKNOWN_MAC),
        ];
        for (endpoint, (_, _, ip, username, password)) in shelves.iter_mut().zip(&connections[2..4])
        {
            endpoint.pmc_ip = ip.parse().expect("shelf PMC IP");
            endpoint.pmc_credentials = Credentials::UsernamePassword {
                username: (*username).to_owned(),
                password: (*password).to_owned(),
            };
        }
        let mut compute = [
            make_ct_endpoint(CT_IP_2, CT_MAC_2),
            make_ct_endpoint(CT_IP_1, CT_MAC_1),
            make_ct_endpoint(CT_IP_2, CT_MAC_1),
            make_ct_endpoint("10.9.9.9", UNKNOWN_MAC),
        ];
        for (endpoint, (_, _, _, username, password)) in compute.iter_mut().zip(&connections[4..]) {
            endpoint.bmc_credentials = Credentials::UsernamePassword {
                username: (*username).to_owned(),
                password: (*password).to_owned(),
            };
        }
        let observations = [
            (
                NvSwitchManager::get_power_state(&backend, &switches)
                    .await
                    .expect("switch power states"),
                vec![SW_MAC_2, SW_MAC_1, UNKNOWN_MAC],
                vec![RMS_IDENTITY_LOOKUP_ERROR.to_owned()],
                ROLE_SWITCH,
            ),
            (
                PowerShelfManager::get_power_state(&backend, &shelves)
                    .await
                    .expect("shelf power states"),
                vec![PS_MAC_2, PS_MAC_1, UNKNOWN_MAC],
                vec![RMS_IDENTITY_LOOKUP_ERROR.to_owned()],
                ROLE_POWER_SHELF,
            ),
            (
                ComputeTrayManager::get_power_state(&backend, &compute)
                    .await
                    .expect("compute power states"),
                vec![CT_MAC_2, CT_MAC_1, CT_MAC_1, UNKNOWN_MAC],
                vec![
                    format!(
                        "RMS compute identity for BMC IP {CT_IP_2} has MAC {CT_MAC_2}, expected {CT_MAC_1}"
                    ),
                    RMS_IDENTITY_LOOKUP_ERROR.to_owned(),
                ],
                ROLE_COMPUTE,
            ),
        ];
        let calls = mock.batch_get_power_state_calls().await;
        assert_eq!(calls.len(), 3);
        for ((results, macs, errors, role), call) in observations.into_iter().zip(&calls) {
            assert_eq!(results.len(), macs.len());
            assert_eq!(
                results
                    .iter()
                    .map(|result| result.mac_address)
                    .collect::<Vec<_>>(),
                macs.iter()
                    .map(|mac| mac.parse::<MacAddress>().expect("management MAC"))
                    .collect::<Vec<_>>()
            );
            assert_eq!(results[0].power_state, Ok(Some(PowerState::On)));
            assert_eq!(results[1].power_state, Ok(Some(PowerState::Off)));
            for (result, error) in results[2..].iter().zip(errors) {
                assert_eq!(result.power_state, Err(error));
            }
            let nodes = &call.nodes.as_ref().expect("request nodes").nodes;
            assert_eq!(nodes.len(), 2);
            for node in nodes {
                assert_eq!(node.rack_id, rack_id.to_string());
                assert_descriptor_node(node, role);
                let endpoint = node.bmc_endpoint.as_ref().expect("management endpoint");
                let interface = endpoint.interface.as_ref().expect("management interface");
                let (_, mac, ip, username, password) = connections
                    .iter()
                    .find(|(node_id, _, _, _, _)| *node_id == node.node_id)
                    .expect("requested node identity");
                assert_eq!(interface.mac_address, *mac);
                assert_eq!(interface.ip_address, *ip);
                let Some(rms::credentials::Auth::UserPass(credentials)) = endpoint
                    .credentials
                    .as_ref()
                    .and_then(|credentials| credentials.auth.as_ref())
                else {
                    panic!("expected supplied username and password");
                };
                assert_eq!(credentials.username, *username);
                assert_eq!(credentials.password, *password);
            }
        }
        assert!(mock.batch_set_power_state_calls().await.is_empty());
    }

    #[carbide_macros::sqlx_test]
    async fn compute_power_read_resolves_expected_inventory(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, _, _) = make_backend(&pool).await;
        let rack_id = RackId::new("expected-compute-rack");
        let mut txn = pool
            .txn_begin()
            .await
            .expect("begin expected compute setup");
        seed_pre_ingestion_compute_tray(&mut txn, CT_MAC_1, &rack_id, false).await;
        txn.commit().await.expect("commit expected compute setup");
        let endpoint = make_ct_endpoint(CT_IP_1, CT_MAC_1);
        let node_id = endpoint.bmc_mac.to_string();
        mock.enqueue_batch_get_power_state(Ok(power_read_response(&[(&node_id, "ON")])))
            .await;
        let results = ComputeTrayManager::get_power_state(&backend, &[endpoint])
            .await
            .expect("expected compute read");
        assert_eq!(results[0].power_state, Ok(Some(PowerState::On)));
        let calls = mock.batch_get_power_state_calls().await;
        let node = &calls[0].nodes.as_ref().expect("request nodes").nodes[0];
        assert_eq!(node.node_id, node_id);
        assert_eq!(node.rack_id, rack_id.to_string());
        assert_descriptor_node(node, ROLE_COMPUTE);
        assert!(mock.batch_set_power_state_calls().await.is_empty());
    }

    /// Expected inventory must not let a passive read use another machine's
    /// BMC IP. An owner without a managed rack can still use its own expected
    /// rack identity when the requested MAC matches.
    #[carbide_macros::sqlx_test]
    async fn compute_power_read_rejects_ip_owner_without_rack(pool: sqlx::PgPool) {
        let (mock, backend, owner_rack_id, _, _, _, _) = make_backend(&pool).await;
        let expected_rack_id = RackId::new("expected-compute-rack");
        let mut txn = pool
            .txn_begin()
            .await
            .expect("begin conflicting owner setup");

        // The requested MAC has valid expected inventory, while a different
        // machine owns its supplied IP without belonging to any managed rack.
        seed_pre_ingestion_compute_tray(&mut txn, CT_MAC_1, &expected_rack_id, false).await;
        let owner_id = seed_machine(&mut txn, CT_MAC_2, CT_IP_1, "CT-002", &owner_rack_id).await;
        let update = sqlx::query("UPDATE machines SET rack_id = NULL WHERE id = $1")
            .bind(owner_id)
            .execute(&mut *txn)
            .await
            .expect("clear the current owner's rack");
        assert_eq!(update.rows_affected(), 1);
        txn.commit().await.expect("commit conflicting owner setup");

        let endpoint = make_ct_endpoint(CT_IP_1, CT_MAC_1);
        let results = ComputeTrayManager::get_power_state(&backend, &[endpoint])
            .await
            .expect("return the requested tray's read failure");

        // Keep the requested identity in exactly one result slot and stop
        // before sending the occupied endpoint to RMS.
        assert_eq!(
            results,
            [ComponentPowerStateResult {
                mac_address: CT_MAC_1.parse().expect("requested BMC MAC"),
                power_state: Err(format!(
                    "RMS compute identity for BMC IP {CT_IP_1} has MAC {CT_MAC_2}, expected {CT_MAC_1}"
                )),
            }]
        );
        assert!(mock.batch_get_power_state_calls().await.is_empty());

        // The same owner has expected rack inventory from `seed_machine`.
        // A matching MAC must retain that fallback instead of rejecting every
        // owner whose managed `rack_id` is absent.
        mock.enqueue_batch_get_power_state(Ok(power_read_response(&[(CT_MAC_2, "ON")])))
            .await;
        let endpoint = make_ct_endpoint(CT_IP_1, CT_MAC_2);
        let results = ComputeTrayManager::get_power_state(&backend, &[endpoint])
            .await
            .expect("read the matching owner's expected RMS identity");

        assert_eq!(
            results,
            [ComponentPowerStateResult {
                mac_address: CT_MAC_2.parse().expect("current owner's BMC MAC"),
                power_state: Ok(Some(PowerState::On)),
            }]
        );
        let calls = mock.batch_get_power_state_calls().await;
        assert_eq!(calls.len(), 1);
        let nodes = &calls[0].nodes.as_ref().expect("request nodes").nodes;
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node_id, CT_MAC_2);
        assert_eq!(nodes[0].rack_id, owner_rack_id.to_string());
        let interface = nodes[0]
            .bmc_endpoint
            .as_ref()
            .expect("BMC endpoint")
            .interface
            .as_ref()
            .expect("BMC interface");
        assert_eq!(interface.ip_address, CT_IP_1);
        assert_eq!(interface.mac_address, CT_MAC_2);
        assert!(mock.batch_set_power_state_calls().await.is_empty());
    }

    #[carbide_macros::sqlx_test]
    async fn shelf_power_read_resolves_expected_inventory(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, _, _) = make_backend(&pool).await;
        let rack_id = RackId::new("expected-shelf-rack");
        let mut txn = pool.txn_begin().await.expect("begin expected shelf setup");
        seed_pre_ingestion_power_shelf(&mut txn, UNKNOWN_MAC, &rack_id, false).await;
        txn.commit().await.expect("commit expected shelf setup");
        let endpoint = make_ps_endpoint(UNKNOWN_MAC);
        let node_id = endpoint.pmc_mac.to_string();
        mock.enqueue_batch_get_power_state(Ok(power_read_response(&[(&node_id, "ON")])))
            .await;
        let results = PowerShelfManager::get_power_state(&backend, &[endpoint])
            .await
            .expect("expected shelf read");
        assert_eq!(
            results,
            [ComponentPowerStateResult {
                mac_address: UNKNOWN_MAC.parse().expect("shelf PMC MAC"),
                power_state: Ok(Some(PowerState::On)),
            }]
        );
        let calls = mock.batch_get_power_state_calls().await;
        assert_eq!(calls.len(), 1);
        let nodes = &calls[0].nodes.as_ref().expect("request nodes").nodes;
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node_id, node_id);
        assert_eq!(nodes[0].rack_id, rack_id.to_string());
        assert_descriptor_node(&nodes[0], ROLE_POWER_SHELF);
        assert!(mock.batch_set_power_state_calls().await.is_empty());
    }

    #[test]
    fn rms_power_response_integrity_is_per_node() {
        use rms::ReturnCode::{Failure, Success};

        let failed = rms::NodeOperationResult {
            node_id: "node-1".to_owned(),
            status: rms::ReturnCode::Failure as i32,
            error_message: "unavailable".to_owned(),
        };
        let succeeded = rms::NodeOperationResult {
            status: rms::ReturnCode::Success as i32,
            error_message: String::new(),
            ..failed.clone()
        };
        check_cases([
            (
                "missing envelope",
                vec![("node-1", "ON")],
                None,
                (Failure, ""),
                FailsWith("missing RMS power response envelope".to_owned()),
            ),
            (
                "aggregate failure preserves evidence",
                vec![("node-1", "ON")],
                Some(vec![]),
                (Failure, "another node failed"),
                Yields(Some(PowerState::On)),
            ),
            (
                "failed peer preserves evidence",
                vec![("node-1", "ON")],
                Some(vec![rms::NodeOperationResult {
                    node_id: "peer".to_owned(),
                    ..failed.clone()
                }]),
                (Success, ""),
                Yields(Some(PowerState::On)),
            ),
            (
                "node failure",
                vec![],
                Some(vec![failed.clone()]),
                (Failure, "rack unavailable"),
                FailsWith("RMS power read failed for node node-1: status 2: unavailable".to_owned()),
            ),
            (
                "node failure preserves batch message when node detail is absent",
                vec![],
                Some(vec![rms::NodeOperationResult {
                    error_message: String::new(),
                    ..failed.clone()
                }]),
                (Failure, "rack unavailable"),
                FailsWith("RMS power read failed for node node-1: status 2: rack unavailable".to_owned()),
            ),
            (
                "status-only node failure",
                vec![],
                Some(vec![rms::NodeOperationResult {
                    error_message: String::new(),
                    ..failed.clone()
                }]),
                (Failure, ""),
                FailsWith("RMS power read failed for node node-1: status 2".to_owned()),
            ),
            (
                "failure contradicts state",
                vec![("node-1", "ON")],
                Some(vec![failed.clone()]),
                (Failure, ""),
                FailsWith("conflicting RMS power state and failure for node node-1: status 2: unavailable".to_owned()),
            ),
            (
                "success with error text contradicts state",
                vec![("node-1", "ON")],
                Some(vec![rms::NodeOperationResult {
                    status: rms::ReturnCode::Success as i32,
                    ..failed.clone()
                }]),
                (Failure, ""),
                FailsWith("conflicting RMS power state and failure for node node-1: status 1: unavailable".to_owned()),
            ),
            (
                "duplicate states",
                vec![("node-1", "ON"), ("node-1", "ON")],
                Some(vec![]),
                (Failure, ""),
                FailsWith("duplicate RMS power states for node node-1".to_owned()),
            ),
            (
                "conflicting states",
                vec![("node-1", "ON"), ("node-1", "OFF")],
                Some(vec![]),
                (Failure, ""),
                FailsWith("duplicate RMS power states for node node-1".to_owned()),
            ),
            (
                "duplicate results",
                vec![("node-1", "ON")],
                Some(vec![succeeded.clone(), succeeded.clone()]),
                (Failure, ""),
                FailsWith("duplicate RMS operation results for node node-1".to_owned()),
            ),
            (
                "conflicting results",
                vec![("node-1", "ON")],
                Some(vec![succeeded.clone(), failed]),
                (Failure, ""),
                FailsWith("duplicate RMS operation results for node node-1".to_owned()),
            ),
            (
                "missing requested node",
                vec![("peer", "ON")],
                Some(vec![succeeded]),
                (Failure, ""),
                FailsWith("missing RMS power state for node node-1".to_owned()),
            ),
            (
                "failed envelope preserves human message",
                vec![],
                Some(vec![]),
                (Failure, "rack unavailable"),
                FailsWith("missing RMS power state for node node-1: rack unavailable".to_owned()),
            ),
        ].map(|(scenario, states, node_results, (status, message), expect)| {
            let mut response = power_read_response(&states);
            response.response = node_results.map(|node_results| rms::NodeBatchResponse {
                status: status as i32,
                message: message.to_owned(),
                stats: Some(rms::NodeOperationStats {
                    failed_nodes: 1,
                    ..Default::default()
                }),
                node_results,
                ..Default::default()
            });
            Case { scenario, input: response, expect }
        }), |response| rms_power_state_for_node(&response, "node-1"));
    }

    fn power_read_nodes(count: usize) -> Vec<rms::NodeInfo> {
        (0..count)
            .map(|index| rms::NodeInfo {
                node_id: format!("node-{index:03}"),
                rack_id: "rack-1".to_owned(),
                ..Default::default()
            })
            .collect()
    }

    async fn query_test_power_nodes(
        mock: &MockRmsApi,
        nodes: Vec<rms::NodeInfo>,
        deadline: Instant,
    ) -> Vec<ComponentPowerStateResult> {
        let macs = vec![PS_MAC_1.parse().expect("management MAC"); nodes.len()];
        query_rms_power_states(
            &carbide_instrument::Instrumentation::noop(),
            mock,
            &macs,
            async { Ok(nodes.into_iter().map(Ok).collect()) },
            deadline,
        )
        .await
    }

    #[tokio::test]
    async fn rms_power_reads_deduplicate_and_separate_rack_local_ids() {
        let mock = MockRmsApi::new();
        let first = power_read_nodes(1).remove(0);
        let second_rack = rms::NodeInfo {
            rack_id: "rack-2".to_owned(),
            ..first.clone()
        };
        let mut original = power_read_nodes(2).remove(1);
        original.bmc_endpoint = Some(rms::Endpoint {
            credentials: Some(credentials_to_rms(&Credentials::UsernamePassword {
                username: "admin".to_owned(),
                password: "password".to_owned(),
            })),
            ..Default::default()
        });
        let mut conflicting = original.clone();
        conflicting
            .bmc_endpoint
            .as_mut()
            .expect("BMC endpoint")
            .credentials = Some(credentials_to_rms(&Credentials::UsernamePassword {
            username: "admin".to_owned(),
            password: "different-password".to_owned(),
        }));
        mock.enqueue_batch_get_power_state(Ok(power_read_response(&[(&first.node_id, "ON")])))
            .await;
        mock.enqueue_batch_get_power_state(Ok(power_read_response(&[(&first.node_id, "OFF")])))
            .await;
        let nodes = vec![first.clone(), second_rack, first, original, conflicting];
        let macs = [PS_MAC_1, PS_MAC_2, SW_MAC_1, SW_MAC_2, CT_MAC_1]
            .map(|mac| mac.parse::<MacAddress>().expect("management MAC"));
        let results = query_rms_power_states(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            &macs,
            async { Ok(nodes.into_iter().map(Ok).collect()) },
            Instant::now() + RMS_POWER_READ_TIMEOUT,
        )
        .await;
        assert_eq!(
            results
                .iter()
                .map(|result| result.mac_address)
                .collect::<Vec<_>>(),
            macs
        );
        assert_eq!(results[0].power_state, Ok(Some(PowerState::On)));
        assert_eq!(results[1].power_state, Ok(Some(PowerState::Off)));
        assert_eq!(results[2].power_state, results[0].power_state);
        assert_eq!(
            results[3].power_state,
            Err("conflicting RMS request descriptors for rack rack-1 node node-001".to_owned())
        );
        assert_eq!(results[4].power_state, results[3].power_state);
        let calls = mock.batch_get_power_state_calls().await;
        assert_eq!(calls.len(), 2);
        for (call, rack) in calls.iter().zip(["rack-1", "rack-2"]) {
            let nodes = &call.nodes.as_ref().expect("request nodes").nodes;
            assert_eq!(nodes.len(), 1);
            assert_eq!(nodes[0].rack_id, rack);
        }
    }

    /// A failed chunk must preserve successful peers and report its failure
    /// without exposing credentials echoed in the RMS transport error.
    #[tokio::test]
    async fn rms_power_reads_bound_chunks_and_preserve_peers_after_transport_failure() {
        const PRIVATE_PAYLOAD: &str = "power-read-credential-must-not-be-reported";
        const TRANSPORT_ERROR: &str = "RMS power read RPC failed: Unavailable";

        let mock = MockRmsApi::new();
        let mut nodes = power_read_nodes(RMS_POWER_READ_BATCH_SIZE * 2 + 1);

        // Supply the fake secret to the failed chunk so the reply models RMS
        // echoing part of the request, rather than an unrelated log string.
        nodes[RMS_POWER_READ_BATCH_SIZE].bmc_endpoint = Some(rms::Endpoint {
            credentials: Some(credentials_to_rms(&Credentials::UsernamePassword {
                username: "admin".to_owned(),
                password: PRIVATE_PAYLOAD.to_owned(),
            })),
            ..Default::default()
        });
        for (index, chunk) in nodes.chunks(RMS_POWER_READ_BATCH_SIZE).enumerate() {
            let response = if index == 1 {
                Err(RackManagerError::ApiInvocationError(
                    tonic::Status::unavailable(format!("read failed: {PRIVATE_PAYLOAD}")),
                ))
            } else {
                let mut response = power_read_response(
                    &chunk
                        .iter()
                        .rev()
                        .map(|node| (node.node_id.as_str(), "ON"))
                        .collect::<Vec<_>>(),
                );
                if index == 0 {
                    let failed = response.node_power_states.pop().expect("first chunk state");
                    let batch = response.response.as_mut().expect("batch response");
                    batch.status = rms::ReturnCode::Failure as i32;
                    let result = batch
                        .node_results
                        .iter_mut()
                        .find(|result| result.node_id == failed.node_id)
                        .expect("failed node operation result");
                    result.status = rms::ReturnCode::Failure as i32;
                    result.error_message = "node unavailable".to_owned();
                }
                Ok(response)
            };
            mock.enqueue_batch_get_power_state(response).await;
        }

        let (results, logs) = capture_logs_async(query_test_power_nodes(
            &mock,
            nodes.clone(),
            Instant::now() + RMS_POWER_READ_TIMEOUT,
        ))
        .await;

        assert_eq!(results.len(), nodes.len());
        for (index, result) in results.iter().enumerate() {
            if let Err(error) = &result.power_state {
                assert!(!error.contains(PRIVATE_PAYLOAD));
            }
            if index == 0 {
                assert!(
                    result
                        .power_state
                        .as_ref()
                        .expect_err("failed node")
                        .contains("node unavailable")
                );
            } else if (RMS_POWER_READ_BATCH_SIZE..RMS_POWER_READ_BATCH_SIZE * 2).contains(&index) {
                assert_eq!(
                    result.power_state.as_ref().expect_err("failed chunk"),
                    TRANSPORT_ERROR,
                );
            } else {
                assert_eq!(result.power_state, Ok(Some(PowerState::On)));
            }
        }

        // RED must retain a useful warning while keeping the server's text
        // out of both the message and every structured field.
        assert!(logs.iter().all(|log| {
            !log.message.contains(PRIVATE_PAYLOAD)
                && log.fields.iter().all(|(name, value)| {
                    !name.contains(PRIVATE_PAYLOAD) && !value.contains(PRIVATE_PAYLOAD)
                })
        }));
        let failure_log = logs
            .iter()
            .find(|log| {
                log.message == "external call failed"
                    && log.field("operation") == Some("batch_get_power_state")
            })
            .expect("RED reports the transport failure");
        assert_eq!(failure_log.level, tracing::Level::WARN);
        assert_eq!(failure_log.field("backend"), Some("rms"));
        assert_eq!(failure_log.field("error"), Some(TRANSPORT_ERROR));

        let calls = mock.batch_get_power_state_calls().await;
        assert_eq!(calls.len(), 3);
        for (call, chunk) in calls.iter().zip(nodes.chunks(RMS_POWER_READ_BATCH_SIZE)) {
            assert_eq!(call.nodes.as_ref().expect("request nodes").nodes, chunk);
        }
    }

    /// TLS client errors may contain private connection details. Keep them out
    /// of per-device errors and logs while retaining a useful failure warning.
    #[tokio::test]
    async fn rms_power_reads_sanitize_tls_errors_in_results_and_logs() {
        const PRIVATE_PAYLOAD: &str = "power-read-tls-detail-must-not-be-reported";
        const TLS_ERROR: &str = "RMS power read TLS failed";

        let mock = MockRmsApi::new();
        let nodes = power_read_nodes(1);
        // TLS errors can contain private connection details before RMS replies.
        mock.enqueue_batch_get_power_state(Err(RackManagerError::TlsError(
            librms::RmsTlsClientError::Connection(PRIVATE_PAYLOAD.to_owned()),
        )))
        .await;

        let (results, logs) = capture_logs_async(query_test_power_nodes(
            &mock,
            nodes.clone(),
            Instant::now() + RMS_POWER_READ_TIMEOUT,
        ))
        .await;

        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].mac_address,
            PS_MAC_1.parse::<MacAddress>().expect("management MAC")
        );
        assert_eq!(results[0].power_state, Err(TLS_ERROR.to_owned()));

        // RED must report the failure, but none of the captured fields or
        // messages may include the original TLS client error.
        let failure_log = logs
            .iter()
            .find(|log| {
                log.message == "external call failed"
                    && log.field("operation") == Some("batch_get_power_state")
            })
            .expect("RED reports the TLS failure");
        assert_eq!(failure_log.level, tracing::Level::WARN);
        assert_eq!(failure_log.field("backend"), Some("rms"));
        assert_eq!(failure_log.field("error"), Some(TLS_ERROR));
        assert!(logs.iter().all(|log| {
            !log.message.contains(PRIVATE_PAYLOAD)
                && log.fields.iter().all(|(name, value)| {
                    !name.contains(PRIVATE_PAYLOAD) && !value.contains(PRIVATE_PAYLOAD)
                })
        }));

        let calls = mock.batch_get_power_state_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].nodes.as_ref().expect("request nodes").nodes, nodes);
    }

    #[tokio::test(start_paused = true)]
    async fn rms_power_read_deadline_includes_preparation() {
        tokio::time::timeout(RMS_POWER_READ_TIMEOUT * 2, async {
            let mock = MockRmsApi::new();
            let macs = [PS_MAC_1, PS_MAC_2].map(|mac| mac.parse().expect("management MAC"));
            let error = ComponentManagerError::Internal("identity query failed".to_owned());
            let expected_error = error.to_string();
            let results = query_rms_power_states(
                &carbide_instrument::Instrumentation::noop(),
                &mock,
                &macs,
                async { Err(error) },
                Instant::now() + RMS_POWER_READ_TIMEOUT,
            )
            .await;
            assert_eq!(
                results,
                macs.map(|mac_address| ComponentPowerStateResult {
                    mac_address,
                    power_state: Err(expected_error.clone()),
                })
            );
            assert!(mock.batch_get_power_state_calls().await.is_empty());
            let deadline = Instant::now() + RMS_POWER_READ_TIMEOUT;
            let results = query_rms_power_states(
                &carbide_instrument::Instrumentation::noop(),
                &mock,
                &macs,
                std::future::pending(),
                deadline,
            )
            .await;
            assert_eq!(Instant::now(), deadline);
            assert_eq!(
                results,
                macs.map(|mac_address| ComponentPowerStateResult {
                    mac_address,
                    power_state: Err(RMS_POWER_READ_TIMEOUT_ERROR.to_owned()),
                })
            );
            assert!(mock.batch_get_power_state_calls().await.is_empty());
        })
        .await
        .expect("preparation failure and deadline proof must finish within the watchdog");
    }

    #[carbide_macros::sqlx_test]
    async fn compute_power_read_deadline_bounds_identity_pool_wait(pool: sqlx::PgPool) {
        let limited_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(RMS_POWER_READ_TIMEOUT * 3)
            .connect_with(pool.connect_options().as_ref().clone())
            .await
            .expect("connect single-connection pool");
        let held_connection = limited_pool.acquire().await.expect("hold sole connection");
        let mock = Arc::new(MockRmsApi::new());
        let backend = RmsBackend::new(
            mock.clone(),
            Some(mock.clone()),
            limited_pool.clone(),
            Arc::new(rack_profile_config()),
            true,
            carbide_instrument::Instrumentation::noop(),
        );
        let endpoint = make_ct_endpoint(CT_IP_1, CT_MAC_1);

        // Complete actual database setup before pausing time. The getter must
        // bound pool acquisition as part of identity resolution.
        tokio::time::pause();
        let deadline = Instant::now() + RMS_POWER_READ_TIMEOUT;
        let response = tokio::time::timeout(
            RMS_POWER_READ_TIMEOUT * 2,
            ComputeTrayManager::get_power_state(&backend, &[endpoint]),
        )
        .await;
        let finished_at = Instant::now();
        tokio::time::resume();
        drop(held_connection);
        limited_pool.close().await;

        // Tokio rounds timer deadlines up to the next millisecond.
        assert!((deadline..=deadline + Duration::from_millis(1)).contains(&finished_at));
        let results = response
            .expect("public read must finish before watchdog")
            .expect("return per-device deadline result");
        assert_eq!(
            results,
            [ComponentPowerStateResult {
                mac_address: CT_MAC_1.parse().expect("compute BMC MAC"),
                power_state: Err(RMS_POWER_READ_TIMEOUT_ERROR.to_owned()),
            }]
        );
        assert!(mock.batch_get_power_state_calls().await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn rms_power_reads_stop_in_flight_and_later_chunks() {
        tokio::time::timeout(RMS_POWER_READ_TIMEOUT * 2, async {
        for cancel in [false, true] {
            let mock = MockRmsApi::new();
            let nodes = power_read_nodes(RMS_POWER_READ_BATCH_SIZE * 2 + 1);
            mock.enqueue_batch_get_power_state(Ok(power_read_response(
                &nodes[..RMS_POWER_READ_BATCH_SIZE]
                    .iter()
                    .map(|node| (node.node_id.as_str(), "ON"))
                    .collect::<Vec<_>>(),
            )))
            .await;
            let (first_entered, first_release) = mock.block_next_batch_get_power_state().await;
            let deadline = Instant::now() + RMS_POWER_READ_TIMEOUT;
            let macs = vec![PS_MAC_1.parse().expect("management MAC"); nodes.len()];
            let instrumentation = carbide_instrument::Instrumentation::noop();
            let mut read = Box::pin(query_rms_power_states(&instrumentation, &mock, &macs, async {
                tokio::time::sleep(RMS_POWER_READ_TIMEOUT / 4).await;
                Ok(nodes.into_iter().map(Ok).collect())
            }, deadline));
            tokio::select! {
                result = &mut read => panic!("read completed before first release: {result:?}"),
                entered = first_entered => entered.expect("first request arrived"),
            }
            let (second_entered, second_release) = mock.block_next_batch_get_power_state().await;
            tokio::time::advance(RMS_POWER_READ_TIMEOUT / 4).await;
            first_release.send(()).expect("release first request");
            tokio::select! {
                result = &mut read => panic!("read completed before second release: {result:?}"),
                entered = second_entered => entered.expect("second request arrived"),
            }
            if cancel {
                drop(read);
            } else {
                tokio::time::advance(RMS_POWER_READ_TIMEOUT / 2).await;
                let results = read.await;
                assert_eq!(Instant::now(), deadline);
                assert!(
                    results[..RMS_POWER_READ_BATCH_SIZE]
                        .iter()
                        .all(|result| result.power_state == Ok(Some(PowerState::On)))
                );
                assert!(results[RMS_POWER_READ_BATCH_SIZE..].iter().all(
                    |result| result.power_state == Err(RMS_POWER_READ_TIMEOUT_ERROR.to_owned())
                ));
            }
            assert!(second_release.is_closed(), "in-flight RPC must be dropped");
            assert_eq!(mock.batch_get_power_state_calls().await.len(), 2);
        }
        }).await.expect("power read timeout and cancellation proof must finish within the watchdog");
    }

    // ---- Test helpers ----

    fn make_ps_endpoint(mac: &str) -> PowerShelfEndpoint {
        use carbide_secrets::credentials::Credentials;
        PowerShelfEndpoint {
            pmc_ip: "10.0.0.1".parse().unwrap(),
            pmc_mac: mac.parse().unwrap(),
            pmc_vendor: PowerShelfVendor::Liteon,
            pmc_credentials: Credentials::UsernamePassword {
                username: "admin".into(),
                password: "pass".into(),
            },
        }
    }

    fn make_sw_endpoint(mac: &str) -> SwitchEndpoint {
        use carbide_secrets::credentials::Credentials;
        SwitchEndpoint {
            bmc_ip: "10.0.0.1".parse().unwrap(),
            bmc_mac: mac.parse().unwrap(),
            nvos_ip: "10.0.0.2".parse().unwrap(),
            nvos_mac: "11:22:33:44:55:66".parse().unwrap(),
            bmc_credentials: Credentials::UsernamePassword {
                username: "admin".to_string(),
                password: "pass".to_string(),
            },
            nvos_credentials: Credentials::UsernamePassword {
                username: "nvos-admin".to_string(),
                password: "nvos-pass".to_string(),
            },
            nvos_host_name: None,
        }
    }

    fn rack_profile_config() -> RackProfileConfig {
        RackProfileConfig {
            rack_profiles: [(
                TEST_RACK_PROFILE_ID.to_string(),
                RackProfile {
                    product_family: Some(RackProductFamily::Gb200),
                    rack_hardware_topology: Some(RackHardwareTopology::Gb200Nvl72r1C2g4Topology),
                    rack_capabilities: RackCapabilitiesSet {
                        compute: RackCapabilityCompute {
                            vendor: Some("NVIDIA".to_string()),
                            ..Default::default()
                        },
                        switch: RackCapabilitySwitch {
                            vendor: Some("NVIDIA".to_string()),
                            ..Default::default()
                        },
                        power_shelf: RackCapabilityPowerShelf {
                            vendor: Some("LiteOn".to_string()),
                            ..Default::default()
                        },
                    },
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
        }
    }

    #[test]
    fn validation_requires_product_family_and_enabled_role_vendors() {
        let mut arbitrary_values = test_rms_profile();
        arbitrary_values.product_family =
            Some(RackProductFamily::Other("test-product-family".to_string()));

        arbitrary_values.rack_capabilities.compute.vendor = Some("test-compute-vendor".to_string());
        arbitrary_values.rack_capabilities.switch.vendor = Some("test-switch-vendor".to_string());
        arbitrary_values.rack_capabilities.power_shelf.vendor =
            Some("test-power-shelf-vendor".to_string());

        let mut missing_vendor = arbitrary_values.clone();
        missing_vendor.rack_capabilities.power_shelf.vendor = None;

        let mut missing_product_family = arbitrary_values.clone();
        missing_product_family.product_family = None;

        let mut blank_product_family = arbitrary_values.clone();
        blank_product_family.product_family = Some(RackProductFamily::Other(" \t ".to_string()));

        value_scenarios!(run = |profile: RackProfile| {
            let profiles = RackProfileConfig {
                rack_profiles: [(TEST_RACK_PROFILE_ID.to_string(), profile)]
                    .into_iter()
                    .collect(),
            };

            validate_rms_backend_rack_profiles(&ComponentManagerConfig::default(), &profiles)
                .is_ok()
            };

            "descriptor validation" {
                arbitrary_values => true,
                missing_vendor => false,
                missing_product_family => false,
                blank_product_family => false,
            }
        );
    }

    /// Create a backend with a real DB pool seeded with test data.
    async fn make_backend(
        pool: &sqlx::PgPool,
    ) -> (
        Arc<MockRmsApi>,
        RmsBackend,
        RackId,
        PowerShelfId,
        PowerShelfId,
        SwitchId,
        SwitchId,
    ) {
        let (rack_id, ps1, ps2, sw1, sw2) = seed_test_data(pool).await;
        let mock = Arc::new(MockRmsApi::new());
        let backend = RmsBackend::new(
            mock.clone(),
            Some(mock.clone()),
            pool.clone(),
            Arc::new(rack_profile_config()),
            true,
            carbide_instrument::Instrumentation::noop(),
        );
        (mock, backend, rack_id, ps1, ps2, sw1, sw2)
    }

    async fn make_compute_tray_backend(
        pool: &sqlx::PgPool,
    ) -> (Arc<MockRmsApi>, RmsBackend, RackId, MachineId, MachineId) {
        let mut txn = pool.txn_begin().await.unwrap();
        let rack_id = RackId::new(uuid::Uuid::new_v4().to_string());
        let rack_profile_id = RackProfileId::new(TEST_RACK_PROFILE_ID);
        db::rack::create(
            &mut txn,
            &rack_id,
            Some(&rack_profile_id),
            &model::rack::RackConfig::default(),
            None,
        )
        .await
        .expect("failed to create rack");
        let ct1 = seed_machine(&mut txn, CT_MAC_1, CT_IP_1, "CT-001", &rack_id).await;
        let ct2 = seed_machine(&mut txn, CT_MAC_2, CT_IP_2, "CT-002", &rack_id).await;
        txn.commit().await.unwrap();

        let mock = Arc::new(MockRmsApi::new());
        let backend = RmsBackend::new(
            mock.clone(),
            Some(mock.clone()),
            pool.clone(),
            Arc::new(rack_profile_config()),
            true,
            carbide_instrument::Instrumentation::noop(),
        );
        (mock, backend, rack_id, ct1, ct2)
    }

    /// Seed a rack-scale compute tray that has an expected record and rack but
    /// no machine row, mirroring a device present before ingestion completes.
    /// When `create_rack_row` is false the rack profile is only discoverable
    /// through `expected_racks`, exercising that fallback.
    async fn seed_pre_ingestion_compute_tray(
        txn: &mut sqlx::PgConnection,
        mac: &str,
        rack_id: &RackId,
        create_rack_row: bool,
    ) {
        let rack_profile_id = RackProfileId::new(TEST_RACK_PROFILE_ID);
        db::expected_rack::create(
            &mut *txn,
            &model::expected_rack::ExpectedRack {
                rack_group_id: None,
                rack_id: rack_id.clone(),
                rack_profile_id: rack_profile_id.clone(),
                metadata: model::metadata::Metadata::default(),
            },
        )
        .await
        .expect("failed to create expected rack");

        if create_rack_row {
            db::rack::create(
                &mut *txn,
                rack_id,
                Some(&rack_profile_id),
                &model::rack::RackConfig::default(),
                None,
            )
            .await
            .expect("failed to create rack");
        }

        db::expected_machine::create(
            &mut *txn,
            model::expected_machine::ExpectedMachine {
                id: None,
                bmc_mac_address: mac.parse().unwrap(),
                data: model::expected_machine::ExpectedMachineData {
                    serial_number: "PRE-CT-001".to_owned(),
                    rack_id: Some(rack_id.clone()),
                    ..Default::default()
                },
            },
        )
        .await
        .expect("failed to create expected machine");
    }

    /// Seed a rack-scale power shelf that has an expected record and rack but no
    /// `power_shelves` row, mirroring a device present before ingestion
    /// completes. When `create_rack_row` is false the rack profile is only
    /// discoverable through `expected_racks`, exercising that fallback.
    async fn seed_pre_ingestion_power_shelf(
        txn: &mut sqlx::PgConnection,
        mac: &str,
        rack_id: &RackId,
        create_rack_row: bool,
    ) {
        let rack_profile_id = RackProfileId::new(TEST_RACK_PROFILE_ID);
        db::expected_rack::create(
            &mut *txn,
            &model::expected_rack::ExpectedRack {
                rack_group_id: None,
                rack_id: rack_id.clone(),
                rack_profile_id: rack_profile_id.clone(),
                metadata: model::metadata::Metadata::default(),
            },
        )
        .await
        .expect("failed to create expected rack");

        if create_rack_row {
            db::rack::create(
                &mut *txn,
                rack_id,
                Some(&rack_profile_id),
                &model::rack::RackConfig::default(),
                None,
            )
            .await
            .expect("failed to create rack");
        }

        db::expected_power_shelf::create(
            &mut *txn,
            model::expected_power_shelf::ExpectedPowerShelf {
                expected_power_shelf_id: None,
                bmc_mac_address: mac.parse().unwrap(),
                serial_number: "PRE-PS-001".to_owned(),
                bmc_username: "admin".to_owned(),
                bmc_password: "pass".to_owned(),
                bmc_ip_address: None,
                metadata: model::metadata::Metadata::default(),
                rack_id: Some(rack_id.clone()),
                bmc_retain_credentials: None,
            },
        )
        .await
        .expect("failed to create expected power shelf");
    }

    fn make_ct_endpoint(bmc_ip: &str, bmc_mac: &str) -> ComputeTrayEndpoint {
        use carbide_secrets::credentials::Credentials;
        ComputeTrayEndpoint {
            vendor: ComputeTrayVendor::Nvidia,
            bmc_ip: bmc_ip.parse().unwrap(),
            bmc_mac: bmc_mac.parse().unwrap(),
            bmc_credentials: Credentials::UsernamePassword {
                username: "admin".into(),
                password: "pass".into(),
            },
        }
    }

    fn firmware_update_options() -> FirmwareUpdateOptions {
        FirmwareUpdateOptions {
            access_token: Some("token".to_owned()),
            force_update: true,
        }
    }

    fn test_rms_identity() -> RmsIdentity {
        RmsIdentity {
            node_id: "node-1".to_string(),
            rack_id: "rack-1".to_string(),
            rack_profile_id: None,
        }
    }

    fn test_rms_profile() -> RackProfile {
        let mut profile = RackProfile {
            product_family: Some(RackProductFamily::Gb200),
            ..Default::default()
        };

        profile.rack_capabilities.compute.vendor = Some("NVIDIA".to_string());
        profile.rack_capabilities.switch.vendor = Some("NVIDIA".to_string());
        profile.rack_capabilities.power_shelf.vendor = Some("LiteOn".to_string());

        profile
    }

    fn component_filters_for(request: &rms::ApplyFirmwareObjectRequest) -> &[String] {
        let [filter] = request.node_descriptor_component_filters.as_slice() else {
            panic!("expected one descriptor component filter");
        };

        let descriptor = filter
            .node_descriptor
            .as_ref()
            .expect("filter node descriptor");

        let role = descriptor
            .attributes
            .get(KEY_ROLE)
            .expect("filter node role");

        let node_type = match role.as_str() {
            ROLE_COMPUTE => rms::NodeType::ComputeGb200Nvidia,
            ROLE_SWITCH => rms::NodeType::SwitchGb200Nvidia,
            ROLE_POWER_SHELF => rms::NodeType::PowershelfGb200Liteon,
            role => panic!("unexpected RMS node role {role}"),
        };

        let descriptor_components = filter
            .component_filter
            .as_ref()
            .expect("descriptor component filter")
            .components
            .as_slice();

        assert_eq!(
            request
                .component_filters
                .get(&(node_type as i32))
                .map(|filter| filter.components.as_slice()),
            Some(descriptor_components)
        );

        descriptor_components
    }

    fn assert_descriptor_node(node: &rms::NodeInfo, role: &str) {
        let node_type = match role {
            ROLE_COMPUTE => rms::NodeType::ComputeGb200Nvidia,
            ROLE_SWITCH => rms::NodeType::SwitchGb200Nvidia,
            ROLE_POWER_SHELF => rms::NodeType::PowershelfGb200Liteon,
            role => panic!("unexpected RMS node role {role}"),
        };

        assert_eq!(node.r#type, Some(node_type as i32));

        let descriptor = node.node_descriptor.as_ref().expect("node descriptor");

        assert_eq!(
            descriptor.attributes.get(KEY_ROLE).map(String::as_str),
            Some(role)
        );
    }

    #[test]
    fn direct_rms_power_shelf_node_info_uses_descriptor() {
        let endpoint = make_ps_endpoint(PS_MAC_1);
        let identity = test_rms_identity();
        let profile = test_rms_profile();

        let node_identity = power_shelf_node_identity_for_profile(&profile).unwrap();

        let resolved = ResolvedRmsNode {
            identity: &identity,
            node_identity,
        };

        let node = build_power_shelf_node_info(&endpoint, &resolved);

        assert_descriptor_node(&node, ROLE_POWER_SHELF);
    }

    #[test]
    fn direct_rms_switch_node_info_uses_descriptor() {
        let endpoint = make_sw_endpoint(SW_MAC_1);
        let identity = test_rms_identity();
        let profile = test_rms_profile();

        let node_identity = switch_node_identity_for_profile(&profile).unwrap();

        let resolved = ResolvedRmsNode {
            identity: &identity,
            node_identity,
        };

        let node = build_switch_node_info(&endpoint, &resolved, None);

        assert_descriptor_node(&node, ROLE_SWITCH);
    }

    #[test]
    fn password_rotation_node_info_excludes_bmc_credentials() {
        let endpoint = make_sw_endpoint(SW_MAC_1);
        let identity = test_rms_identity();
        let profile = test_rms_profile();

        let node_identity = switch_node_identity_for_profile(&profile).unwrap();

        let resolved = ResolvedRmsNode {
            identity: &identity,
            node_identity,
        };

        let node = build_switch_password_rotation_node_info(&endpoint, &resolved, None);

        assert!(node.bmc_endpoint.is_none());
        assert_descriptor_node(&node, ROLE_SWITCH);

        assert_eq!(
            node.host_endpoint
                .as_ref()
                .and_then(|endpoint| endpoint.credentials.as_ref())
                .and_then(|credentials| match credentials.auth.as_ref() {
                    Some(rms::credentials::Auth::UserPass(credentials)) =>
                        Some((credentials.username.as_str(), credentials.password.as_str(),)),
                    _ => None,
                }),
            Some(("nvos-admin", "nvos-pass"))
        );
    }

    #[test]
    fn direct_rms_firmware_object_json_request_preserves_explicit_access_tokens() {
        let identity = test_rms_identity();
        let profile = test_rms_profile();
        let node_identity = switch_node_identity_for_profile(&profile).unwrap();

        let resolved = ResolvedRmsNode {
            identity: &identity,
            node_identity,
        };

        for (access_token, expected) in [
            (None, RMS_NOAUTH_ACCESS_TOKEN),
            (Some(" \n"), " \n"),
            (Some(" opaque token\n"), " opaque token\n"),
        ] {
            let request = apply_firmware_object_request(
                rms::NodeInfo::default(),
                &resolved,
                r#"{"Id":"fw-json"}"#,
                &FirmwareUpdateOptions {
                    access_token: access_token.map(str::to_string),
                    force_update: false,
                },
                &[],
            )
            .unwrap();

            assert_eq!(request.access_token.as_deref(), Some(expected));
        }
    }

    #[carbide_macros::sqlx_test]
    async fn power_shelf_power_control_request_uses_descriptor(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;

        mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_ok(
            &ps1.to_string(),
        )))
        .await;
        let results = PowerShelfManager::power_control(
            &backend,
            &[make_ps_endpoint(PS_MAC_1)],
            PowerAction::On,
        )
        .await?;

        assert!(results[0].success);

        let calls = mock.batch_set_power_state_calls().await;

        let [call] = calls.as_slice() else {
            panic!("expected one BatchSetPowerState request");
        };

        let [node] = call.nodes.as_ref().expect("request nodes").nodes.as_slice() else {
            panic!("expected one node");
        };

        assert_descriptor_node(node, ROLE_POWER_SHELF);

        Ok(())
    }

    #[test]
    fn direct_rms_switch_system_image_request_defaults_empty_access_token_to_noauth() {
        let request = apply_switch_system_image_request(
            rms::NodeInfo::default(),
            &RmsIdentity {
                node_id: "node-1".to_string(),
                rack_id: "rack-1".to_string(),
                rack_profile_id: None,
            },
            r#"{"Id":"fw-json"}"#,
            &FirmwareUpdateOptions {
                access_token: Some(String::new()),
                force_update: false,
            },
        )
        .unwrap();

        assert_eq!(
            request.access_token.as_deref(),
            Some(carbide_rack::firmware_object::RMS_NOAUTH_ACCESS_TOKEN)
        );
    }

    // ---- PowerShelfManager tests ----

    #[carbide_macros::sqlx_test]
    async fn ps_power_control_success(pool: sqlx::PgPool) {
        let (mock, backend, rack_id, ps1, ps2, _, _) = make_backend(&pool).await;
        mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_ok(
            &ps1.to_string(),
        )))
        .await;
        mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_ok(
            &ps2.to_string(),
        )))
        .await;

        let eps = vec![make_ps_endpoint(PS_MAC_1), make_ps_endpoint(PS_MAC_2)];
        let results = PowerShelfManager::power_control(&backend, &eps, PowerAction::On)
            .await
            .unwrap();

        assert_eq!(results.len(), 2);
        assert!(results[0].success);
        assert!(results[1].success);

        let calls = mock.batch_set_power_state_calls().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].operation, rms::PowerOperation::On as i32);
        let dev0 = &calls[0].nodes.as_ref().unwrap().nodes[0];
        assert_eq!(dev0.node_id, ps1.to_string());
        assert_eq!(dev0.rack_id, rack_id.to_string());
        assert_descriptor_node(dev0, ROLE_POWER_SHELF);
        assert!(dev0.bmc_endpoint.is_some());
        assert!(dev0.host_endpoint.is_none());
        let dev1 = &calls[1].nodes.as_ref().unwrap().nodes[0];
        assert_eq!(dev1.node_id, ps2.to_string());
    }

    #[carbide_macros::sqlx_test]
    async fn ps_power_control_pre_ingestion_dispatches_via_expected_rack(pool: sqlx::PgPool) {
        // No power_shelves row and no live racks row: the RMS identity must
        // resolve entirely from the expected inventory, with the node id
        // synthesized from the PMC MAC. This is the default RMS backend path for
        // a pre-ingestion power shelf, which previously failed with an
        // identity-lookup error.
        let rack_id = RackId::new(uuid::Uuid::new_v4().to_string());
        let mut txn = pool.txn_begin().await.unwrap();
        seed_pre_ingestion_power_shelf(&mut txn, PS_MAC_1, &rack_id, false).await;
        txn.commit().await.unwrap();

        let mock = Arc::new(MockRmsApi::new());
        let backend = RmsBackend::new(
            mock.clone(),
            Some(mock.clone()),
            pool.clone(),
            Arc::new(rack_profile_config()),
            true,
            carbide_instrument::Instrumentation::noop(),
        );

        let pmc_mac: MacAddress = PS_MAC_1.parse().unwrap();
        // Row-less shelves use the PMC MAC directly as the RMS node id.
        let node_id = pmc_mac.to_string();
        mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_ok(&node_id)))
            .await;

        let eps = vec![make_ps_endpoint(PS_MAC_1)];
        let results = PowerShelfManager::power_control(&backend, &eps, PowerAction::On)
            .await
            .unwrap();

        assert!(results[0].success);

        let calls = mock.batch_set_power_state_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].operation, rms::PowerOperation::On as i32);
        let dev0 = &calls[0].nodes.as_ref().unwrap().nodes[0];
        assert_eq!(dev0.node_id, node_id);
        assert_eq!(dev0.rack_id, rack_id.to_string());
        assert_descriptor_node(dev0, ROLE_POWER_SHELF);
        assert!(dev0.bmc_endpoint.is_some());
    }

    #[carbide_macros::sqlx_test]
    async fn ps_power_control_partial_failure(pool: sqlx::PgPool) {
        let (mock, backend, _, ps1, ps2, _, _) = make_backend(&pool).await;
        mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_ok(
            &ps1.to_string(),
        )))
        .await;
        mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_fail(
            &ps2.to_string(),
            "rms reported failure",
        )))
        .await;

        let eps = vec![make_ps_endpoint(PS_MAC_1), make_ps_endpoint(PS_MAC_2)];
        let results = PowerShelfManager::power_control(&backend, &eps, PowerAction::On)
            .await
            .unwrap();

        assert!(results[0].success);
        assert!(!results[1].success);
        assert!(results[1].error.is_some());
    }

    #[carbide_macros::sqlx_test]
    async fn ps_power_control_transport_error(pool: sqlx::PgPool) {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;
        mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_ok(
            &ps1.to_string(),
        )))
        .await;
        mock.enqueue_batch_set_power_state(Err(librms::RackManagerError::ApiInvocationError(
            tonic::Status::unavailable("connection refused"),
        )))
        .await;

        let eps = vec![make_ps_endpoint(PS_MAC_1), make_ps_endpoint(PS_MAC_2)];
        let results = PowerShelfManager::power_control(&backend, &eps, PowerAction::On)
            .await
            .unwrap();

        assert!(results[0].success);
        assert!(!results[1].success);
        assert!(
            results[1]
                .error
                .as_ref()
                .unwrap()
                .contains("connection refused")
        );
    }

    #[carbide_macros::sqlx_test]
    async fn ps_power_control_unknown_mac(pool: sqlx::PgPool) {
        let (mock, backend, _, _, ps2, _, _) = make_backend(&pool).await;
        mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_ok(
            &ps2.to_string(),
        )))
        .await;

        let eps = vec![make_ps_endpoint(UNKNOWN_MAC), make_ps_endpoint(PS_MAC_2)];
        let results =
            PowerShelfManager::power_control(&backend, &eps, PowerAction::GracefulShutdown)
                .await
                .unwrap();

        assert!(!results[0].success);
        assert!(results[1].success);

        let calls = mock.batch_set_power_state_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].operation, rms::PowerOperation::Off as i32);
    }

    #[carbide_macros::sqlx_test]
    async fn ps_update_firmware_success(pool: sqlx::PgPool) {
        let (mock, backend, rack_id, ps1, _ps2, _, _) = make_backend(&pool).await;
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &ps1.to_string(),
            "job-aaa",
        )))
        .await;
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &_ps2.to_string(),
            "job-bbb",
        )))
        .await;

        let eps = vec![make_ps_endpoint(PS_MAC_1), make_ps_endpoint(PS_MAC_2)];
        let results = PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        assert!(results[0].success);
        assert!(results[1].success);

        let calls = mock.apply_firmware_object_calls().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].config_json, r#"{"Id":"fw-json"}"#);
        assert_eq!(calls[0].access_token.as_deref(), Some("token"));
        assert_eq!(calls[0].firmware_type, "prod");
        assert_eq!(calls[0].hardware_type, "any");
        assert!(calls[0].force_update);
        let filters = component_filters_for(&calls[0]);
        assert_eq!(filters, ["PowerShelfFW"]);
        let dev0 = &calls[0].nodes.as_ref().unwrap().nodes[0];
        assert_eq!(dev0.node_id, ps1.to_string());
        assert_eq!(dev0.rack_id, rack_id.to_string());
        assert_descriptor_node(dev0, ROLE_POWER_SHELF);
        assert!(dev0.bmc_endpoint.is_some());

        let jobs = backend.firmware_jobs.lock().unwrap();
        assert_eq!(
            jobs.get(&PS_MAC_1.parse::<MacAddress>().unwrap()),
            Some(&vec![RmsTrackedFirmwareJob::FirmwareObject(
                "job-aaa".to_string()
            )])
        );
        assert_eq!(
            jobs.get(&PS_MAC_2.parse::<MacAddress>().unwrap()),
            Some(&vec![RmsTrackedFirmwareJob::FirmwareObject(
                "job-bbb".to_string()
            )])
        );
    }

    #[carbide_macros::sqlx_test]
    async fn ps_update_firmware_multiple_components(pool: sqlx::PgPool) {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &ps1.to_string(),
            "job-1",
        )))
        .await;

        let eps = vec![make_ps_endpoint(PS_MAC_1)];
        let results = PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc, PowerShelfComponent::Psu],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        assert!(results[0].success);

        let calls = mock.apply_firmware_object_calls().await;
        let filters = component_filters_for(&calls[0]);
        assert_eq!(filters, ["PowerShelfFW"]);
    }

    #[carbide_macros::sqlx_test]
    async fn ps_update_firmware_failure(pool: sqlx::PgPool) {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_fail(
            &ps1.to_string(),
            "bad firmware file",
        )))
        .await;

        let eps = vec![make_ps_endpoint(PS_MAC_1)];
        let results = PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        assert!(!results[0].success);
        assert_eq!(results[0].error.as_deref(), Some("bad firmware file"));
    }

    #[carbide_macros::sqlx_test]
    async fn ps_update_firmware_failure_clears_tracked_job(pool: sqlx::PgPool) {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;
        let eps = vec![make_ps_endpoint(PS_MAC_1)];

        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &ps1.to_string(),
            "job-old",
        )))
        .await;
        PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_fail(
            &ps1.to_string(),
            "bad firmware file",
        )))
        .await;
        PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        let jobs = backend.firmware_jobs.lock().unwrap();
        assert!(!jobs.contains_key(&PS_MAC_1.parse::<MacAddress>().unwrap()));
    }

    #[carbide_macros::sqlx_test]
    async fn ps_firmware_status_after_failed_resubmit_and_restart_reports_no_job(
        pool: sqlx::PgPool,
    ) {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;
        let eps = vec![make_ps_endpoint(PS_MAC_1)];

        // A successful update persists job-a to the DB.
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &ps1.to_string(),
            "job-a",
        )))
        .await;
        PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        // A later submission fails and produces no durable job.
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_fail(
            &ps1.to_string(),
            "bad firmware file",
        )))
        .await;
        PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        // The failed submission must clear the persisted job, not just the
        // in-memory entry, so a restart cannot resurrect it.
        assert_eq!(
            db::direct_dispatch_rms_job::get(
                &pool,
                PS_MAC_1.parse::<MacAddress>().unwrap(),
                RmsJobKind::FirmwareObject,
            )
            .await
            .unwrap(),
            None
        );

        // Simulate a nico-api restart: the in-memory map is empty, so status
        // falls back to the DB. With the persisted job cleared, the shelf
        // reports no tracked job rather than stale job-a's state, and no status
        // query is issued for it.
        backend.firmware_jobs.lock().unwrap().clear();

        let statuses = PowerShelfManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert_eq!(statuses[0].state, FirmwareState::Unknown);
        assert!(
            statuses[0]
                .error
                .as_ref()
                .unwrap()
                .contains("no firmware job")
        );

        assert!(mock.get_job_status_calls().await.is_empty());
    }

    #[carbide_macros::sqlx_test]
    async fn ps_firmware_status_running(pool: sqlx::PgPool) {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;

        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &ps1.to_string(),
            "job-xyz",
        )))
        .await;
        let eps = vec![make_ps_endpoint(PS_MAC_1)];
        PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        mock.enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
            "job-xyz",
            rms::JobExecutionState::Running,
        )))
        .await;

        let statuses = PowerShelfManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert_eq!(statuses[0].state, FirmwareState::InProgress);
        assert!(statuses[0].error.is_none());

        let calls = mock.get_job_status_calls().await;
        assert_eq!(calls[0].job_id, "job-xyz");
    }

    #[carbide_macros::sqlx_test]
    async fn ps_firmware_status_no_job(pool: sqlx::PgPool) {
        let (_mock, backend, _, _, _, _, _) = make_backend(&pool).await;

        let eps = vec![make_ps_endpoint(PS_MAC_1)];
        let statuses = PowerShelfManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert_eq!(statuses[0].state, FirmwareState::Unknown);
        assert!(
            statuses[0]
                .error
                .as_ref()
                .unwrap()
                .contains("no firmware job")
        );
    }

    #[carbide_macros::sqlx_test]
    async fn ps_update_firmware_persists_job_id_to_db(pool: sqlx::PgPool) {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &ps1.to_string(),
            "job-persist",
        )))
        .await;

        let eps = vec![make_ps_endpoint(PS_MAC_1)];
        PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        // The job id is persisted under the PMC MAC so a restart can recover it.
        assert_eq!(
            db::direct_dispatch_rms_job::get(
                &pool,
                PS_MAC_1.parse::<MacAddress>().unwrap(),
                RmsJobKind::FirmwareObject,
            )
            .await
            .unwrap(),
            Some("job-persist".to_string())
        );
    }

    #[carbide_macros::sqlx_test]
    async fn ps_firmware_status_falls_back_to_db_after_restart(pool: sqlx::PgPool) {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &ps1.to_string(),
            "job-reload",
        )))
        .await;

        let eps = vec![make_ps_endpoint(PS_MAC_1)];
        PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        // Simulate a nico-api restart: the in-memory job map is empty, but the
        // DB row written by update_firmware survives.
        backend.firmware_jobs.lock().unwrap().clear();

        mock.enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
            "job-reload",
            rms::JobExecutionState::Running,
        )))
        .await;

        let statuses = PowerShelfManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        // Status recovers the persisted job id from the DB and reports the real
        // backend state instead of a permanent Unknown.
        assert_eq!(statuses[0].state, FirmwareState::InProgress);
        assert!(statuses[0].error.is_none());
        let calls = mock.get_job_status_calls().await;
        assert_eq!(calls[0].job_id, "job-reload");
    }

    #[carbide_macros::sqlx_test]
    async fn ps_firmware_status_completed(pool: sqlx::PgPool) {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;

        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &ps1.to_string(),
            "job-done",
        )))
        .await;
        let eps = vec![make_ps_endpoint(PS_MAC_1)];
        PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        mock.enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
            "job-done",
            rms::JobExecutionState::Completed,
        )))
        .await;

        let statuses = PowerShelfManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();
        assert_eq!(statuses[0].state, FirmwareState::Completed);
    }

    #[carbide_macros::sqlx_test]
    async fn ps_firmware_status_failed(pool: sqlx::PgPool) {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;

        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &ps1.to_string(),
            "job-fail",
        )))
        .await;
        let eps = vec![make_ps_endpoint(PS_MAC_1)];
        PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        mock.enqueue_get_job_status(Ok(rms::GetJobStatusResponse {
            job_states: vec![rms::JobStatus {
                job_id: "job-fail".into(),
                execution_state: rms::JobExecutionState::Failed as i32,
                error_message: "checksum mismatch".into(),
                ..Default::default()
            }],
        }))
        .await;

        let statuses = PowerShelfManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();
        assert_eq!(statuses[0].state, FirmwareState::Failed);
        assert_eq!(statuses[0].error.as_deref(), Some("checksum mismatch"));
    }

    #[carbide_macros::sqlx_test]
    async fn ps_firmware_status_non_success_without_error_has_diagnostic(pool: sqlx::PgPool) {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;

        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &ps1.to_string(),
            "job-status-error",
        )))
        .await;
        let eps = vec![make_ps_endpoint(PS_MAC_1)];
        PowerShelfManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[PowerShelfComponent::Pmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        mock.enqueue_get_job_status(Err(
            tonic::Status::not_found("firmware job not found").into()
        ))
        .await;

        let statuses = PowerShelfManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();
        assert_eq!(statuses[0].state, FirmwareState::Unknown);
        assert!(
            statuses[0]
                .error
                .as_deref()
                .unwrap()
                .contains("job-status-error")
        );
    }

    #[carbide_macros::sqlx_test]
    async fn ps_list_firmware_success(pool: sqlx::PgPool) {
        let (mock, backend, rack_id, ps1, _, _, _) = make_backend(&pool).await;

        mock.enqueue_batch_get_firmware_inventory(Ok(rms::BatchGetFirmwareInventoryResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                ..Default::default()
            }),
            nodes: vec![rms::NodeFirmwareInventory {
                node_id: ps1.to_string(),
                firmware_list: vec![
                    rms::FirmwareInventoryInfo {
                        name: "PMC".into(),
                        version: "1.2.3".into(),
                        ..Default::default()
                    },
                    rms::FirmwareInventoryInfo {
                        name: "PSU".into(),
                        version: "4.5.6".into(),
                        ..Default::default()
                    },
                ],
            }],
        }))
        .await;

        let eps = vec![make_ps_endpoint(PS_MAC_1)];

        let results = backend.list_firmware(&eps).await.unwrap();

        assert_eq!(results[0].versions, vec!["1.2.3", "4.5.6"]);
        assert!(results[0].error.is_none());

        let calls = mock.batch_get_firmware_inventory_calls().await;

        let [call] = calls.as_slice() else {
            panic!("expected one batch firmware inventory call");
        };

        let nodes = call.nodes.as_ref().expect("request nodes");

        let [node] = nodes.nodes.as_slice() else {
            panic!("expected one power shelf node");
        };

        assert_eq!(node.node_id, ps1.to_string());
        assert_eq!(node.rack_id, rack_id.to_string());
        assert_descriptor_node(node, ROLE_POWER_SHELF);
        assert!(node.host_endpoint.is_none());

        let bmc = node.bmc_endpoint.as_ref().expect("BMC endpoint");
        let interface = bmc.interface.as_ref().expect("BMC interface");

        assert_eq!(interface.ip_address, "10.0.0.1");
        assert_eq!(interface.mac_address, PS_MAC_1);
        assert_eq!(bmc.port, 443);

        assert!(matches!(
            bmc.credentials.as_ref().and_then(|credentials| credentials.auth.as_ref()),
            Some(rms::credentials::Auth::UserPass(credentials))
                if credentials.username == "admin" && credentials.password == "pass"
        ));
    }

    #[carbide_macros::sqlx_test]
    async fn ps_list_firmware_batch_failures(pool: sqlx::PgPool) {
        let (mock, backend, _, ps1, _, _, _) = make_backend(&pool).await;
        let node_id = ps1.to_string();

        let cases = [
            (
                "node failure text is sanitized",
                rms::BatchGetFirmwareInventoryResponse {
                    response: Some(rms::NodeBatchResponse {
                        status: rms::ReturnCode::Failure as i32,
                        message: "query failed: password=pass".into(),
                        node_results: vec![rms::NodeOperationResult {
                            node_id: node_id.clone(),
                            status: rms::ReturnCode::Failure as i32,
                            error_message: "BMC unavailable: password=pass".into(),
                        }],
                        ..Default::default()
                    }),
                    nodes: vec![],
                },
                "RMS firmware inventory query failed",
            ),
            (
                "batch failure text is sanitized",
                rms::BatchGetFirmwareInventoryResponse {
                    response: Some(rms::NodeBatchResponse {
                        status: rms::ReturnCode::Failure as i32,
                        message: "query failed: password=pass".into(),
                        ..Default::default()
                    }),
                    nodes: vec![],
                },
                "RMS firmware inventory query failed",
            ),
            (
                "missing summary is a failure",
                rms::BatchGetFirmwareInventoryResponse::default(),
                "RMS firmware inventory query failed",
            ),
            (
                "success requires inventory for the requested node",
                rms::BatchGetFirmwareInventoryResponse {
                    response: Some(rms::NodeBatchResponse {
                        status: rms::ReturnCode::Success as i32,
                        ..Default::default()
                    }),
                    nodes: vec![rms::NodeFirmwareInventory {
                        node_id: "another-node".into(),
                        firmware_list: vec![],
                    }],
                },
                "RMS returned no firmware inventory for power shelf",
            ),
            (
                "duplicate inventories for the requested node are rejected",
                rms::BatchGetFirmwareInventoryResponse {
                    response: Some(rms::NodeBatchResponse {
                        status: rms::ReturnCode::Success as i32,
                        ..Default::default()
                    }),
                    nodes: ["1.2.3", "9.9.9"]
                        .into_iter()
                        .map(|version| rms::NodeFirmwareInventory {
                            node_id: node_id.clone(),
                            firmware_list: vec![rms::FirmwareInventoryInfo {
                                name: "PMC".into(),
                                version: version.into(),
                                ..Default::default()
                            }],
                        })
                        .collect(),
                },
                "RMS returned duplicate firmware inventories for power shelf",
            ),
        ];

        let eps = vec![make_ps_endpoint(PS_MAC_1)];

        for (scenario, response, expected_error) in cases {
            mock.enqueue_batch_get_firmware_inventory(Ok(response))
                .await;

            let (results, logs) = capture_logs_async(backend.list_firmware(&eps)).await;
            let results = results.unwrap();

            assert!(results[0].versions.is_empty(), "{scenario}");

            assert_eq!(
                results[0].error.as_deref(),
                Some(expected_error),
                "{scenario}"
            );

            assert!(
                logs.iter().all(|log| {
                    !log.message.contains("password=pass")
                        && log
                            .fields
                            .iter()
                            .all(|(_, value)| !value.contains("password=pass"))
                }),
                "{scenario}"
            );
        }
    }

    #[carbide_macros::sqlx_test]
    async fn ps_list_firmware_transport_error(pool: sqlx::PgPool) {
        let (mock, backend, _, _, ps2, _, _) = make_backend(&pool).await;

        mock.enqueue_batch_get_firmware_inventory(Err(
            librms::RackManagerError::ApiInvocationError(tonic::Status::unavailable(
                "BMC unavailable: password=pass",
            )),
        ))
        .await;

        mock.enqueue_batch_get_firmware_inventory(Ok(rms::BatchGetFirmwareInventoryResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                ..Default::default()
            }),
            nodes: vec![rms::NodeFirmwareInventory {
                node_id: ps2.to_string(),
                firmware_list: vec![],
            }],
        }))
        .await;

        let eps = vec![make_ps_endpoint(PS_MAC_1), make_ps_endpoint(PS_MAC_2)];

        let (results, logs) = capture_logs_async(backend.list_firmware(&eps)).await;
        let results = results.unwrap();

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].pmc_mac, eps[0].pmc_mac);
        assert!(results[0].versions.is_empty());

        assert_eq!(
            results[0].error.as_deref(),
            Some("firmware inventory read failed")
        );

        assert_eq!(results[1].pmc_mac, eps[1].pmc_mac);
        assert!(results[1].versions.is_empty());
        assert!(results[1].error.is_none());

        let failure_log = logs
            .iter()
            .find(|log| {
                log.message == "external call failed"
                    && log.field("operation") == Some("batch_get_firmware_inventory")
            })
            .expect("RED reports the transport failure");

        assert_eq!(
            failure_log.field("error"),
            Some("firmware inventory read failed")
        );

        assert!(logs.iter().all(|log| {
            !log.message.contains("password=pass")
                && log
                    .fields
                    .iter()
                    .all(|(_, value)| !value.contains("password=pass"))
        }));
    }

    #[carbide_macros::sqlx_test]
    async fn ps_list_firmware_pre_ingestion_uses_expected_rack_profile(pool: sqlx::PgPool) {
        let rack_id = RackId::new(uuid::Uuid::new_v4().to_string());
        let mut txn = pool.txn_begin().await.unwrap();

        seed_pre_ingestion_power_shelf(&mut txn, PS_MAC_1, &rack_id, false).await;
        txn.commit().await.unwrap();

        let mock = Arc::new(MockRmsApi::new());

        let backend = RmsBackend::new(
            mock.clone(),
            Some(mock.clone()),
            pool,
            Arc::new(rack_profile_config()),
            true,
            carbide_instrument::Instrumentation::noop(),
        );

        mock.enqueue_batch_get_firmware_inventory(Ok(rms::BatchGetFirmwareInventoryResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                ..Default::default()
            }),
            nodes: vec![rms::NodeFirmwareInventory {
                node_id: PS_MAC_1.to_owned(),
                firmware_list: vec![],
            }],
        }))
        .await;

        let results = backend
            .list_firmware(&[make_ps_endpoint(PS_MAC_1)])
            .await
            .unwrap();

        assert_eq!(results.len(), 1);
        assert!(results[0].error.is_none());

        let calls = mock.batch_get_firmware_inventory_calls().await;
        let node = &calls[0].nodes.as_ref().unwrap().nodes[0];

        assert_eq!(node.node_id, PS_MAC_1);
        assert_eq!(node.rack_id, rack_id.to_string());
        assert_descriptor_node(node, ROLE_POWER_SHELF);
    }

    #[carbide_macros::sqlx_test]
    async fn ps_list_firmware_unknown_mac(pool: sqlx::PgPool) {
        let (_mock, backend, _, _, _, _, _) = make_backend(&pool).await;

        let eps = vec![make_ps_endpoint(UNKNOWN_MAC)];
        let results = backend.list_firmware(&eps).await.unwrap();

        assert!(results[0].versions.is_empty());
        assert!(results[0].error.is_some());
    }

    // ---- NvSwitchManager tests ----

    #[tokio::test]
    async fn sw_factory_reset_job_status_includes_children_and_returns_domain_status() {
        let mock = MockRmsApi::new();

        let response = rms::GetJobStatusResponse {
            job_states: vec![rms::JobStatus {
                job_id: "factory-reset-job-1".to_string(),
                child_job_ids: vec!["factory-reset-child-1".to_string()],
                execution_state: rms::JobExecutionState::Running as i32,
                ..Default::default()
            }],
        };

        mock.enqueue_get_job_status(Ok(response)).await;

        let status = rms_get_switch_factory_reset_job_status(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            "factory-reset-job-1",
        )
        .await
        .expect("factory-reset job status should be readable");

        assert_eq!(status.state, SwitchFactoryResetState::Pending);
        assert!(status.error.is_none());

        let calls = mock.get_job_status_calls().await;

        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].job_id, "factory-reset-job-1");
        assert!(calls[0].include_child_job_states);
    }

    #[tokio::test]
    async fn sw_factory_reset_job_status_unobservable_states_preserve_unknown_outcome() {
        let cases = [
            tonic::Status::not_found("expired factory-reset-job-1"),
            tonic::Status::invalid_argument("factory-reset-job-1 is not observable"),
        ];

        for status in cases {
            let mock = MockRmsApi::new();

            mock.enqueue_get_job_status(Err(RackManagerError::ApiInvocationError(status)))
                .await;

            let error = rms_get_switch_factory_reset_job_status(
                &carbide_instrument::Instrumentation::noop(),
                &mock,
                "factory-reset-job-1",
            )
            .await
            .unwrap_err();

            assert!(matches!(
                error,
                ComponentManagerError::OperationOutcomeUnknown(_)
            ));

            assert!(
                mock.batch_reset_switch_factory_default_calls()
                    .await
                    .is_empty()
            );
        }
    }

    #[carbide_macros::sqlx_test]
    async fn sw_batch_disable_switch_mtls_maps_endpoints_and_services(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, sw1, _) = make_backend(&pool).await;

        mock.enqueue_batch_disable_switch_mtls(Ok(rms::BatchDisableSwitchMtlsResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "disable-mtls-job-1".to_string(),
                ..Default::default()
            }),
        }))
        .await;

        let endpoint = make_sw_endpoint(SW_MAC_1);
        let services = [rms::SwitchService::NvueApi as i32];

        let job_id = NvSwitchManager::batch_disable_switch_mtls(
            &backend,
            std::slice::from_ref(&endpoint),
            &services,
        )
        .await
        .unwrap();

        assert_eq!(job_id, "disable-mtls-job-1");

        let calls = mock.batch_disable_switch_mtls_calls().await;

        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].services, services);

        let nodes = calls[0]
            .nodes
            .as_ref()
            .expect("the RMS request should include target nodes");

        assert_eq!(nodes.nodes.len(), 1);
        assert_eq!(nodes.nodes[0].node_id, sw1.to_string());
    }

    #[carbide_macros::sqlx_test]
    async fn sw_batch_disable_switch_mtls_db_failure_is_rejected_before_dispatch(
        pool: sqlx::PgPool,
    ) {
        let (mock, backend, _, _, _, _, _) = make_backend(&pool).await;
        pool.close().await;
        let endpoint = make_sw_endpoint(SW_MAC_1);

        let error = NvSwitchManager::batch_disable_switch_mtls(
            &backend,
            std::slice::from_ref(&endpoint),
            &[rms::SwitchService::NvueApi as i32],
        )
        .await
        .expect_err("a closed database must prevent RMS dispatch");

        assert!(matches!(
            error,
            ComponentManagerError::RejectedBeforeDispatch(_)
        ));

        assert!(mock.batch_disable_switch_mtls_calls().await.is_empty());
    }

    #[carbide_macros::sqlx_test]
    async fn sw_batch_disable_switch_mtls_rejects_empty_input_before_dispatch(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, _, _) = make_backend(&pool).await;
        let endpoint = make_sw_endpoint(SW_MAC_1);
        let services = [rms::SwitchService::NvueApi as i32];

        let cases: [(&str, &[SwitchEndpoint], &[i32]); 2] = [
            ("no endpoints", &[], &services),
            ("no services", std::slice::from_ref(&endpoint), &[]),
        ];

        for (scenario, endpoints, services) in cases {
            let error = NvSwitchManager::batch_disable_switch_mtls(&backend, endpoints, services)
                .await
                .expect_err(scenario);

            assert!(
                matches!(error, ComponentManagerError::RejectedBeforeDispatch(_)),
                "{scenario}: {error:?}"
            );
        }

        assert!(mock.batch_disable_switch_mtls_calls().await.is_empty());
    }

    #[tokio::test]
    async fn sw_batch_disable_switch_mtls_submission_failures_report_dispatch_certainty() {
        let no_job = |response| Ok(rms::BatchDisableSwitchMtlsResponse { response });

        let cases = [
            (
                "older RMS without the RPC accepted no work",
                Err(RackManagerError::ApiInvocationError(
                    tonic::Status::unimplemented("unknown method"),
                )),
                true,
            ),
            (
                "transport failure may follow dispatch",
                Err(RackManagerError::ApiInvocationError(
                    tonic::Status::unavailable("connection lost"),
                )),
                false,
            ),
            ("missing response", no_job(None), false),
            (
                "empty job ID",
                no_job(Some(rms::NodeBatchResponse::default())),
                false,
            ),
        ];

        for (scenario, response, expect_unsupported) in cases {
            let mock = MockRmsApi::new();
            mock.enqueue_batch_disable_switch_mtls(response).await;

            let error = rms_batch_disable_switch_mtls(
                &carbide_instrument::Instrumentation::noop(),
                &mock,
                vec![rms::NodeInfo::default()],
                &[rms::SwitchService::NvueApi as i32],
            )
            .await
            .expect_err(scenario);

            assert_eq!(
                matches!(error, ComponentManagerError::Unsupported(_)),
                expect_unsupported,
                "{scenario}"
            );

            assert_eq!(
                matches!(error, ComponentManagerError::OperationOutcomeUnknown(_)),
                !expect_unsupported,
                "{scenario}"
            );
        }
    }

    #[tokio::test]
    async fn sw_batch_disable_switch_mtls_submission_error_reports_full_status() {
        let mock = MockRmsApi::new();
        mock.enqueue_batch_disable_switch_mtls(Err(RackManagerError::ApiInvocationError(
            tonic::Status::unavailable("connection lost"),
        )))
        .await;

        let error = rms_batch_disable_switch_mtls(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            vec![rms::NodeInfo::default()],
            &[rms::SwitchService::NvueApi as i32],
        )
        .await
        .expect_err("submission failure");

        let ComponentManagerError::OperationOutcomeUnknown(message) = error else {
            panic!("expected OperationOutcomeUnknown, got {error:?}");
        };
        assert!(message.contains("currently unavailable"), "{message}");
        assert!(message.contains("connection lost"), "{message}");
    }

    #[tokio::test]
    async fn sw_batch_disable_switch_mtls_failed_batch_with_job_id_is_not_accepted() {
        let mock = MockRmsApi::new();

        mock.enqueue_batch_disable_switch_mtls(Ok(rms::BatchDisableSwitchMtlsResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Failure as i32,
                job_id: "disable-mtls-partial".to_string(),
                message: "one switch rejected".to_string(),
                ..Default::default()
            }),
        }))
        .await;

        let error = rms_batch_disable_switch_mtls(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            vec![rms::NodeInfo::default()],
            &[rms::SwitchService::NvueApi as i32],
        )
        .await
        .expect_err("a failed batch must not report an accepted job");

        assert!(
            matches!(
                &error,
                ComponentManagerError::OperationOutcomeUnknown(message)
                    if message.contains("one switch rejected")
                        && message.contains("disable-mtls-partial")
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn sw_mtls_disable_job_status_reports_failures_and_unobservable_jobs() {
        let mock = MockRmsApi::new();

        mock.enqueue_get_job_status(Ok(rms::GetJobStatusResponse {
            job_states: vec![
                rms::JobStatus {
                    job_id: "disable-mtls-job-1".to_string(),
                    child_job_ids: vec!["disable-child-1".to_string()],
                    execution_state: rms::JobExecutionState::Running as i32,
                    ..Default::default()
                },
                rms::JobStatus {
                    job_id: "disable-child-1".to_string(),
                    parent_job_id: Some("disable-mtls-job-1".to_string()),
                    execution_state: rms::JobExecutionState::Failed as i32,
                    error_message: "ssh login failed".to_string(),
                    node_id: Some("switch-1".to_string()),
                    ..Default::default()
                },
            ],
        }))
        .await;

        mock.enqueue_get_job_status(Err(RackManagerError::ApiInvocationError(
            tonic::Status::not_found("expired disable-mtls-job-1"),
        )))
        .await;

        let status = rms_get_switch_mtls_disable_job_status(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            "disable-mtls-job-1",
        )
        .await
        .expect("a failed child job is an observed terminal status");

        assert_eq!(status.state, SwitchMtlsDisableState::Failed);

        assert!(status.error.as_deref().is_some_and(|error| {
            error.contains("mTLS-disable")
                && error.contains("switch-1")
                && error.contains("ssh login failed")
        }));

        let error = rms_get_switch_mtls_disable_job_status(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            "disable-mtls-job-1",
        )
        .await
        .unwrap_err();

        assert!(matches!(
            error,
            ComponentManagerError::OperationOutcomeUnknown(message)
                if message.contains("disable outcome is unknown")
        ));
    }

    include!("rms/reset_tests.rs");

    #[carbide_macros::sqlx_test]
    async fn sw_batch_reset_switch_factory_default_preserves_parent_for_aggregate_polling(
        pool: sqlx::PgPool,
    ) {
        let (mock, backend, _, _, _, sw1, sw2) = make_backend(&pool).await;
        let manager = crate::component_manager::ComponentManager::new(
            Arc::new(backend),
            Arc::new(crate::mock::MockPowerShelfManager),
            Arc::new(crate::mock::MockComputeTrayManager),
            false,
            false,
            false,
        );
        let endpoints = [make_sw_endpoint(SW_MAC_1), make_sw_endpoint(SW_MAC_2)];
        let tls_server_domain = "switches.example.test";
        sqlx::query(
            "ALTER TABLE direct_dispatch_rms_jobs ADD CHECK (job_id <> 'unrecorded-reset')",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (scenario, response, targets, expected_parent) in [
            (
                "accepted reset",
                nvos_reset_batch_response("factory-reset-job-1", &[&sw1.to_string()], &[]),
                &endpoints[..1],
                Some("factory-reset-job-1"),
            ),
            (
                "all targets rejected despite a parent ID",
                nvos_reset_batch_response("factory-reset-job-1", &[], &[&sw1.to_string()]),
                &endpoints[..1],
                None,
            ),
            (
                "known parent survives tracking failure",
                nvos_reset_batch_response("unrecorded-reset", &[&sw1.to_string()], &[]),
                &endpoints[..1],
                Some("unrecorded-reset"),
            ),
            (
                "rejected first target does not hide accepted peer",
                nvos_reset_batch_response(
                    "partial-reset-job",
                    &[&sw2.to_string()],
                    &[&sw1.to_string()],
                ),
                &endpoints[..],
                Some("partial-reset-job"),
            ),
        ] {
            mock.enqueue_batch_reset_switch_factory_default(Ok(response))
                .await;
            let result = manager
                .batch_reset_switch_factory_default(targets, Some(tls_server_domain))
                .await;
            match expected_parent {
                Some(expected) => assert_eq!(result.unwrap(), expected, "{scenario}"),
                None => assert!(
                    matches!(
                        result,
                        Err(ComponentManagerError::RejectedBeforeDispatch(_))
                    ),
                    "{scenario}: {result:?}",
                ),
            }
        }

        let calls = mock.batch_reset_switch_factory_default_calls().await;

        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0].domain.as_deref(), Some(tls_server_domain));
        assert!(calls[0].allow_ssh_fallback);

        let nodes = calls[0]
            .nodes
            .as_ref()
            .expect("the RMS request should include target nodes");

        assert_eq!(nodes.nodes.len(), 1);
        assert_eq!(nodes.nodes[0].node_id, sw1.to_string());
    }

    #[tokio::test]
    async fn sw_batch_reset_switch_factory_default_requires_observable_admission() {
        let response = nvos_reset_batch_response("parent", &["node-1", "node-2"], &[]);
        let mut duplicate = response.clone();
        let batch = duplicate.response.as_mut().unwrap();
        batch.node_results.push(batch.node_results[0].clone());
        let mut missing_node = response.clone();
        missing_node.response.as_mut().unwrap().node_results.pop();
        let mut unknown_status = response;
        unknown_status.response.as_mut().unwrap().node_results[1].status = 999;
        carbide_test_support::check_cases_async(
            [
                (
                    "missing response",
                    rms::BatchResetSwitchFactoryDefaultResponse::default(),
                    None,
                    None,
                ),
                ("duplicate node ID", duplicate, None, None),
                (
                    "missing node preserves accepted peer",
                    missing_node,
                    Some(["accepted", "unknown"]),
                    Some("parent"),
                ),
                (
                    "unknown node status preserves accepted peer",
                    unknown_status,
                    Some(["accepted", "unknown"]),
                    Some("parent"),
                ),
                (
                    "missing parent preserves explicit rejection",
                    nvos_reset_batch_response(" \t", &["node-1"], &["node-2"]),
                    Some(["unknown", "rejected"]),
                    None,
                ),
            ]
            .into_iter()
            .map(|(scenario, input, outcomes, parent_job_id)| Case {
                scenario,
                input,
                expect: Yields((outcomes.map(Vec::from), parent_job_id.map(str::to_owned))),
            }),
            |response| async move {
                let mock = MockRmsApi::new();
                mock.enqueue_batch_reset_switch_factory_default(Ok(response))
                    .await;
                let switches =
                    [(SW_MAC_1, "node-1"), (SW_MAC_2, "node-2")].map(|(mac, node_id)| {
                        (
                            mac.parse::<MacAddress>().unwrap(),
                            rms::NodeInfo {
                                node_id: node_id.to_owned(),
                                ..Default::default()
                            },
                        )
                    });
                let result = rms_batch_reset_switch(
                    &carbide_instrument::Instrumentation::noop(),
                    &mock,
                    switches.into(),
                    RmsJobKind::SwitchNvosFactoryReset,
                    None,
                )
                .await;
                assert_eq!(
                    mock.batch_reset_switch_factory_default_calls().await.len(),
                    1
                );
                let responses = match result {
                    Ok(responses) => responses,
                    Err(ComponentManagerError::OperationOutcomeUnknown(_)) => {
                        return Ok((None, None));
                    }
                    Err(error) => return Err(format!("unexpected submission error: {error:?}")),
                };
                assert_eq!(responses.len(), 2);
                let parent_job_id = responses[0].parent_job_id.clone();
                assert!(
                    responses
                        .iter()
                        .all(|response| response.parent_job_id == parent_job_id)
                );
                let responses: HashMap<_, _> = responses
                    .into_iter()
                    .map(|response| (response.result.bmc_mac, response.result))
                    .collect();
                let outcomes = [SW_MAC_1, SW_MAC_2]
                    .into_iter()
                    .map(|mac| {
                        let result = &responses[&mac.parse::<MacAddress>().unwrap()];
                        match (&result.error, result.success) {
                            (None, true) => Ok("accepted"),
                            (Some(ComponentManagerError::RejectedBeforeDispatch(_)), false) => {
                                Ok("rejected")
                            }
                            (Some(ComponentManagerError::OperationOutcomeUnknown(_)), false) => {
                                Ok("unknown")
                            }
                            other => Err(format!("unexpected reset result: {other:?}")),
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((Some(outcomes), parent_job_id))
            },
        )
        .await;
    }

    #[tokio::test]
    async fn sw_batch_reset_switch_factory_default_preserves_ambiguous_transport_failure() {
        let mock = MockRmsApi::new();

        mock.enqueue_batch_reset_switch_factory_default(Err(RackManagerError::ApiInvocationError(
            tonic::Status::unavailable("connection lost"),
        )))
        .await;

        let error = rms_batch_reset_switch(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            vec![(SW_MAC_1.parse().unwrap(), rms::NodeInfo::default())],
            RmsJobKind::SwitchNvosFactoryReset,
            None,
        )
        .await
        .unwrap_err();

        assert!(matches!(
            error,
            ComponentManagerError::OperationOutcomeUnknown(_)
        ));
    }

    #[tokio::test]
    async fn sw_batch_reset_switch_factory_default_preserves_unproven_rejections() {
        let invalid_argument = MockRmsApi::new();
        invalid_argument
            .enqueue_batch_reset_switch_factory_default(Err(RackManagerError::ApiInvocationError(
                tonic::Status::invalid_argument("invalid target"),
            )))
            .await;

        let error = rms_batch_reset_switch(
            &carbide_instrument::Instrumentation::noop(),
            &invalid_argument,
            vec![(SW_MAC_1.parse().unwrap(), rms::NodeInfo::default())],
            RmsJobKind::SwitchNvosFactoryReset,
            None,
        )
        .await
        .unwrap_err();

        assert!(matches!(
            error,
            ComponentManagerError::OperationOutcomeUnknown(_)
        ));

        let unimplemented = MockRmsApi::new();
        unimplemented
            .enqueue_batch_reset_switch_factory_default(Err(RackManagerError::ApiInvocationError(
                tonic::Status::unimplemented("unsupported"),
            )))
            .await;

        let error = rms_batch_reset_switch(
            &carbide_instrument::Instrumentation::noop(),
            &unimplemented,
            vec![(SW_MAC_1.parse().unwrap(), rms::NodeInfo::default())],
            RmsJobKind::SwitchNvosFactoryReset,
            None,
        )
        .await
        .unwrap_err();

        assert!(matches!(error, ComponentManagerError::Unsupported(_)));
    }

    #[carbide_macros::sqlx_test]
    async fn sw_batch_reset_switch_factory_default_rejects_empty_targets_before_dispatch(
        pool: sqlx::PgPool,
    ) {
        let (mock, backend, _, _, _, _, _) = make_backend(&pool).await;

        let error = NvSwitchManager::batch_reset_switch_factory_default(&backend, &[], None)
            .await
            .unwrap_err();

        assert!(matches!(error, ComponentManagerError::InvalidArgument(_)));

        assert!(
            mock.batch_reset_switch_factory_default_calls()
                .await
                .is_empty()
        );
    }

    #[carbide_macros::sqlx_test]
    async fn sw_configure_switch_certificate_success(pool: sqlx::PgPool) {
        let (mock, backend, rack_id, _, _, sw1, _) = make_backend(&pool).await;
        mock.enqueue_configure_switch_certificate(Ok(MockRmsApi::configure_switch_certificate_ok(
            &sw1.to_string(),
            "cert-job-1",
        )))
        .await;

        let endpoint = make_sw_endpoint(SW_MAC_1);
        let job_id = NvSwitchManager::configure_switch_certificate(
            &backend,
            &endpoint,
            Some(rack_id.as_ref()),
            Some(&crate::config::switch_mtls_services_as_i32(
                &SwitchMtlsService::default_services(),
            )),
        )
        .await
        .unwrap();

        assert_eq!(job_id, "cert-job-1");

        let calls = mock.configure_switch_certificate_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].domain, Some(rack_id.to_string()));
        assert_eq!(
            calls[0].nodes.as_ref().unwrap().nodes[0].node_id,
            sw1.to_string()
        );
        assert_eq!(
            calls[0].services,
            crate::config::switch_mtls_services_as_i32(&SwitchMtlsService::default_services())
        );

        assert!(calls[0].test_hello);
    }

    #[carbide_macros::sqlx_test]
    async fn sw_batch_configure_switch_certificate_db_failure_is_rejected_before_dispatch(
        pool: sqlx::PgPool,
    ) {
        let (mock, backend, _, _, _, _, _) = make_backend(&pool).await;
        pool.close().await;
        let endpoint = make_sw_endpoint(SW_MAC_1);

        let endpoint = SwitchCertificateEndpoint {
            bmc_mac: endpoint.bmc_mac,
            nvos_ip: endpoint.nvos_ip,
            nvos_mac: endpoint.nvos_mac,
            nvos_credentials: endpoint.nvos_credentials,
            nvos_host_name: endpoint.nvos_host_name,
        };

        let error =
            NvSwitchManager::batch_configure_switch_certificate(&backend, &[endpoint], None, None)
                .await
                .expect_err("a closed database must prevent RMS dispatch");

        assert!(matches!(
            error,
            ComponentManagerError::RejectedBeforeDispatch(_)
        ));

        assert!(mock.configure_switch_certificate_calls().await.is_empty());
    }

    #[carbide_macros::sqlx_test]
    async fn sw_configure_switch_certificate_job_status_completed(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, _, _) = make_backend(&pool).await;
        mock.enqueue_get_configure_switch_certificate_job_status(Ok(
            MockRmsApi::configure_switch_certificate_job_status_ok("completed"),
        ))
        .await;

        let status =
            NvSwitchManager::get_configure_switch_certificate_job_status(&backend, "cert-job-1")
                .await
                .unwrap();

        assert_eq!(status.state, ConfigureSwitchCertificateState::Completed);
        assert!(status.error.is_none());

        let calls = mock
            .get_configure_switch_certificate_job_status_calls()
            .await;
        assert_eq!(calls[0].job_id, "cert-job-1");
    }

    #[carbide_macros::sqlx_test]
    async fn sw_password_rotation_submits_current_and_next_passwords(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, sw1, _) = make_backend(&pool).await;

        mock.enqueue_update_switch_system_password(Ok(rms::UpdateSwitchSystemPasswordResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "password-job-1".to_string(),
                ..Default::default()
            }),
        }))
        .await;

        let endpoint = make_sw_endpoint(SW_MAC_1);

        let started =
            NvSwitchManager::ensure_password_rotation(&backend, &endpoint, "next-password")
                .await
                .expect("password rotation should start");

        assert_eq!(started, "password-job-1");

        let calls = mock.update_switch_system_password_calls().await;

        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].username, "nvos-admin");
        assert_eq!(calls[0].password, "next-password");

        let node = &calls[0]
            .nodes
            .as_ref()
            .expect("password request should include its node")
            .nodes[0];

        assert_eq!(node.node_id, sw1.to_string());
        assert!(node.bmc_endpoint.is_none());

        assert_eq!(
            node.host_endpoint
                .as_ref()
                .and_then(|endpoint| endpoint.credentials.as_ref())
                .and_then(|credentials| match credentials.auth.as_ref() {
                    Some(rms::credentials::Auth::UserPass(credentials)) => {
                        Some(credentials.password.as_str())
                    }
                    _ => None,
                }),
            Some("nvos-pass"),
            "endpoint must retain the current password until RMS accepts the job"
        );

        // Expected inventory still has a valid rack, but it must not mask
        // missing rack metadata on the managed switch.
        let updated = sqlx::query("UPDATE switches SET rack_id = NULL WHERE id = $1")
            .bind(sw1)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(updated.rows_affected(), 1);
        let error = NvSwitchManager::ensure_password_rotation(&backend, &endpoint, "next-password")
            .await
            .expect_err("a managed switch without a rack must prevent RMS dispatch");
        assert!(matches!(
            error,
            ComponentManagerError::Internal(message) if message == RMS_IDENTITY_LOOKUP_ERROR
        ));
        assert_eq!(mock.update_switch_system_password_calls().await.len(), 1);
    }

    async fn make_pre_ingestion_switch_backend(
        pool: &sqlx::PgPool,
    ) -> (Arc<MockRmsApi>, RmsBackend, RackId, SwitchEndpoint) {
        let endpoint = make_sw_endpoint(SW_MAC_1);
        let rack_id = RackId::new(uuid::Uuid::new_v4().to_string());
        let mut txn = pool.txn_begin().await.unwrap();
        db::expected_rack::create(
            &mut txn,
            &model::expected_rack::ExpectedRack {
                rack_group_id: None,
                rack_id: rack_id.clone(),
                rack_profile_id: RackProfileId::new(TEST_RACK_PROFILE_ID),
                metadata: model::metadata::Metadata::default(),
            },
        )
        .await
        .unwrap();
        db::expected_switch::create(
            &mut txn,
            model::expected_switch::ExpectedSwitch {
                bmc_mac_address: endpoint.bmc_mac,
                rack_id: Some(rack_id.clone()),
                nvos_interfaces: vec![model::expected_switch::ExpectedNvosInterface {
                    mac_address: endpoint.nvos_mac,
                    is_primary: true,
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "WITH segment AS (
                INSERT INTO network_segments (name, version, network_segment_type)
                VALUES ('preingestion-password', 'V1-T0', 'admin') RETURNING id
             )
             INSERT INTO machine_interfaces
                (segment_id, mac_address, primary_interface, hostname)
             SELECT id, $1, false, 'preingestion-nvos' FROM segment",
        )
        .bind(endpoint.nvos_mac)
        .execute(&mut *txn)
        .await
        .unwrap();
        txn.commit().await.unwrap();

        // Neither a managed switch nor a live rack exists. Security operations
        // address the expected switch and its unassociated NVOS interface.
        let mock = Arc::new(MockRmsApi::new());
        let backend = RmsBackend::new(
            mock.clone(),
            Some(mock.clone()),
            pool.clone(),
            Arc::new(rack_profile_config()),
            true,
            carbide_instrument::Instrumentation::noop(),
        );
        (mock, backend, rack_id, endpoint)
    }

    #[carbide_macros::sqlx_test]
    async fn sw_pre_ingestion_certificate_rotation_dispatches_via_expected_rack(
        pool: sqlx::PgPool,
    ) {
        let (mock, backend, rack_id, endpoint) = make_pre_ingestion_switch_backend(&pool).await;
        let node_id = endpoint.bmc_mac.to_string();
        let services = [rms::SwitchService::NvueApi as i32];
        mock.enqueue_batch_disable_switch_mtls(Ok(rms::BatchDisableSwitchMtlsResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "disable-mtls-job".to_string(),
                ..Default::default()
            }),
        }))
        .await;
        mock.enqueue_configure_switch_certificate(Ok(MockRmsApi::configure_switch_certificate_ok(
            &node_id, "cert-job",
        )))
        .await;

        assert_eq!(
            NvSwitchManager::batch_disable_switch_mtls(
                &backend,
                std::slice::from_ref(&endpoint),
                &services,
            )
            .await
            .unwrap(),
            "disable-mtls-job"
        );
        assert_eq!(
            NvSwitchManager::configure_switch_certificate(
                &backend,
                &endpoint,
                None,
                Some(&services),
            )
            .await
            .unwrap(),
            "cert-job"
        );

        let disable_calls = mock.batch_disable_switch_mtls_calls().await;
        let certificate_calls = mock.configure_switch_certificate_calls().await;
        assert_eq!(disable_calls.len(), 1);
        assert_eq!(certificate_calls.len(), 1);
        for (operation, nodes, actual_services) in [
            (
                "disable mTLS",
                &disable_calls[0].nodes,
                &disable_calls[0].services,
            ),
            (
                "configure certificate",
                &certificate_calls[0].nodes,
                &certificate_calls[0].services,
            ),
        ] {
            assert_eq!(actual_services, &services, "{operation}");
            let nodes = &nodes.as_ref().unwrap().nodes;
            assert_eq!(nodes.len(), 1, "{operation}");
            let node = &nodes[0];
            assert_eq!(node.node_id, node_id, "{operation}");
            assert_eq!(node.rack_id, rack_id.to_string(), "{operation}");
            assert_descriptor_node(node, ROLE_SWITCH);
            let host = node.host_endpoint.as_ref().unwrap();
            let interface = host.interface.as_ref().unwrap();
            assert_eq!(
                interface.ip_address,
                endpoint.nvos_ip.to_string(),
                "{operation}"
            );
            assert_eq!(
                interface.host_name.as_deref(),
                Some("preingestion-nvos"),
                "{operation}"
            );
            assert_eq!(
                host.credentials,
                Some(credentials_to_rms(&endpoint.nvos_credentials)),
                "{operation}"
            );
        }

        // A managed switch without a rack can also use expected inventory.
        let mut txn = pool.txn_begin().await.unwrap();
        db::switch::create(
            &mut txn,
            &model::switch::NewSwitch {
                id: crate::test_support::test_switch_id("managed-without-rack"),
                config: model::switch::SwitchConfig {
                    name: "managed-without-rack".to_string(),
                    enable_nmxc: false,
                    fabric_manager_config: None,
                },
                bmc_mac_address: Some(endpoint.bmc_mac),
                metadata: None,
                rack_id: None,
                slot_number: None,
                tray_index: None,
            },
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();

        let identities =
            resolve_switch_certificate_identities(&pool, std::slice::from_ref(&endpoint.bmc_mac))
                .await
                .unwrap();
        let identity = identities.get(&endpoint.bmc_mac).unwrap();
        assert_eq!(identity.node_id, node_id);
        assert_eq!(identity.rack_id, rack_id.to_string());
        assert_eq!(
            identity.rack_profile_id,
            Some(RackProfileId::new(TEST_RACK_PROFILE_ID))
        );

        sqlx::query("UPDATE expected_switches SET rack_id = NULL WHERE bmc_mac_address = $1")
            .bind(endpoint.bmc_mac)
            .execute(&pool)
            .await
            .unwrap();
        let error = NvSwitchManager::configure_switch_certificate(
            &backend,
            &endpoint,
            None,
            Some(&services),
        )
        .await
        .expect_err("certificate setup requires a managed or expected rack identity");
        assert!(matches!(
            error,
            ComponentManagerError::Internal(message) if message == RMS_IDENTITY_LOOKUP_ERROR
        ));
        assert_eq!(mock.configure_switch_certificate_calls().await.len(), 1);
    }

    #[carbide_macros::sqlx_test]
    async fn sw_pre_ingestion_password_rotation_dispatches_via_expected_rack(pool: sqlx::PgPool) {
        let (mock, backend, rack_id, endpoint) = make_pre_ingestion_switch_backend(&pool).await;
        let node_id = endpoint.bmc_mac.to_string();
        mock.enqueue_update_switch_system_password(Ok(rms::UpdateSwitchSystemPasswordResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "password-job".to_string(),
                ..Default::default()
            }),
        }))
        .await;
        assert_eq!(
            NvSwitchManager::ensure_password_rotation(&backend, &endpoint, "next-password")
                .await
                .unwrap(),
            "password-job"
        );

        let calls = mock.update_switch_system_password_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].username, "nvos-admin");
        assert_eq!(calls[0].password, "next-password");
        let nodes = &calls[0].nodes.as_ref().unwrap().nodes;
        assert_eq!(nodes.len(), 1);
        let node = &nodes[0];
        assert_eq!(node.node_id, node_id);
        assert_eq!(node.rack_id, rack_id.to_string());
        assert_descriptor_node(node, ROLE_SWITCH);
        assert!(node.bmc_endpoint.is_none());
        let host = node.host_endpoint.as_ref().unwrap();
        let interface = host.interface.as_ref().unwrap();
        assert_eq!(interface.ip_address, endpoint.nvos_ip.to_string());
        assert_eq!(interface.mac_address, endpoint.nvos_mac.to_string());
        assert_eq!(interface.host_name.as_deref(), Some("preingestion-nvos"));
        assert_eq!(
            host.credentials,
            Some(credentials_to_rms(&endpoint.nvos_credentials))
        );
    }

    #[tokio::test]
    async fn sw_password_rotation_success_without_job_has_unknown_outcome() {
        let mock = MockRmsApi::new();

        mock.enqueue_update_switch_system_password(Ok(rms::UpdateSwitchSystemPasswordResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                ..Default::default()
            }),
        }))
        .await;

        let credentials = Credentials::UsernamePassword {
            username: "admin".to_string(),
            password: "current-password".to_string(),
        };

        let result = rms_ensure_switch_password_rotation(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            rms::NodeInfo::default(),
            &credentials,
            "next-password",
        )
        .await;

        assert!(matches!(
            result,
            Err(ComponentManagerError::OperationOutcomeUnknown(_))
        ));
    }

    #[tokio::test]
    async fn sw_password_rotation_unspecified_without_job_has_unknown_outcome() {
        let mock = MockRmsApi::new();

        mock.enqueue_update_switch_system_password(Ok(rms::UpdateSwitchSystemPasswordResponse {
            response: Some(rms::NodeBatchResponse::default()),
        }))
        .await;

        let credentials = Credentials::UsernamePassword {
            username: "admin".to_string(),
            password: "current-password".to_string(),
        };

        let result = rms_ensure_switch_password_rotation(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            rms::NodeInfo::default(),
            &credentials,
            "next-password",
        )
        .await;

        assert!(matches!(
            result,
            Err(ComponentManagerError::OperationOutcomeUnknown(message))
                if message.contains("returned no job ID")
        ));
    }

    #[tokio::test]
    async fn sw_password_rotation_job_id_wins_over_admission_status() {
        let mock = MockRmsApi::new();

        mock.enqueue_update_switch_system_password(Ok(rms::UpdateSwitchSystemPasswordResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Failure as i32,
                job_id: "password-job-1".to_string(),
                ..Default::default()
            }),
        }))
        .await;

        let credentials = Credentials::UsernamePassword {
            username: "admin".to_string(),
            password: "current-password".to_string(),
        };

        let started = rms_ensure_switch_password_rotation(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            rms::NodeInfo::default(),
            &credentials,
            "next-password",
        )
        .await
        .expect("durable job ID should permit reconciliation");

        assert_eq!(started, "password-job-1");

        let calls = mock.update_switch_system_password_calls().await;

        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].username, "admin");
        assert_eq!(calls[0].password, "next-password");
    }

    #[tokio::test]
    async fn sw_password_rotation_rpc_failure_does_not_expose_rpc_error_text() {
        let mock = MockRmsApi::new();

        mock.enqueue_update_switch_system_password(Err(RackManagerError::ApiInvocationError(
            tonic::Status::unavailable("current-password next-password"),
        )))
        .await;

        let credentials = Credentials::UsernamePassword {
            username: "admin".to_string(),
            password: "current-password".to_string(),
        };

        let result = rms_ensure_switch_password_rotation(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            rms::NodeInfo::default(),
            &credentials,
            "next-password",
        )
        .await;

        assert!(matches!(
            result,
            Err(ComponentManagerError::OperationOutcomeUnknown(message))
                if message == "RMS switch password request returned no durable job ID"
        ));
    }

    #[tokio::test]
    async fn sw_password_rotation_invalid_request_is_rejected_before_dispatch() {
        let mock = MockRmsApi::new();

        mock.enqueue_update_switch_system_password(Err(RackManagerError::ApiInvocationError(
            tonic::Status::invalid_argument("request rejected"),
        )))
        .await;

        let credentials = Credentials::UsernamePassword {
            username: "admin".to_string(),
            password: "current-password".to_string(),
        };

        let result = rms_ensure_switch_password_rotation(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            rms::NodeInfo::default(),
            &credentials,
            "next-password",
        )
        .await;

        assert!(matches!(
            result,
            Err(ComponentManagerError::RejectedBeforeDispatch(message))
                if message == "RMS rejected the switch password rotation request"
        ));
    }

    #[tokio::test]
    async fn sw_password_rotation_unimplemented_is_unsupported() {
        let mock = MockRmsApi::new();

        mock.enqueue_update_switch_system_password(Err(RackManagerError::ApiInvocationError(
            tonic::Status::unimplemented("upgrade RMS"),
        )))
        .await;

        let credentials = Credentials::UsernamePassword {
            username: "admin".to_string(),
            password: "current-password".to_string(),
        };

        let result = rms_ensure_switch_password_rotation(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            rms::NodeInfo::default(),
            &credentials,
            "next-password",
        )
        .await;

        assert!(matches!(
            result,
            Err(ComponentManagerError::Unsupported(message))
                if message == "RMS does not support switch password rotation"
        ));
    }

    #[tokio::test]
    async fn sw_password_rotation_poll_includes_child_jobs() {
        let mock = MockRmsApi::new();

        mock.enqueue_get_job_status(Ok(rms::GetJobStatusResponse {
            job_states: vec![rms::JobStatus {
                job_id: "password-job-1".to_string(),
                execution_state: rms::JobExecutionState::Completed as i32,
                ..Default::default()
            }],
        }))
        .await;

        let status = rms_get_switch_password_rotation_job_status(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            "password-job-1",
        )
        .await
        .expect("password job should be readable");

        assert_eq!(status, SwitchPasswordRotationState::Completed);

        let calls = mock.get_job_status_calls().await;

        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].job_id, "password-job-1");
        assert!(calls[0].include_child_job_states);
    }

    #[tokio::test]
    async fn sw_password_rotation_poll_not_found_is_an_observation() {
        let mock = MockRmsApi::new();

        mock.enqueue_get_job_status(Err(RackManagerError::ApiInvocationError(
            tonic::Status::not_found("expired password-job-1"),
        )))
        .await;

        let status = rms_get_switch_password_rotation_job_status(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            "password-job-1",
        )
        .await
        .expect("missing jobs are observations, not polling errors");

        assert_eq!(status, SwitchPasswordRotationState::NotFound);
    }

    #[tokio::test]
    async fn sw_password_rotation_poll_transport_failure_is_retryable() {
        let mock = MockRmsApi::new();

        mock.enqueue_get_job_status(Err(RackManagerError::ApiInvocationError(
            tonic::Status::unavailable("transient failure"),
        )))
        .await;

        let result = rms_get_switch_password_rotation_job_status(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            "password-job-1",
        )
        .await;

        assert!(matches!(
            result,
            Err(ComponentManagerError::Unavailable(message))
                if message == "RMS switch password-rotation job status is temporarily unavailable"
        ));
    }

    #[tokio::test]
    async fn sw_password_rotation_poll_rejects_empty_job_id_without_rpc() {
        let mock = MockRmsApi::new();

        let result = rms_get_switch_password_rotation_job_status(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            "",
        )
        .await;

        assert!(matches!(
            result,
            Err(ComponentManagerError::InvalidArgument(message))
                if message == "switch password rotation job ID must be non-empty"
        ));

        assert!(mock.get_job_status_calls().await.is_empty());
    }

    #[tokio::test]
    async fn sw_password_rotation_poll_preserves_definitive_server_rejection() {
        let mock = MockRmsApi::new();

        mock.enqueue_get_job_status(Err(RackManagerError::ApiInvocationError(
            tonic::Status::invalid_argument("malformed job ID"),
        )))
        .await;

        let result = rms_get_switch_password_rotation_job_status(
            &carbide_instrument::Instrumentation::noop(),
            &mock,
            "password-job-1",
        )
        .await;

        assert!(matches!(
            result,
            Err(ComponentManagerError::InvalidArgument(message))
                if message == "RMS rejected the switch password-rotation job status request"
        ));
    }

    #[carbide_macros::sqlx_test]
    async fn sw_power_control_success(pool: sqlx::PgPool) {
        let (mock, backend, rack_id, _, _, sw1, sw2) = make_backend(&pool).await;
        mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_ok(
            &sw1.to_string(),
        )))
        .await;
        mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_ok(
            &sw2.to_string(),
        )))
        .await;

        let eps = vec![make_sw_endpoint(SW_MAC_1), make_sw_endpoint(SW_MAC_2)];
        let results = NvSwitchManager::power_control(&backend, &eps, PowerAction::On)
            .await
            .unwrap();

        assert_eq!(results.len(), 2);
        assert!(results[0].success);
        assert!(results[1].success);

        let calls = mock.batch_set_power_state_calls().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].operation, rms::PowerOperation::On as i32);
        let dev0 = &calls[0].nodes.as_ref().unwrap().nodes[0];
        assert_eq!(dev0.node_id, sw1.to_string());
        assert_eq!(dev0.rack_id, rack_id.to_string());
        assert_descriptor_node(dev0, ROLE_SWITCH);
        assert!(dev0.bmc_endpoint.is_some());
        let dev1 = &calls[1].nodes.as_ref().unwrap().nodes[0];
        assert_eq!(dev1.node_id, sw2.to_string());
    }

    #[carbide_macros::sqlx_test]
    async fn sw_power_control_unknown_mac(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, _, sw2) = make_backend(&pool).await;
        mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_ok(
            &sw2.to_string(),
        )))
        .await;

        let eps = vec![make_sw_endpoint(UNKNOWN_MAC), make_sw_endpoint(SW_MAC_2)];
        let results = NvSwitchManager::power_control(&backend, &eps, PowerAction::ForceOff)
            .await
            .unwrap();

        assert!(!results[0].success);
        assert!(results[1].success);

        let calls = mock.batch_set_power_state_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].operation, rms::PowerOperation::ForceOff as i32);
    }

    #[carbide_macros::sqlx_test]
    async fn sw_queue_firmware_updates_success(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, sw1, _) = make_backend(&pool).await;
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &sw1.to_string(),
            "sw-job-1",
        )))
        .await;

        let eps = vec![make_sw_endpoint(SW_MAC_1)];
        let results = backend
            .queue_firmware_updates(
                &eps,
                r#"{"Id":"fw-json"}"#,
                &[NvSwitchComponent::Bmc, NvSwitchComponent::Bios],
                &firmware_update_options(),
            )
            .await
            .unwrap();

        assert!(results[0].success);

        let calls = mock.apply_firmware_object_calls().await;
        assert_eq!(calls[0].config_json, r#"{"Id":"fw-json"}"#);
        assert_eq!(calls[0].access_token.as_deref(), Some("token"));
        assert!(calls[0].force_update);
        let filters = component_filters_for(&calls[0]);
        assert_eq!(filters, ["BMC", "BIOS"]);
        let dev0 = &calls[0].nodes.as_ref().unwrap().nodes[0];
        assert_eq!(dev0.node_id, sw1.to_string());
        assert_descriptor_node(dev0, ROLE_SWITCH);
        assert!(dev0.bmc_endpoint.is_some());
        assert!(dev0.host_endpoint.is_some());

        let jobs = backend.firmware_jobs.lock().unwrap();
        assert_eq!(
            jobs.get(&SW_MAC_1.parse::<MacAddress>().unwrap()),
            Some(&vec![RmsTrackedFirmwareJob::FirmwareObject(
                "sw-job-1".to_string()
            )])
        );
    }

    #[carbide_macros::sqlx_test]
    async fn sw_queue_firmware_updates_failure_clears_tracked_jobs(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, sw1, _) = make_backend(&pool).await;
        let eps = vec![make_sw_endpoint(SW_MAC_1)];

        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &sw1.to_string(),
            "sw-job-old",
        )))
        .await;
        backend
            .queue_firmware_updates(
                &eps,
                r#"{"Id":"fw-json"}"#,
                &[NvSwitchComponent::Bmc],
                &firmware_update_options(),
            )
            .await
            .unwrap();

        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_fail(
            &sw1.to_string(),
            "bad firmware file",
        )))
        .await;
        let results = backend
            .queue_firmware_updates(
                &eps,
                r#"{"Id":"fw-json"}"#,
                &[NvSwitchComponent::Bmc],
                &firmware_update_options(),
            )
            .await
            .unwrap();

        assert!(!results[0].success);
        let jobs = backend.firmware_jobs.lock().unwrap();
        assert!(!jobs.contains_key(&SW_MAC_1.parse::<MacAddress>().unwrap()));
    }

    #[carbide_macros::sqlx_test]
    async fn sw_queue_firmware_updates_nvos_uses_switch_system_image_json(pool: sqlx::PgPool) {
        let (mock, backend, rack_id, _, _, sw1, _) = make_backend(&pool).await;
        mock.enqueue_apply_switch_system_image(Ok(MockRmsApi::switch_system_image_apply_ok(
            &sw1.to_string(),
            "nvos-job-1",
        )))
        .await;

        let eps = vec![make_sw_endpoint(SW_MAC_1)];
        let results = backend
            .queue_firmware_updates(
                &eps,
                r#"{"Id":"fw-json"}"#,
                &[NvSwitchComponent::Nvos],
                &firmware_update_options(),
            )
            .await
            .unwrap();

        assert!(results[0].success);
        assert!(mock.apply_firmware_object_calls().await.is_empty());

        let calls = mock.apply_switch_system_image_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].config_json, r#"{"Id":"fw-json"}"#);
        assert_eq!(calls[0].access_token.as_deref(), Some("token"));
        assert_eq!(calls[0].software_type, "prod");
        assert_eq!(calls[0].hardware_type, "any");
        assert!(!calls[0].allow_onie_recovery);
        assert_eq!(calls[0].rack_id, rack_id.to_string());
        let dev0 = &calls[0].nodes.as_ref().unwrap().nodes[0];
        assert_eq!(dev0.node_id, sw1.to_string());
        assert_descriptor_node(dev0, ROLE_SWITCH);
        assert!(dev0.bmc_endpoint.is_some());
        assert!(dev0.host_endpoint.is_some());

        let jobs = backend.firmware_jobs.lock().unwrap();
        assert_eq!(
            jobs.get(&SW_MAC_1.parse::<MacAddress>().unwrap()),
            Some(&vec![RmsTrackedFirmwareJob::SwitchSystemImage(
                "nvos-job-1".to_string()
            )])
        );
    }

    fn tracked_jobs(backend: &RmsBackend, mac: &str) -> Vec<RmsTrackedFirmwareJob> {
        backend
            .firmware_jobs
            .lock()
            .unwrap()
            .get(&mac.parse::<MacAddress>().unwrap())
            .cloned()
            .unwrap_or_default()
    }

    /// Submits a mixed NVOS + firmware-object update for `SW_MAC_1` whose NVOS
    /// apply succeeds as `system_image_job`, leaving the firmware-object apply
    /// staged behind it.
    async fn queue_mixed_switch_update(
        mock: &MockRmsApi,
        backend: &RmsBackend,
        node_id: &str,
        endpoints: &[SwitchEndpoint],
        options: &FirmwareUpdateOptions,
        system_image_job: &str,
    ) {
        mock.enqueue_apply_switch_system_image(Ok(MockRmsApi::switch_system_image_apply_ok(
            node_id,
            system_image_job,
        )))
        .await;
        let results = backend
            .queue_firmware_updates(
                endpoints,
                r#"{"Id":"fw-json"}"#,
                &[NvSwitchComponent::Bmc, NvSwitchComponent::Nvos],
                options,
            )
            .await
            .unwrap();
        assert!(results[0].success);
    }

    /// Includes `created` so an upsert of the same IDs cannot masquerade as a
    /// passive read. Both stories compare the real persistence boundary.
    async fn firmware_tracking_snapshot(pool: &PgPool) -> Vec<(String, String, String, String)> {
        sqlx::query_as(
            "SELECT bmc_mac::text, job_kind, job_id, created::text \
             FROM direct_dispatch_rms_jobs ORDER BY bmc_mac, job_kind",
        )
        .fetch_all(pool)
        .await
        .expect("snapshot firmware tracking")
    }

    /// NVOS completion is only one job's result. A passive read must leave the
    /// still-queued firmware-object phase and all submission tracking untouched.
    #[carbide_macros::sqlx_test]
    async fn sw_passive_jobs_do_not_advance_completed_nvos(pool: sqlx::PgPool) {
        use crate::firmware_jobs::{FirmwareJobKind as ObservedJobKind, StagedFirmwareJob};
        const PRIVATE_TOKEN: &str = "staged-firmware-private-access-token";
        let (mock, mut backend, _, _, _, sw1, _) = make_backend(&pool).await;
        // This fixture creates two switches and two shelves, with no compute
        // trays. Keep the profile aligned with that inventory during submission.
        let capabilities = &mut Arc::make_mut(&mut backend.rack_profiles)
            .rack_profiles
            .get_mut(TEST_RACK_PROFILE_ID)
            .expect("fixture rack profile")
            .rack_capabilities;
        capabilities.switch.count = 2;
        capabilities.power_shelf.count = 2;
        let endpoints = [make_sw_endpoint(SW_MAC_1)];
        let options = FirmwareUpdateOptions {
            access_token: Some(PRIVATE_TOKEN.into()),
            force_update: true,
        };
        queue_mixed_switch_update(
            &mock,
            &backend,
            &sw1.to_string(),
            &endpoints,
            &options,
            "image-job",
        )
        .await;
        let persisted = firmware_tracking_snapshot(&pool).await;
        assert_eq!(
            persisted.len(),
            1,
            "the passive comparison must include actual persisted tracking"
        );
        let macs = [endpoints[0].bmc_mac];
        let tracked = tracked_jobs(&backend, SW_MAC_1);
        for _ in 0..2 {
            mock.enqueue_get_switch_system_image_job_status(Ok(
                rms::GetSwitchSystemImageJobStatusResponse {
                    job_id: "image-job".into(),
                    ..MockRmsApi::switch_system_image_job_status_ok("completed")
                },
            ))
            .await;
        }

        let (observations, logs) = capture_logs_async(async {
            let first = NvSwitchManager::get_firmware_jobs(&backend, &macs)
                .await
                .expect("first passive poll");
            let second = NvSwitchManager::get_firmware_jobs(&backend, &macs)
                .await
                .expect("repeated passive poll");
            assert_eq!(first, second);
            second
        })
        .await;

        assert_eq!(observations[0].mac_address, endpoints[0].bmc_mac);
        let jobs = observations[0].jobs.as_ref().expect("known NVOS job");
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            (jobs[0].kind, jobs[0].job_id.as_str(), jobs[0].state),
            (
                ObservedJobKind::SwitchSystemImage,
                "image-job",
                Ok(FirmwareState::Completed)
            )
        );
        assert_eq!(
            observations[0].staged,
            Some(StagedFirmwareJob::Queued {
                system_image_job_id: "image-job".into()
            })
        );
        assert!(!format!("{observations:?}").contains(PRIVATE_TOKEN));
        assert!(!format!("{observations:?}").contains("fw-json"));
        assert!(logs.iter().all(|log| {
            !log.message.contains(PRIVATE_TOKEN)
                && log
                    .fields
                    .iter()
                    .all(|(_, value)| !value.contains(PRIVATE_TOKEN))
        }));
        assert!(mock.apply_firmware_object_calls().await.is_empty());
        assert_eq!(mock.apply_switch_system_image_calls().await.len(), 1);
        assert_eq!(
            mock.get_switch_system_image_job_status_calls()
                .await
                .iter()
                .map(|call| call.job_id.clone())
                .collect::<Vec<_>>(),
            ["image-job", "image-job"]
        );

        assert!(mock.get_job_status_calls().await.is_empty());
        assert_eq!(tracked_jobs(&backend, SW_MAC_1), tracked);
        assert_eq!(firmware_tracking_snapshot(&pool).await, persisted);
        let staged = backend.staged_firmware_objects.lock().unwrap();
        let Some(StagedFirmwareObject::Staged {
            options,
            config_json,
            ..
        }) = staged.get(&macs[0])
        else {
            panic!("passive reads must leave the original queued phase");
        };
        assert_eq!(options.access_token.as_deref(), Some(PRIVATE_TOKEN));
        assert_eq!(config_json, r#"{"Id":"fw-json"}"#);
    }

    /// Persisted recovery needs no rack identity or credential I/O, does not
    /// refresh memory, and preserves independent jobs, absent tracking and DB failure.
    #[carbide_macros::sqlx_test]
    async fn passive_jobs_recover_persisted_ids_without_rewriting_tracking(pool: sqlx::PgPool) {
        use db::direct_dispatch_rms_job::RmsJobKind as StoredJobKind;

        use crate::firmware_jobs::{
            FirmwareJobKind as ObservedJobKind, FirmwareJobReadError, StagedFirmwareJob,
        };
        let mock = Arc::new(MockRmsApi::new());
        // Closing this pool simulates unavailable tracking while the fixture
        // pool remains usable for checking that persisted rows stayed intact.
        let read_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(pool.connect_options().as_ref().clone())
            .await
            .expect("reader pool");
        let backend = RmsBackend::new(
            mock.clone(),
            Some(mock.clone()),
            read_pool.clone(),
            Arc::default(),
            true,
            carbide_instrument::Instrumentation::noop(),
        );
        for (mac, kind, id) in [
            (CT_MAC_1, StoredJobKind::FirmwareObject, "compute-job"),
            // Shared persistence may include a foreign role's supported kind;
            // compute must neither expose nor poll that NVOS job.
            (CT_MAC_1, StoredJobKind::SwitchSystemImage, "foreign-image"),
            (PS_MAC_1, StoredJobKind::FirmwareObject, "shelf-job"),
            (SW_MAC_1, StoredJobKind::SwitchSystemImage, "image-job"),
            (SW_MAC_1, StoredJobKind::FirmwareObject, "switch-job"),
            // The renamed shared store also tracks resets. They must neither
            // accompany firmware nor turn a reset-only device into a firmware job.
            (
                CT_MAC_1,
                StoredJobKind::SwitchSdnFactoryReset,
                "compute-reset",
            ),
            (
                UNKNOWN_MAC,
                StoredJobKind::SwitchSdnFactoryReset,
                "reset-only",
            ),
        ] {
            db::direct_dispatch_rms_job::save(
                &pool,
                mac.parse().expect("management MAC"),
                kind,
                id,
            )
            .await
            .expect("persist job");
        }

        let persisted = firmware_tracking_snapshot(&pool).await;

        for id in ["compute-job", "shelf-job"] {
            mock.enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
                id,
                rms::JobExecutionState::Completed,
            )))
            .await;
        }

        for _ in 0..2 {
            mock.enqueue_get_job_status(Err(
                tonic::Status::internal("private-response-body").into()
            ))
            .await;

            mock.enqueue_get_switch_system_image_job_status(Ok(
                rms::GetSwitchSystemImageJobStatusResponse {
                    job_id: "image-job".into(),
                    ..MockRmsApi::switch_system_image_job_status_ok("completed")
                },
            ))
            .await;
        }
        let ct = [CT_MAC_1.parse::<MacAddress>().expect("compute MAC")];
        let ps = [PS_MAC_1.parse::<MacAddress>().expect("shelf MAC")];
        let switch_mac = SW_MAC_1.parse::<MacAddress>().expect("switch MAC");
        let switches = [
            switch_mac,
            UNKNOWN_MAC.parse().expect("MAC without firmware tracking"),
            switch_mac,
        ];

        let compute = ComputeTrayManager::get_firmware_jobs(&backend, &ct)
            .await
            .expect("compute jobs");
        let shelf = PowerShelfManager::get_firmware_jobs(&backend, &ps)
            .await
            .expect("shelf jobs");
        let switch = NvSwitchManager::get_firmware_jobs(&backend, &switches)
            .await
            .expect("switch jobs");

        // Recovered IDs do not create a local stage. In particular, a missing
        // stage must not become a fabricated Failed phase for any tray type.
        assert!(
            compute
                .iter()
                .chain(&shelf)
                .chain(&switch)
                .all(|result| result.staged.is_none()),
            "recovered jobs have no local staged phase"
        );

        for (result, mac, id) in [
            (&compute[0], ct[0], "compute-job"),
            (&shelf[0], ps[0], "shelf-job"),
        ] {
            assert_eq!(result.mac_address, mac);
            let jobs = result.jobs.as_ref().expect("persisted job");
            assert_eq!(jobs.len(), 1);
            assert_eq!(
                (jobs[0].kind, jobs[0].job_id.as_str(), jobs[0].state),
                (
                    ObservedJobKind::FirmwareObject,
                    id,
                    Ok(FirmwareState::Completed)
                )
            );
        }
        assert_eq!(
            switch
                .iter()
                .map(|result| result.mac_address)
                .collect::<Vec<_>>(),
            switches
        );
        assert_eq!(switch[0], switch[2]);
        assert_eq!(switch[1].jobs, Ok(Vec::new()));
        let jobs = switch[0].jobs.as_ref().expect("independent switch jobs");
        assert_eq!(
            jobs.iter()
                .map(|job| (job.kind, job.job_id.as_str(), job.state))
                .collect::<Vec<_>>(),
            [
                (
                    ObservedJobKind::FirmwareObject,
                    "switch-job",
                    Err(FirmwareJobReadError::PollFailed)
                ),
                (
                    ObservedJobKind::SwitchSystemImage,
                    "image-job",
                    Ok(FirmwareState::Completed)
                ),
            ]
        );
        assert!(backend.firmware_jobs.lock().unwrap().is_empty());
        assert_eq!(firmware_tracking_snapshot(&pool).await, persisted);

        // A current submission can be known only in memory after persistence
        // fails. Its full set supersedes both conflicting stored kinds; no merge.
        let memory_jobs = vec![RmsTrackedFirmwareJob::FirmwareObject("memory-job".into())];
        backend
            .firmware_jobs
            .lock()
            .unwrap()
            .insert(switch_mac, memory_jobs.clone());

        mock.enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
            "memory-job",
            rms::JobExecutionState::Completed,
        )))
        .await;

        let current = NvSwitchManager::get_firmware_jobs(&backend, &[switch_mac])
            .await
            .expect("current memory tracking");

        assert_eq!(
            current[0]
                .jobs
                .as_ref()
                .expect("memory job")
                .iter()
                .map(|job| (job.kind, job.job_id.as_str(), job.state))
                .collect::<Vec<_>>(),
            [(
                ObservedJobKind::FirmwareObject,
                "memory-job",
                Ok(FirmwareState::Completed)
            )]
        );
        assert_eq!(
            backend.firmware_jobs.lock().unwrap().get(&switch_mac),
            Some(&memory_jobs)
        );

        assert_eq!(firmware_tracking_snapshot(&pool).await, persisted);

        assert_eq!(
            mock.get_job_status_calls()
                .await
                .iter()
                .map(|call| call.job_id.clone())
                .collect::<Vec<_>>(),
            [
                "compute-job",
                "shelf-job",
                "switch-job",
                "switch-job",
                "memory-job"
            ]
        );
        assert_eq!(
            mock.get_switch_system_image_job_status_calls()
                .await
                .iter()
                .map(|call| call.job_id.clone())
                .collect::<Vec<_>>(),
            ["image-job", "image-job"]
        );

        // Losing tracking storage cannot erase a local terminal phase or turn
        // unavailable tracking into an empty successful observation.
        backend.staged_firmware_objects.lock().unwrap().insert(
            switches[1],
            StagedFirmwareObject::Failed("private-staged-error".into()),
        );
        read_pool.close().await;

        let (unavailable, logs) = capture_logs_async(NvSwitchManager::get_firmware_jobs(
            &backend,
            &switches[1..2],
        ))
        .await;
        let unavailable = unavailable.expect("per-endpoint tracking error");

        assert_eq!(
            unavailable[0].jobs,
            Err(FirmwareJobReadError::TrackingReadFailed)
        );
        assert_eq!(unavailable[0].staged, Some(StagedFirmwareJob::Failed));
        assert!(!format!("{unavailable:?}{logs:?}").contains("private-staged-error"));
        let diagnostic = logs
            .iter()
            .find(|log| log.message == "firmware job tracking read failed")
            .expect("safe tracking context");
        assert_eq!(
            diagnostic.field("failure_class"),
            Some("TrackingReadFailed")
        );
        assert_eq!(
            diagnostic.field("management_mac_address"),
            Some(switches[1].to_string().as_str())
        );
        assert_eq!(
            diagnostic.fields.len(),
            3,
            "only fixed classes and requested MAC are diagnostic fields"
        );
        assert_eq!(
            diagnostic.field("database_error_class"),
            Some("pool_closed")
        );
        assert!(mock.apply_firmware_object_calls().await.is_empty());
        assert!(mock.apply_switch_system_image_calls().await.is_empty());
    }

    // RMS runs one job per node, so a mixed NVOS + firmware-object update must
    // not submit both applies at once: the second is rejected while the first
    // is still active. NVOS goes first so the switch is never left running an
    // NVOS version that cannot reach a freshly upgraded BMC, and the status
    // poll that observes the NVOS job finish releases the firmware-object
    // apply.
    #[carbide_macros::sqlx_test]
    async fn sw_mixed_update_defers_firmware_object_until_nvos_completes(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, sw1, _) = make_backend(&pool).await;
        let eps = vec![make_sw_endpoint(SW_MAC_1)];
        let origin = trace_propagation::correlation::TraceId::generate();
        trace_propagation::correlation::scope(
            origin,
            queue_mixed_switch_update(
                &mock,
                &backend,
                &sw1.to_string(),
                &eps,
                &firmware_update_options(),
                "sw-nvos-job",
            ),
        )
        .await;

        assert_eq!(mock.apply_switch_system_image_calls().await.len(), 1);
        assert!(mock.apply_firmware_object_calls().await.is_empty());
        assert_eq!(
            tracked_jobs(&backend, SW_MAC_1),
            vec![RmsTrackedFirmwareJob::SwitchSystemImage(
                "sw-nvos-job".to_string()
            )]
        );

        // A poll while the NVOS job runs leaves the firmware-object apply
        // staged.
        mock.enqueue_get_switch_system_image_job_status(Ok(
            MockRmsApi::switch_system_image_job_status_ok("running"),
        ))
        .await;
        let statuses = NvSwitchManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();
        assert_eq!(statuses[0].state, FirmwareState::InProgress);
        assert!(mock.apply_firmware_object_calls().await.is_empty());

        // The poll that observes completion submits the firmware-object apply
        // with the original request's JSON, token, and component filters, and
        // starts tracking it.
        mock.enqueue_get_switch_system_image_job_status(Ok(
            MockRmsApi::switch_system_image_job_status_ok("completed"),
        ))
        .await;
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &sw1.to_string(),
            "sw-fw-job",
        )))
        .await;

        mock.enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
            "sw-fw-job",
            rms::JobExecutionState::Running,
        )))
        .await;

        let statuses = NvSwitchManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert_eq!(statuses[0].state, FirmwareState::InProgress);
        let apply_calls = mock.apply_firmware_object_calls().await;
        assert_eq!(
            db::direct_dispatch_rms_job::trace_id(
                &pool,
                SW_MAC_1.parse().unwrap(),
                RmsJobKind::FirmwareObject,
                "sw-fw-job",
            )
            .await
            .unwrap(),
            Some(origin),
            "the follow-up job retains the submission's trace, not the poll's"
        );
        assert_eq!(apply_calls.len(), 1);
        assert_eq!(apply_calls[0].config_json, r#"{"Id":"fw-json"}"#);
        assert_eq!(apply_calls[0].access_token.as_deref(), Some("token"));
        assert_eq!(
            apply_calls[0].nodes.as_ref().unwrap().nodes[0].node_id,
            sw1.to_string()
        );
        // Without the request's filters the staged apply would ask RMS for
        // every firmware-object component, not just the ones requested.
        let descriptor_filters = &apply_calls[0].node_descriptor_component_filters;
        assert_eq!(descriptor_filters.len(), 1);
        assert_eq!(
            descriptor_filters[0]
                .component_filter
                .as_ref()
                .unwrap()
                .components,
            vec!["BMC".to_string()]
        );
        assert_eq!(
            tracked_jobs(&backend, SW_MAC_1),
            vec![
                RmsTrackedFirmwareJob::SwitchSystemImage("sw-nvos-job".to_string()),
                RmsTrackedFirmwareJob::FirmwareObject("sw-fw-job".to_string()),
            ]
        );
    }

    // The staged apply is held in one map, so two status polls landing
    // together on a switch whose NVOS job has just completed must still
    // produce exactly one firmware-object submission.
    #[carbide_macros::sqlx_test]
    async fn sw_concurrent_polls_submit_the_staged_firmware_object_once(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, sw1, _) = make_backend(&pool).await;
        let eps = vec![make_sw_endpoint(SW_MAC_1)];
        queue_mixed_switch_update(
            &mock,
            &backend,
            &sw1.to_string(),
            &eps,
            &firmware_update_options(),
            "sw-nvos-job",
        )
        .await;

        for _ in 0..2 {
            mock.enqueue_get_switch_system_image_job_status(Ok(
                MockRmsApi::switch_system_image_job_status_ok("completed"),
            ))
            .await;
        }
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &sw1.to_string(),
            "sw-fw-job",
        )))
        .await;

        mock.enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
            "sw-fw-job",
            rms::JobExecutionState::Running,
        )))
        .await;

        let (first, second) = tokio::join!(
            NvSwitchManager::get_firmware_status(&backend, &eps),
            NvSwitchManager::get_firmware_status(&backend, &eps),
        );

        // Neither poll may call the switch done while the firmware-object
        // apply is still being submitted, however the two interleave.
        for statuses in [first.unwrap(), second.unwrap()] {
            assert_ne!(statuses[0].state, FirmwareState::Completed);
        }
        assert_eq!(mock.apply_firmware_object_calls().await.len(), 1);
        assert_eq!(
            tracked_jobs(&backend, SW_MAC_1),
            vec![
                RmsTrackedFirmwareJob::SwitchSystemImage("sw-nvos-job".to_string()),
                RmsTrackedFirmwareJob::FirmwareObject("sw-fw-job".to_string()),
            ]
        );
    }

    // Submitting the apply takes a round trip to RMS, and nothing but the
    // staged phase records that the switch still owes one. A poll landing in
    // that window must not read the completed NVOS job as the whole update's
    // result.
    #[carbide_macros::sqlx_test]
    async fn sw_poll_during_staged_firmware_object_submission_is_not_complete(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, sw1, _) = make_backend(&pool).await;
        let eps = vec![make_sw_endpoint(SW_MAC_1)];
        queue_mixed_switch_update(
            &mock,
            &backend,
            &sw1.to_string(),
            &eps,
            &firmware_update_options(),
            "sw-nvos-job",
        )
        .await;

        // Stand in for the poll that claimed the apply and is inside
        // apply_firmware_object.
        backend.staged_firmware_objects.lock().unwrap().insert(
            SW_MAC_1.parse::<MacAddress>().unwrap(),
            StagedFirmwareObject::Submitting {
                system_image_job: "sw-nvos-job".to_owned(),
            },
        );
        mock.enqueue_get_switch_system_image_job_status(Ok(
            MockRmsApi::switch_system_image_job_status_ok("completed"),
        ))
        .await;

        let statuses = NvSwitchManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert_eq!(statuses[0].state, FirmwareState::InProgress);
        assert!(mock.apply_firmware_object_calls().await.is_empty());
    }

    // A poll reaches its writes only after awaiting RMS, by which time the
    // switch may have been re-queued. The newer update owns the staged phase,
    // so the older poll's failure must not replace it.
    #[carbide_macros::sqlx_test]
    async fn sw_staged_firmware_object_failure_does_not_replace_a_newer_update(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, sw1, _) = make_backend(&pool).await;
        let eps = vec![make_sw_endpoint(SW_MAC_1)];
        for system_image_job in ["sw-nvos-job", "sw-nvos-job-2"] {
            queue_mixed_switch_update(
                &mock,
                &backend,
                &sw1.to_string(),
                &eps,
                &firmware_update_options(),
                system_image_job,
            )
            .await;
        }

        backend.abandon_staged_firmware_object(
            SW_MAC_1.parse::<MacAddress>().unwrap(),
            "sw-nvos-job",
            "first update's firmware-object apply was rejected".to_owned(),
        );

        let staged = backend.staged_firmware_objects.lock().unwrap();
        assert!(matches!(
            staged.get(&SW_MAC_1.parse::<MacAddress>().unwrap()),
            Some(StagedFirmwareObject::Staged {
                system_image_job,
                ..
            }) if system_image_job == "sw-nvos-job-2"
        ));
    }

    // A BMC upgraded behind an NVOS image that did not land is the breakage
    // the ordering exists to avoid, so a failed NVOS job drops the staged
    // apply instead of submitting it.
    #[carbide_macros::sqlx_test]
    async fn sw_mixed_update_skips_firmware_object_when_nvos_fails(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, sw1, _) = make_backend(&pool).await;
        let eps = vec![make_sw_endpoint(SW_MAC_1)];
        queue_mixed_switch_update(
            &mock,
            &backend,
            &sw1.to_string(),
            &eps,
            &firmware_update_options(),
            "sw-nvos-job",
        )
        .await;

        mock.enqueue_get_switch_system_image_job_status(Ok(
            MockRmsApi::switch_system_image_job_status_ok("failed"),
        ))
        .await;
        let statuses = NvSwitchManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert_eq!(statuses[0].state, FirmwareState::Failed);
        assert!(
            statuses[0]
                .error
                .as_deref()
                .unwrap()
                .contains("firmware-object update was skipped")
        );
        assert!(mock.apply_firmware_object_calls().await.is_empty());
    }

    // A staged apply that RMS rejects when it is finally submitted surfaces on
    // the switch's status rather than disappearing, and leaves the NVOS job
    // tracked so its own result stays pollable.
    #[carbide_macros::sqlx_test]
    async fn sw_staged_firmware_object_submit_failure_is_reported(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, sw1, _) = make_backend(&pool).await;
        let eps = vec![make_sw_endpoint(SW_MAC_1)];
        queue_mixed_switch_update(
            &mock,
            &backend,
            &sw1.to_string(),
            &eps,
            &firmware_update_options(),
            "sw-nvos-job",
        )
        .await;

        mock.enqueue_get_switch_system_image_job_status(Ok(
            MockRmsApi::switch_system_image_job_status_ok("completed"),
        ))
        .await;
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_fail(
            &sw1.to_string(),
            "bad firmware object",
        )))
        .await;

        let statuses = NvSwitchManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert_eq!(statuses[0].state, FirmwareState::Failed);
        assert!(
            statuses[0]
                .error
                .as_deref()
                .unwrap()
                .contains("bad firmware object")
        );
        assert_eq!(
            tracked_jobs(&backend, SW_MAC_1),
            vec![RmsTrackedFirmwareJob::SwitchSystemImage(
                "sw-nvos-job".to_string()
            )]
        );

        // No firmware-object job id exists for a later poll to read the failure
        // back from, so the staged phase has to keep reporting it. Otherwise
        // the NVOS job's success alone would stand for the whole update, and
        // the poll would retry an apply RMS already rejected.
        mock.enqueue_get_switch_system_image_job_status(Ok(
            MockRmsApi::switch_system_image_job_status_ok("completed"),
        ))
        .await;
        let statuses = NvSwitchManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert_eq!(statuses[0].state, FirmwareState::Failed);
        assert!(
            statuses[0]
                .error
                .as_deref()
                .unwrap()
                .contains("bad firmware object")
        );
        assert_eq!(mock.apply_firmware_object_calls().await.len(), 1);
    }

    #[carbide_macros::sqlx_test]
    async fn sw_firmware_status(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, sw1, _) = make_backend(&pool).await;

        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &sw1.to_string(),
            "sw-job-2",
        )))
        .await;
        let eps = vec![make_sw_endpoint(SW_MAC_1)];
        backend
            .queue_firmware_updates(
                &eps,
                r#"{"Id":"fw-json"}"#,
                &[NvSwitchComponent::Bmc],
                &firmware_update_options(),
            )
            .await
            .unwrap();

        mock.enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
            "sw-job-2",
            rms::JobExecutionState::Completed,
        )))
        .await;

        let statuses = NvSwitchManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert_eq!(statuses[0].state, FirmwareState::Completed);

        let calls = mock.get_job_status_calls().await;
        assert_eq!(calls[0].job_id, "sw-job-2");
    }

    #[carbide_macros::sqlx_test]
    async fn sw_firmware_object_status_non_success_without_error_has_diagnostic(
        pool: sqlx::PgPool,
    ) {
        let (mock, backend, _, _, _, sw1, _) = make_backend(&pool).await;

        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &sw1.to_string(),
            "sw-job-status-error",
        )))
        .await;
        let eps = vec![make_sw_endpoint(SW_MAC_1)];
        backend
            .queue_firmware_updates(
                &eps,
                r#"{"Id":"fw-json"}"#,
                &[NvSwitchComponent::Bmc],
                &firmware_update_options(),
            )
            .await
            .unwrap();

        mock.enqueue_get_job_status(Err(
            tonic::Status::not_found("firmware job not found").into()
        ))
        .await;

        let statuses = NvSwitchManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert_eq!(statuses[0].state, FirmwareState::Failed);

        assert!(
            statuses[0]
                .error
                .as_deref()
                .unwrap()
                .contains("sw-job-status-error")
        );
    }

    #[carbide_macros::sqlx_test]
    async fn sw_firmware_status_no_job(pool: sqlx::PgPool) {
        let (_mock, backend, _, _, _, _, _) = make_backend(&pool).await;

        let eps = vec![make_sw_endpoint(SW_MAC_1)];
        let statuses = NvSwitchManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert!(statuses.is_empty());
    }

    #[carbide_macros::sqlx_test]
    async fn list_firmware_bundles_empty_rms(pool: sqlx::PgPool) {
        let (mock, backend, _, _, _, _, _) = make_backend(&pool).await;
        mock.enqueue_list_firmware_objects(Ok(rms::ListFirmwareObjectsResponse {
            objects: Vec::new(),
        }))
        .await;

        let bundles = NvSwitchManager::list_firmware_bundles(&backend)
            .await
            .unwrap();

        assert!(bundles.is_empty());
    }

    // ---- ComputeTrayManager tests ----

    /// A stale MAC must not send a power command to the current IP owner,
    /// including when expected inventory would otherwise supply an identity.
    /// Rejecting that endpoint must still allow a healthy peer to proceed,
    /// including a matching owner that needs expected-inventory fallback.
    #[carbide_macros::sqlx_test]
    async fn ct_power_control_rejects_conflicting_ip_owner(pool: sqlx::PgPool) {
        let (_, _, rack_id, ct1, ct2) = make_compute_tray_backend(&pool).await;
        let endpoints = [
            make_ct_endpoint(CT_IP_2, CT_MAC_1),
            make_ct_endpoint(CT_IP_1, CT_MAC_1),
        ];
        let expected_error = format!(
            "RMS compute identity for BMC IP {CT_IP_2} has MAC {CT_MAC_2}, expected {CT_MAC_1}"
        );

        for (scenario, owner_rack, healthy_node_id) in [
            // The IP lookup must not substitute another managed machine.
            ("rack-associated owner", Some(&rack_id), ct1.to_string()),
            // Expected inventory must reject the conflict but allow a matching
            // rackless owner to use its MAC as the RMS node ID.
            ("rackless owner", None, CT_MAC_1.to_owned()),
        ] {
            // Both owners lose their managed rack in the fallback case; the
            // healthy endpoint must therefore resolve through expected data.
            let update = sqlx::query("UPDATE machines SET rack_id = $1 WHERE id = $2 OR id = $3")
                .bind(owner_rack)
                .bind(ct1)
                .bind(ct2)
                .execute(&pool)
                .await
                .expect("set the current owners' rack associations");
            assert_eq!(update.rows_affected(), 2);

            let mock = Arc::new(MockRmsApi::new());
            let backend = RmsBackend::new(
                mock.clone(),
                Some(mock.clone()),
                pool.clone(),
                Arc::new(rack_profile_config()),
                true,
                carbide_instrument::Instrumentation::noop(),
            );

            // Power responses summarize batch success. Queue enough successes
            // for even an incorrect dispatch, so an absent mock response cannot
            // masquerade as the ownership rejection.
            for _ in &endpoints {
                mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_ok(
                    &healthy_node_id,
                )))
                .await;
            }

            let results = ComputeTrayManager::power_control(&backend, &endpoints, PowerAction::On)
                .await
                .expect("return per-endpoint power results");

            let [rejected, healthy] = results.as_slice() else {
                panic!("{scenario}: expected one result per endpoint");
            };
            assert_eq!(rejected.bmc_ip, endpoints[0].bmc_ip, "{scenario}");
            assert_eq!(rejected.bmc_mac, endpoints[0].bmc_mac, "{scenario}");
            assert!(!rejected.success, "{scenario}");
            assert_eq!(
                rejected.error.as_deref(),
                Some(expected_error.as_str()),
                "{scenario}"
            );
            assert_eq!(rejected.backend_job_id, None, "{scenario}");
            assert_eq!(healthy.bmc_ip, endpoints[1].bmc_ip, "{scenario}");
            assert_eq!(healthy.bmc_mac, endpoints[1].bmc_mac, "{scenario}");
            assert!(healthy.success, "{scenario}");
            assert_eq!(healthy.error, None, "{scenario}");

            // Only the healthy endpoint may reach RMS, even though both
            // requested endpoints use the same MAC.
            let calls = mock.batch_set_power_state_calls().await;
            let [call] = calls.as_slice() else {
                panic!("{scenario}: expected only the healthy endpoint's command");
            };
            assert_eq!(call.operation, rms::PowerOperation::On as i32, "{scenario}");
            let nodes = &call.nodes.as_ref().expect("power request nodes").nodes;
            let [node] = nodes.as_slice() else {
                panic!("{scenario}: expected one healthy node");
            };
            assert_eq!(node.node_id, healthy_node_id, "{scenario}");
            assert_eq!(node.rack_id, rack_id.to_string(), "{scenario}");
            let interface = node
                .bmc_endpoint
                .as_ref()
                .expect("BMC endpoint")
                .interface
                .as_ref()
                .expect("BMC interface");
            assert_eq!(interface.ip_address, CT_IP_1, "{scenario}");
            assert_eq!(interface.mac_address, CT_MAC_1, "{scenario}");
        }
    }

    /// A rejected firmware target must preserve its prior in-memory and stored
    /// jobs. Both managed identity selection and expected-inventory fallback
    /// must stop before dispatch or replacement of the requested MAC's job,
    /// while a later valid endpoint can start and track its own update.
    #[carbide_macros::sqlx_test]
    async fn ct_update_firmware_rejects_conflicting_ip_owner(pool: sqlx::PgPool) {
        let (_, _, rack_id, _, ct2) = make_compute_tray_backend(&pool).await;
        let endpoint = make_ct_endpoint(CT_IP_2, CT_MAC_1);
        let endpoints = [endpoint.clone(), make_ct_endpoint(CT_IP_2, CT_MAC_2)];
        let expected_error = format!(
            "RMS compute identity for BMC IP {CT_IP_2} has MAC {CT_MAC_2}, expected {CT_MAC_1}"
        );

        for (scenario, owner_rack, unexpected_node_id, endpoints) in [
            // The stale request must not substitute the IP owner's ID. A later
            // request using that owner's correct MAC must still succeed.
            (
                "rack-associated owner",
                Some(&rack_id),
                ct2.to_string(),
                &endpoints[..],
            ),
            // Without a managed rack, it instead selects the requested MAC.
            ("rackless owner", None, CT_MAC_1.to_owned(), &endpoints[..1]),
        ] {
            let update = sqlx::query("UPDATE machines SET rack_id = $1 WHERE id = $2")
                .bind(owner_rack)
                .bind(ct2)
                .execute(&pool)
                .await
                .expect("set the current owner's rack association");
            assert_eq!(update.rows_affected(), 1);

            let mock = Arc::new(MockRmsApi::new());
            let backend = RmsBackend::new(
                mock.clone(),
                Some(mock.clone()),
                pool.clone(),
                Arc::new(rack_profile_config()),
                true,
                carbide_instrument::Instrumentation::noop(),
            );

            // A command rejected before dispatch must preserve both job stores.
            // A successful mock for the wrong identity would overwrite them,
            // so an unrelated RMS error cannot make this regression pass.
            let existing_jobs = vec![RmsTrackedFirmwareJob::FirmwareObject("existing-job".into())];
            backend
                .firmware_jobs
                .lock()
                .unwrap()
                .insert(endpoint.bmc_mac, existing_jobs.clone());
            db::direct_dispatch_rms_job::save(
                &pool,
                endpoint.bmc_mac,
                RmsJobKind::FirmwareObject,
                "existing-job",
            )
            .await
            .expect("persist the existing firmware job");
            for _ in endpoints {
                mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
                    &unexpected_node_id,
                    "new-job",
                )))
                .await;
            }

            let results = ComputeTrayManager::update_firmware(
                &backend,
                endpoints,
                r#"{"Id":"fw-json"}"#,
                &[ComputeTrayComponent::Bmc],
                &firmware_update_options(),
            )
            .await
            .expect("return per-endpoint firmware results");

            assert_eq!(results.len(), endpoints.len(), "{scenario}");
            let rejected = &results[0];
            assert_eq!(rejected.bmc_ip, endpoint.bmc_ip, "{scenario}");
            assert_eq!(rejected.bmc_mac, endpoint.bmc_mac, "{scenario}");
            assert!(!rejected.success, "{scenario}");
            assert_eq!(
                rejected.error.as_deref(),
                Some(expected_error.as_str()),
                "{scenario}"
            );
            assert_eq!(rejected.backend_job_id, None, "{scenario}");

            assert_eq!(
                backend.firmware_jobs.lock().unwrap().get(&endpoint.bmc_mac),
                Some(&existing_jobs),
                "{scenario}"
            );
            assert_eq!(
                db::direct_dispatch_rms_job::get(
                    &pool,
                    endpoint.bmc_mac,
                    RmsJobKind::FirmwareObject,
                )
                .await
                .expect("reload the existing firmware job")
                .as_deref(),
                Some("existing-job"),
                "{scenario}"
            );

            let calls = mock.apply_firmware_object_calls().await;
            assert_eq!(calls.len(), endpoints.len() - 1, "{scenario}");
            if let Some(peer) = endpoints.get(1) {
                // The only dispatched update belongs to the later, valid MAC.
                // Its new job must not replace the rejected MAC's existing job.
                let healthy = &results[1];
                assert_eq!(healthy.bmc_ip, peer.bmc_ip, "{scenario}");
                assert_eq!(healthy.bmc_mac, peer.bmc_mac, "{scenario}");
                assert!(healthy.success, "{scenario}");
                assert_eq!(healthy.error, None, "{scenario}");
                assert_eq!(
                    healthy.backend_job_id.as_deref(),
                    Some("new-job"),
                    "{scenario}"
                );

                let call = &calls[0];
                assert_eq!(call.rack_id, rack_id.to_string(), "{scenario}");
                let nodes = &call.nodes.as_ref().expect("firmware request nodes").nodes;
                let [node] = nodes.as_slice() else {
                    panic!("{scenario}: expected only the healthy node");
                };
                assert_eq!(node.node_id, ct2.to_string(), "{scenario}");
                let interface = node
                    .bmc_endpoint
                    .as_ref()
                    .expect("BMC endpoint")
                    .interface
                    .as_ref()
                    .expect("BMC interface");
                assert_eq!(interface.ip_address, CT_IP_2, "{scenario}");
                assert_eq!(interface.mac_address, CT_MAC_2, "{scenario}");

                assert_eq!(
                    backend.firmware_jobs.lock().unwrap().get(&peer.bmc_mac),
                    Some(&vec![RmsTrackedFirmwareJob::FirmwareObject(
                        "new-job".into()
                    )]),
                    "{scenario}"
                );
                assert_eq!(
                    db::direct_dispatch_rms_job::get(
                        &pool,
                        peer.bmc_mac,
                        RmsJobKind::FirmwareObject,
                    )
                    .await
                    .expect("reload the healthy endpoint's firmware job")
                    .as_deref(),
                    Some("new-job"),
                    "{scenario}"
                );
            }
        }
    }

    #[carbide_macros::sqlx_test]
    async fn ct_power_control_success(pool: sqlx::PgPool) {
        use carbide_redfish::libredfish::test_support::RedfishSim;

        use crate::component_manager::{
            RmsComponentClients, build_component_manager_with_rms_clients,
        };
        use crate::config::ComponentManagerConfig;

        let (updates, _, rack_id, ct1, ct2) = make_compute_tray_backend(&pool).await;
        let mock = Arc::new(MockRmsApi::new());
        let backend = build_component_manager_with_rms_clients(
            &ComponentManagerConfig {
                compute_tray_backend: ComputeTrayBackend::Rms,
                nv_switch_backend: NvSwitchBackend::Mock,
                power_shelf_backend: PowerShelfBackend::Mock,
                ..Default::default()
            },
            rack_profile_config(),
            Some(RmsComponentClients {
                power: mock.clone(),
                default_client: updates.clone(),
            }),
            None,
            Some(pool),
            Some(Arc::new(RedfishSim::default())),
            None,
            carbide_instrument::Instrumentation::noop(),
        )
        .await
        .unwrap()
        .compute_tray;
        let eps = vec![
            make_ct_endpoint(CT_IP_1, CT_MAC_1),
            make_ct_endpoint(CT_IP_2, CT_MAC_2),
        ];
        for (action, expected_operation) in [
            (PowerAction::On, rms::PowerOperation::On),
            (
                PowerAction::GracefulRestart,
                rms::PowerOperation::GracefulRestart,
            ),
            (PowerAction::ForceRestart, rms::PowerOperation::ForceRestart),
        ] {
            let previous_calls = mock.batch_set_power_state_calls().await.len();
            for id in [ct1, ct2] {
                mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_ok(
                    &id.to_string(),
                )))
                .await;
            }

            let results = backend.power_control(&eps, action).await.unwrap();

            assert_eq!(results.len(), 2, "{action:?}");
            assert!(results.iter().all(|result| result.success), "{action:?}");

            let calls = mock.batch_set_power_state_calls().await;
            assert_eq!(calls.len(), previous_calls + 2, "{action:?}");
            for (call, id) in calls[previous_calls..].iter().zip([ct1, ct2]) {
                assert_eq!(call.operation, expected_operation as i32, "{action:?}");
                let dev = &call.nodes.as_ref().unwrap().nodes[0];
                assert_eq!(dev.node_id, id.to_string());
                assert_eq!(dev.rack_id, rack_id.to_string());
                assert_descriptor_node(dev, ROLE_COMPUTE);
                assert!(dev.bmc_endpoint.is_some());
                assert!(dev.host_endpoint.is_none());
            }
        }
        assert!(updates.batch_set_power_state_calls().await.is_empty());

        updates
            .enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
                "firmware-job",
                rms::JobExecutionState::Running,
            )))
            .await;
        backend
            .get_firmware_job_status(eps[0].bmc_ip, eps[0].bmc_mac, "firmware-job")
            .await
            .unwrap();
        assert_eq!(updates.get_job_status_calls().await.len(), 1);
        assert!(mock.get_job_status_calls().await.is_empty());
    }

    #[carbide_macros::sqlx_test]
    async fn ct_graceful_restart_failure_does_not_force_reset(pool: sqlx::PgPool) {
        let (mock, backend, _, ct1, _) = make_compute_tray_backend(&pool).await;
        mock.enqueue_batch_set_power_state(Ok(MockRmsApi::batch_set_power_state_fail(
            &ct1.to_string(),
            "graceful restart rejected",
        )))
        .await;

        let results = ComputeTrayManager::power_control(
            &backend,
            &[make_ct_endpoint(CT_IP_1, CT_MAC_1)],
            PowerAction::GracefulRestart,
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 1);
        assert!(!results[0].success);
        assert!(
            results[0]
                .error
                .as_deref()
                .unwrap()
                .contains("graceful restart rejected")
        );
        let calls = mock.batch_set_power_state_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].operation,
            rms::PowerOperation::GracefulRestart as i32
        );
    }

    #[carbide_macros::sqlx_test]
    async fn ct_update_firmware_success(pool: sqlx::PgPool) {
        let (mock, backend, rack_id, ct1, _) = make_compute_tray_backend(&pool).await;
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &ct1.to_string(),
            "ct-job-1",
        )))
        .await;

        let eps = vec![make_ct_endpoint(CT_IP_1, CT_MAC_1)];
        let results = ComputeTrayManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[ComputeTrayComponent::Bmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        assert!(results[0].success);

        let calls = mock.apply_firmware_object_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].rack_id, rack_id.to_string());
        let filters = component_filters_for(&calls[0]);
        assert_eq!(filters, &["BMC".to_owned()]);
        let dev0 = &calls[0].nodes.as_ref().unwrap().nodes[0];
        assert_descriptor_node(dev0, ROLE_COMPUTE);

        let jobs = backend.firmware_jobs.lock().unwrap();
        assert_eq!(
            jobs.get(&CT_MAC_1.parse::<MacAddress>().unwrap()),
            Some(&vec![RmsTrackedFirmwareJob::FirmwareObject(
                "ct-job-1".to_string()
            )])
        );
    }

    #[carbide_macros::sqlx_test]
    async fn ct_update_firmware_pre_ingestion_dispatches_via_expected_rack(pool: sqlx::PgPool) {
        // No machine row and no live racks row: the RMS identity must resolve
        // entirely from the expected inventory, with the node id synthesized
        // from the BMC MAC.
        let rack_id = RackId::new(uuid::Uuid::new_v4().to_string());
        let mut txn = pool.txn_begin().await.unwrap();
        seed_pre_ingestion_compute_tray(&mut txn, CT_MAC_1, &rack_id, false).await;
        txn.commit().await.unwrap();

        let mock = Arc::new(MockRmsApi::new());
        let backend = RmsBackend::new(
            mock.clone(),
            Some(mock.clone()),
            pool.clone(),
            Arc::new(rack_profile_config()),
            true,
            carbide_instrument::Instrumentation::noop(),
        );

        let bmc_mac: MacAddress = CT_MAC_1.parse().unwrap();
        // Row-less trays use the BMC MAC directly as the RMS node id.
        let node_id = bmc_mac.to_string();
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &node_id,
            "ct-pre-job-1",
        )))
        .await;

        // No machine row exists for CT_IP_1, so update_firmware falls back to the
        // expected inventory keyed by BMC MAC.
        let eps = vec![make_ct_endpoint(CT_IP_1, CT_MAC_1)];
        let results = ComputeTrayManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[ComputeTrayComponent::Bmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        assert!(results[0].success);
        assert_eq!(results[0].backend_job_id.as_deref(), Some("ct-pre-job-1"));

        let calls = mock.apply_firmware_object_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].rack_id, rack_id.to_string());
        assert_eq!(calls[0].config_json, r#"{"Id":"fw-json"}"#);
        let dev0 = &calls[0].nodes.as_ref().unwrap().nodes[0];
        assert_eq!(dev0.node_id, node_id);
        assert_descriptor_node(dev0, ROLE_COMPUTE);
        assert!(dev0.bmc_endpoint.is_some());

        // In-memory tracking is keyed by MAC even without a machine row.
        let jobs = backend.firmware_jobs.lock().unwrap();
        assert_eq!(
            jobs.get(&bmc_mac),
            Some(&vec![RmsTrackedFirmwareJob::FirmwareObject(
                "ct-pre-job-1".to_string()
            )])
        );
    }

    #[carbide_macros::sqlx_test]
    async fn ct_update_firmware_pre_ingestion_without_expected_rack_errors(pool: sqlx::PgPool) {
        // A MAC with no rack-scale expected record has no descriptor to build,
        // so the backend reports an error rather than dispatching to RMS.
        let mock = Arc::new(MockRmsApi::new());
        let backend = RmsBackend::new(
            mock.clone(),
            Some(mock.clone()),
            pool.clone(),
            Arc::new(rack_profile_config()),
            true,
            carbide_instrument::Instrumentation::noop(),
        );

        let eps = vec![make_ct_endpoint(CT_IP_1, CT_MAC_1)];
        let results = ComputeTrayManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[ComputeTrayComponent::Bmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        assert!(!results[0].success);
        assert!(
            results[0]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("expected inventory"))
        );
        assert!(mock.apply_firmware_object_calls().await.is_empty());
    }

    #[carbide_macros::sqlx_test]
    async fn ct_firmware_status_tracks_job(pool: sqlx::PgPool) {
        let (mock, backend, _, ct1, _) = make_compute_tray_backend(&pool).await;
        mock.enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(
            &ct1.to_string(),
            "ct-job-status",
        )))
        .await;

        let eps = vec![make_ct_endpoint(CT_IP_1, CT_MAC_1)];
        ComputeTrayManager::update_firmware(
            &backend,
            &eps,
            r#"{"Id":"fw-json"}"#,
            &[ComputeTrayComponent::Bmc],
            &firmware_update_options(),
        )
        .await
        .unwrap();

        mock.enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
            "ct-job-status",
            rms::JobExecutionState::Completed,
        )))
        .await;

        let statuses = ComputeTrayManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert_eq!(statuses[0].state, FirmwareState::Completed);
        assert!(statuses[0].error.is_none());

        mock.enqueue_get_job_status(Err(
            tonic::Status::not_found("firmware job not found").into()
        ))
        .await;

        let statuses = ComputeTrayManager::get_firmware_status(&backend, &eps)
            .await
            .unwrap();

        assert_eq!(statuses[0].state, FirmwareState::Failed);

        assert!(
            statuses[0]
                .error
                .as_deref()
                .is_some_and(|error| error.contains("ct-job-status"))
        );
    }
}
