// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::fmt::Debug;
use std::net::IpAddr;

use carbide_secrets::credentials::Credentials;
use mac_address::MacAddress;
use model::component_manager::{
    ConfigureSwitchCertificateState, FirmwareState, NvSwitchComponent, PowerAction,
};
use model::rack_type::RackHardwareTopology;
use model::switch::FabricManagerStatus;

use crate::component_common::{BmcOperationResult, ComponentPowerStateResult, PowerStateSource};
use crate::error::ComponentManagerError;
use crate::firmware_inventory::{ComponentFirmwareInventoryResult, FirmwareInventorySource};
use crate::firmware_jobs::{ComponentFirmwareJobsResult, FirmwareJobSource};
use crate::types::FirmwareUpdateOptions;

/// Selects which `NvSwitchManager` backend is used
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Nsm,
    #[default]
    Rms,
    Mock,
}

impl std::fmt::Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Nsm => f.write_str("nsm"),
            Self::Rms => f.write_str("rms"),
            Self::Mock => f.write_str("mock"),
        }
    }
}

/// Backend observation of a switch OS password-rotation job.
///
/// This describes the backend job, not the credential state observed on the
/// switch. In particular, `NotFound` does not prove that the password mutation
/// was never accepted or did not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchPasswordRotationState {
    /// The backend cannot currently resolve the job. This does not establish
    /// the mutation outcome; callers must retain or fail the staged target
    /// according to their recovery policy.
    NotFound,

    /// The backend returned a job state that cannot be classified.
    Unknown,

    /// The backend accepted the job and it has not reached a terminal state.
    Pending,

    /// The backend reports that the password mutation completed successfully.
    /// Callers may still need to promote and verify the staged credential.
    Completed,

    /// The backend reports that the job terminated unsuccessfully.
    Failed,
}

/// Physical network identifiers for an NV-Switch, used to register with and
/// operate against the configured backend service.
#[derive(Debug, Clone)]
pub struct SwitchEndpoint {
    pub bmc_ip: IpAddr,
    pub bmc_mac: MacAddress,
    pub nvos_ip: IpAddr,
    pub nvos_mac: MacAddress,
    pub bmc_credentials: Credentials,
    pub nvos_credentials: Credentials,
    /// Fully qualified NVOS hostname from `machine_interfaces` (TLS SNI).
    pub nvos_host_name: Option<String>,
}

/// NVOS endpoint used to install and bind switch certificate material.
///
/// # Examples
///
/// ```
/// use std::net::{IpAddr, Ipv4Addr};
///
/// use carbide_secrets::credentials::Credentials;
/// use component_manager::nv_switch_manager::SwitchCertificateEndpoint;
/// use mac_address::MacAddress;
///
/// let endpoint = SwitchCertificateEndpoint {
///     bmc_mac: MacAddress::new([0x02, 0, 0, 0, 0, 1]),
///     nvos_ip: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
///     nvos_mac: MacAddress::new([0x02, 0, 0, 0, 0, 2]),
///     nvos_credentials: Credentials::new("admin", "password"),
///     nvos_host_name: Some("switch.example.com".to_string()),
/// };
/// assert_eq!(
///     endpoint.nvos_host_name.as_deref(),
///     Some("switch.example.com")
/// );
/// ```
#[derive(Debug, Clone)]
pub struct SwitchCertificateEndpoint {
    /// BMC MAC used only to resolve the switch's persisted RMS identity.
    pub bmc_mac: MacAddress,

    /// NVOS address used by RMS to install certificate material.
    pub nvos_ip: IpAddr,

    /// NVOS interface identity included in the RMS node description.
    pub nvos_mac: MacAddress,

    /// NVOS credentials used by RMS for certificate installation.
    pub nvos_credentials: Credentials,

    /// Fully qualified NVOS hostname used for TLS SNI when available.
    pub nvos_host_name: Option<String>,
}

/// A switch's operation result, retaining typed errors until the caller maps them.
#[derive(Debug)]
pub struct SwitchComponentResult {
    /// Identifies the switch independently of the result's position in a batch.
    pub bmc_mac: MacAddress,
    /// Whether this call succeeded for the switch; queued work may still be running.
    pub success: bool,
    /// Failure details, including whether submission may have accepted work.
    pub error: Option<ComponentManagerError>,
}

/// One switch's factory-reset submission result and optional backend batch reference.
#[derive(Debug)]
pub struct SwitchResetResponse {
    /// Per-switch result, identified by BMC MAC. Success means accepted and its
    /// job reference recorded, not completed.
    pub result: SwitchComponentResult,
    /// Opaque batch job reference for aggregate status queries, when available.
    /// Retained even when the switch was rejected or recording its reference failed.
    /// Its presence alone does not establish that this switch's reset was accepted.
    pub parent_job_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SwitchFirmwareUpdateStatus {
    pub bmc_mac: MacAddress,
    pub state: FirmwareState,
    pub target_version: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SwitchSlotAndTrayResult {
    pub bmc_mac: MacAddress,
    pub slot_number: Option<i32>,
    pub tray_index: Option<i32>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigureSwitchCertificateJobStatus {
    pub state: ConfigureSwitchCertificateState,
    pub error: Option<String>,
    /// Node failure details when RMS reports a failed job.
    pub failure: Option<model::component_manager::SwitchCertificateFailure>,
}

/// Aggregate lifecycle state for a switch mTLS-disable job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchMtlsDisableState {
    /// The parent job or at least one target switch has not completed.
    Pending,

    /// The parent job and every target switch completed successfully.
    Completed,

    /// The parent job or at least one target switch failed.
    Failed,
}

/// Backend observation of a switch mTLS-disable job and its target switches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchMtlsDisableJobStatus {
    /// Aggregate state across the parent operation and every target switch.
    pub state: SwitchMtlsDisableState,

    /// Backend-supplied failure details when [`SwitchMtlsDisableState::Failed`] is returned.
    /// This is `None` for pending and successful jobs.
    pub error: Option<String>,
}

/// Backend observation of a ScaleUp Fabric Manager configuration job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScaleUpFabricManagerJobStatus {
    /// The job remains queued or running.
    Pending { description: String },

    /// The desired fabric configuration completed successfully.
    Completed,

    /// The job terminated unsuccessfully.
    Failed { error: Option<String> },

    /// The backend returned an execution state that cannot be classified.
    Unknown { execution_state: i32 },
}

/// Application-level result reported by a ScaleUp Fabric status operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleUpFabricResponseStatus {
    /// The backend completed the operation successfully.
    Success,

    /// The backend completed the operation with a failure result.
    Failure,

    /// The backend returned an unspecified or unrecognized result code.
    Unknown(i32),
}

/// Observed ScaleUp Fabric state for one switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaleUpFabricSwitchStatus {
    /// Backend node identifier for the switch.
    pub node_id: String,

    /// Whether the ScaleUp Fabric cluster is enabled on this switch.
    pub enabled: bool,

    /// Backend-provided inspection failure details.
    pub error_message: String,
}

/// Result of inspecting the ScaleUp Fabric configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaleUpFabricStatus {
    /// Application-level result of the inspection.
    pub status: ScaleUpFabricResponseStatus,

    /// Per-switch observations, absent when the backend returned no fabric status.
    pub switches: Option<Vec<ScaleUpFabricSwitchStatus>>,

    /// Backend-provided operation failure details.
    pub error_message: String,
}

/// Result of reading per-switch Fabric Manager service status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaleUpFabricServiceStatuses {
    /// Application-level result of the batch operation.
    pub status: ScaleUpFabricResponseStatus,

    /// Normalized per-switch observations keyed by backend node identifier.
    pub service_statuses: HashMap<String, FabricManagerStatus>,
}

/// Aggregate lifecycle state for a switch factory-reset job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchFactoryResetState {
    /// The parent job or at least one target switch has not completed.
    Pending,

    /// The parent job and every target switch completed successfully.
    Completed,

    /// The parent job or at least one target switch failed.
    Failed,
}

/// Backend observation of a switch factory-reset job and its target switches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchFactoryResetJobStatus {
    /// Aggregate state across the parent operation and every target switch.
    pub state: SwitchFactoryResetState,

    /// Backend-supplied failure details when [`SwitchFactoryResetState::Failed`] is returned.
    /// This is `None` for pending and successful jobs.
    pub error: Option<String>,
}

/// Observed lifecycle of a component reset, independent of backend job identifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentResetState {
    /// The backend accepted the reset but has not started executing it.
    Queued,
    /// The reset has started and has not completed.
    InProgress,
    /// All reset work completed successfully.
    Completed,
    /// The backend reports a terminal failure with its diagnostic details.
    Failed(String),
}

/// Observed reset state for one device and action.
#[derive(Debug)]
pub struct ComponentResetStatus {
    /// BMC MAC of the device whose reset was observed.
    pub bmc_mac: MacAddress,
    /// Observed state of this device's reset, or an error retrieving that state.
    pub state: Result<ComponentResetState, ComponentManagerError>,
}

/// Backend trait for NV-Switch management operations.
///
/// Implementations receive physical endpoint information (BMC + NVOS IPs/MACs)
/// and handle registration with the backend service internally. The
/// service-generated UUID is used for the actual operation and never exposed
/// to the caller; results are keyed by the BMC MAC (`bmc_mac`, or `mac_address`
/// for power and firmware observations).
///
/// Password rotation is split into capability discovery, submission, and
/// observation. This keeps backend-specific job handling here while leaving
/// convergence persistence to the orchestration layer.
#[async_trait::async_trait]
pub trait NvSwitchManager: Send + Sync + Debug + 'static {
    fn name(&self) -> &str;

    /// Reset management controllers in input order, preserving per-endpoint failures.
    /// Success reports command acceptance, not verified controller recovery.
    /// Supported backends delegate to Core until they implement native BMC reset.
    /// Receives BMC and NVOS endpoints and credentials, including before ingestion.
    /// Core uses only the BMC fields; backends may use NVOS for controller recovery.
    /// An unavailable Core dependency returns `Unsupported` before controller I/O.
    async fn reset_bmc(
        &self,
        _endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<BmcOperationResult>, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "BMC reset is not supported by the {} backend",
            self.name()
        )))
    }

    /// Identifies the source when `get_power_state` supports fresh, passive reads.
    /// `None` means callers must reject passive reads before fetching credentials
    /// or invoking a getter without that capability, such as NSM or mock.
    fn power_state_source(&self) -> Option<PowerStateSource> {
        None
    }

    /// Identifies passive job reads. `None` means callers report
    /// [`ComponentManagerError::Unsupported`]; `get_firmware_status` serves executors
    /// and does not provide this passive contract.
    fn firmware_job_source(&self) -> Option<FirmwareJobSource> {
        None
    }

    /// Observes known jobs in the supplied MAC order, including repeated MACs,
    /// without registering devices, submitting work, advancing staged updates,
    /// or writing tracking. Missing tracking, missing jobs, and read failures
    /// remain distinct; one job's failure must preserve its peers and staged work.
    /// Accepts BMC MACs only; job tracking needs no hardware credentials or inventory.
    /// Unsupported backends return [`ComponentManagerError::Unsupported`] without I/O.
    /// Implementations document admission/deadline bounds and return
    /// [`ComponentManagerError::InvalidArgument`] for excess input.
    async fn get_firmware_jobs(
        &self,
        _macs: &[MacAddress],
    ) -> Result<Vec<ComponentFirmwareJobsResult>, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "passive firmware jobs are not supported by the {} backend",
            self.name()
        )))
    }

    /// Identifies a backend that can read firmware inventory without registering
    /// devices or advancing updates. `None` means callers must skip credential
    /// lookup and report [`ComponentManagerError::Unsupported`]; existing update/status
    /// methods are not substitutes.
    fn firmware_inventory_source(&self) -> Option<FirmwareInventorySource> {
        None
    }

    /// Reads each endpoint's firmware inventory in caller order, preserving repeated
    /// endpoints and inventory members. Member errors must not discard healthy peers.
    /// Versions describe backend observations, not proof of an active image.
    /// Whole-call failures use [`ComponentManagerError`], including `Unsupported`
    /// without I/O for backends lacking this capability and `InvalidArgument` for
    /// oversized input. Collection/member failures stay nested in their endpoint result.
    async fn get_firmware_inventory(
        &self,
        _endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<ComponentFirmwareInventoryResult>, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "firmware inventory is not supported by the {} backend",
            self.name()
        )))
    }

    /// Reports whether this backend supports OS password rotation.
    ///
    /// `false` means callers must not submit rotation work. `true` means an
    /// unchanged request from the current password to the target password is
    /// safe to repeat: a backend must either apply the target or recognize that
    /// the target is already active. The default keeps existing backends
    /// disabled until they implement this contract.
    fn supports_password_rotation(&self) -> bool {
        false
    }

    fn supports_firmware_object_json(&self) -> bool {
        false
    }

    async fn power_control(
        &self,
        endpoints: &[SwitchEndpoint],
        action: PowerAction,
    ) -> Result<Vec<SwitchComponentResult>, ComponentManagerError>;

    async fn queue_firmware_updates(
        &self,
        endpoints: &[SwitchEndpoint],
        bundle_version: &str,
        components: &[NvSwitchComponent],
        options: &FirmwareUpdateOptions,
    ) -> Result<Vec<SwitchComponentResult>, ComponentManagerError>;

    /// Returns status for firmware jobs known to the backend.
    ///
    /// An endpoint may be omitted when the backend does not track a firmware job for it.
    async fn get_firmware_status(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<SwitchFirmwareUpdateStatus>, ComponentManagerError>;

    async fn list_firmware_bundles(&self) -> Result<Vec<String>, ComponentManagerError>;

    async fn get_slot_and_tray(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<SwitchSlotAndTrayResult>, ComponentManagerError>;

    /// Reads power observations in endpoint order, identified by each switch's
    /// BMC MAC. Per-switch absence and errors are represented in each result;
    /// an error preparing the request can fail the whole call.
    async fn get_power_state(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<ComponentPowerStateResult>, ComponentManagerError>;
    /// Submit certificate configuration for a managed or expected switch.
    /// Identity and endpoint resolution errors are returned before submission.
    async fn configure_switch_certificate(
        &self,
        endpoint: &SwitchEndpoint,
        domain_name: Option<&str>,
        services: Option<&[i32]>,
    ) -> Result<String, ComponentManagerError>;

    /// Submits asynchronous certificate configuration for all `endpoints`.
    ///
    /// `endpoints` must be non-empty. A successful submission returns before
    /// certificate configuration completes and provides a non-empty, opaque
    /// parent job ID. Callers must pass that ID to
    /// [`Self::get_configure_switch_certificate_job_status`] until the batch
    /// reaches a terminal state. A present `domain_name` is passed to the
    /// backend unchanged; `None` omits the domain. `services` contains backend
    /// service identifiers, including duplicates, in slice order. `None` and an
    /// empty slice request no explicit service bindings.
    ///
    /// A submission error does not establish that automatic resubmission is
    /// safe unless it is [`ComponentManagerError::RejectedBeforeDispatch`] or
    /// [`ComponentManagerError::Unsupported`]. Dispatch failures, failed
    /// aggregate responses, and responses without a durable job ID return
    /// [`ComponentManagerError::OperationOutcomeUnknown`]. A failed aggregate
    /// can include a parent job ID covering only the accepted targets, so its
    /// diagnostic retains that ID without reporting complete-batch acceptance.
    /// Callers must not resubmit after an unknown outcome until reconciliation
    /// establishes that retry is safe. The default implementation returns
    /// [`ComponentManagerError::Unsupported`].
    async fn batch_configure_switch_certificate(
        &self,
        _endpoints: &[SwitchCertificateEndpoint],
        _domain_name: Option<&str>,
        _services: Option<&[i32]>,
    ) -> Result<String, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(
            "rack-wide switch certificate configuration is not supported by this backend"
                .to_string(),
        ))
    }

    /// Returns the aggregate state of a submitted certificate batch.
    ///
    /// [`ConfigureSwitchCertificateState::Started`] and
    /// [`ConfigureSwitchCertificateState::InProgress`] are non-terminal.
    /// [`ConfigureSwitchCertificateState::Completed`] and
    /// [`ConfigureSwitchCertificateState::Failed`] are terminal. Observation
    /// errors do not establish that resubmitting the certificate batch is safe.
    /// [`ComponentManagerError::NotFound`] means the submitted job can no longer
    /// be observed and the current workflow cannot continue.
    async fn get_configure_switch_certificate_job_status(
        &self,
        job_id: &str,
    ) -> Result<ConfigureSwitchCertificateJobStatus, ComponentManagerError>;

    /// Submits asynchronous switch factory-default resets for `endpoints`.
    ///
    /// This destructive operation wipes switch operating-system configuration, reboots
    /// each switch, and completes after the default login is reachable again. It
    /// preserves the factory default password. `tls_server_domain` selects the NVL
    /// certificate domain shared by all targets. When it is absent, the selected
    /// backend uses its configured default. Returns one result per endpoint,
    /// identified by BMC MAC; result order is unspecified. Success means accepted
    /// and its job reference recorded, not completed. Accepted jobs replace the
    /// device's NVOS reset reference.
    /// Available parent job IDs can be passed to
    /// [`Self::get_switch_factory_reset_job_status`]. Submission does not wait for
    /// the switches to reboot or become reachable. Invalid or rejected targets do
    /// not prevent valid targets from being submitted.
    ///
    /// `endpoints` must contain at least one switch. Backends that support this
    /// operation return [`ComponentManagerError::InvalidArgument`] for an empty slice
    /// without dispatching work.
    ///
    /// If dispatch may have reached the backend but no job ID is available, the
    /// switch's result contains [`ComponentManagerError::OperationOutcomeUnknown`].
    /// An outer error applies to every endpoint. Callers must not automatically
    /// resubmit this destructive operation. The default implementation returns
    /// [`ComponentManagerError::Unsupported`].
    async fn batch_reset_switch_factory_default(
        &self,
        _endpoints: &[SwitchEndpoint],
        _tls_server_domain: Option<&str>,
    ) -> Result<Vec<SwitchResetResponse>, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "switch factory reset is not supported by the {} backend",
            self.name()
        )))
    }

    /// Directly dispatches SDN resets for valid endpoints in one backend batch.
    ///
    /// Returns one result per endpoint, identified by BMC MAC; result order is
    /// unspecified. Success means the backend accepted that switch and its parent
    /// job reference was recorded. Resolution or submission errors for one switch
    /// do not prevent dispatching other switches.
    /// `domain_name` selects the NVL certificate domain; omission uses the RMS default.
    /// Empty endpoints are invalid. Rejected or ambiguous submissions preserve the
    /// previous reference. Ambiguous submissions must not be retried automatically.
    /// An outer error applies to every endpoint, such as an unavailable identity database.
    async fn batch_reset_sdn_factory_default(
        &self,
        _endpoints: &[SwitchEndpoint],
        _domain_name: Option<&str>,
    ) -> Result<Vec<SwitchResetResponse>, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "component reset is not supported by the {} backend",
            self.name()
        )))
    }

    /// Observes stored SDN reset references by BMC MAC without credentials.
    /// Returns one result per requested MAC; result order is unspecified.
    /// This is the latest successfully recorded accepted job, which may precede a
    /// failed or ambiguous submission attempt. No reference returns `NotFound`; a
    /// missing RMS job returns `OperationOutcomeUnknown`. The switch's child job
    /// determines its state independently of other targets in the same batch.
    /// Ingested switches are matched by their current NICo IDs; pre-ingestion jobs
    /// are matched by BMC MAC even after ingestion. A missing or ambiguous child is
    /// `OperationOutcomeUnknown`, including when a replaced NICo ID no longer matches.
    /// Per-device observation errors are returned in `state`; a shared identity
    /// lookup failure is an outer error that applies to every requested MAC.
    async fn get_sdn_factory_reset_status(
        &self,
        _bmc_macs: &[MacAddress],
    ) -> Result<Vec<ComponentResetStatus>, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "component reset status is not supported by the {} backend",
            self.name()
        )))
    }

    /// Observes stored NVOS factory-reset references by BMC MAC without credentials.
    ///
    /// Uses the same per-device identity, child-job, and error semantics as
    /// [`Self::get_sdn_factory_reset_status`], looking up only NVOS reset references.
    /// Completion means the backend observed factory-default login after reboot.
    /// The default implementation returns [`ComponentManagerError::Unsupported`].
    async fn get_nvos_factory_reset_status(
        &self,
        _bmc_macs: &[MacAddress],
    ) -> Result<Vec<ComponentResetStatus>, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "NVOS factory-reset status is not supported by the {} backend",
            self.name()
        )))
    }

    /// Returns the aggregate state for a submitted switch factory-reset job.
    ///
    /// [`SwitchFactoryResetState::Completed`] requires the parent operation and every
    /// target switch to complete. [`SwitchFactoryResetState::Failed`] is also terminal
    /// and carries backend failure details in [`SwitchFactoryResetJobStatus::error`].
    /// A missing or unrecognized job observation cannot establish whether the reset
    /// ran and returns [`ComponentManagerError::OperationOutcomeUnknown`]. Other
    /// observation errors also do not establish that resubmission is safe. The default
    /// implementation returns [`ComponentManagerError::Unsupported`].
    async fn get_switch_factory_reset_job_status(
        &self,
        _job_id: &str,
    ) -> Result<SwitchFactoryResetJobStatus, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "switch factory-reset job status is not supported by the {} backend",
            self.name()
        )))
    }

    /// Submits asynchronous removal of existing mTLS bindings for `services` on
    /// `endpoints`.
    ///
    /// The backend resets the bindings without requiring a working switch API
    /// endpoint, so stale client-CA trust cannot block recovery. `endpoints` must
    /// contain at least one switch and `services` must be non-empty.
    /// `services` contains backend service identifiers. A successful submission
    /// returns a non-empty, opaque job ID for
    /// [`Self::get_disable_switch_mtls_job_status`].
    ///
    /// A failure to prepare the request returns
    /// [`ComponentManagerError::RejectedBeforeDispatch`], which establishes that no
    /// work was dispatched. This includes an empty `endpoints` or `services` slice
    /// and an unresolved switch identity. The default implementation returns
    /// [`ComponentManagerError::Unsupported`], which also guarantees that no work
    /// was dispatched.
    ///
    /// If dispatch may have reached the backend but no job ID is available, or the
    /// backend reports the batch as failed, the implementation returns
    /// [`ComponentManagerError::OperationOutcomeUnknown`]. A failed batch can
    /// include a parent job ID covering only the accepted switches, so its
    /// diagnostic retains that ID without reporting complete-batch acceptance.
    /// Callers must not automatically resubmit after an unknown outcome.
    async fn batch_disable_switch_mtls(
        &self,
        _endpoints: &[SwitchEndpoint],
        _services: &[i32],
    ) -> Result<String, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "switch mTLS disable is not supported by the {} backend",
            self.name()
        )))
    }

    /// Returns the aggregate state for a submitted switch mTLS-disable job.
    ///
    /// [`SwitchMtlsDisableState::Completed`] requires the parent operation and every
    /// target switch to complete. [`SwitchMtlsDisableState::Failed`] is also terminal
    /// and carries backend failure details in [`SwitchMtlsDisableJobStatus::error`].
    /// A missing or unrecognized job observation cannot establish whether the
    /// operation ran and returns [`ComponentManagerError::OperationOutcomeUnknown`].
    /// The default implementation returns [`ComponentManagerError::Unsupported`].
    async fn get_disable_switch_mtls_job_status(
        &self,
        _job_id: &str,
    ) -> Result<SwitchMtlsDisableJobStatus, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "switch mTLS-disable job status is not supported by the {} backend",
            self.name()
        )))
    }

    /// Submits the desired rack-level ScaleUp Fabric Manager configuration.
    ///
    /// A successful submission returns a non-empty, opaque job ID. If the backend may
    /// have accepted the request but does not return a durable job ID, the
    /// implementation returns [`ComponentManagerError::OperationOutcomeUnknown`]. The
    /// default implementation returns [`ComponentManagerError::Unsupported`].
    async fn configure_scale_up_fabric_manager(
        &self,
        _endpoints: &[SwitchEndpoint],
        _topology: RackHardwareTopology,
    ) -> Result<String, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "scale-up fabric manager configuration is not supported by the {} backend",
            self.name()
        )))
    }

    /// Returns the latest observation for a ScaleUp Fabric Manager job.
    ///
    /// `None` means the backend cannot find the requested job. The default
    /// implementation returns [`ComponentManagerError::Unsupported`].
    async fn get_scale_up_fabric_manager_job_status(
        &self,
        _job_id: &str,
    ) -> Result<Option<ScaleUpFabricManagerJobStatus>, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "scale-up fabric manager job status is not supported by the {} backend",
            self.name()
        )))
    }

    /// Reads the primary and enabled state observed for the submitted fabric.
    ///
    /// The default implementation returns [`ComponentManagerError::Unsupported`].
    async fn get_scale_up_fabric_status(
        &self,
        _endpoints: &[SwitchEndpoint],
    ) -> Result<ScaleUpFabricStatus, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "scale-up fabric status is not supported by the {} backend",
            self.name()
        )))
    }

    /// Reads per-switch Fabric Manager service status for persistence by NICo.
    ///
    /// The default implementation returns [`ComponentManagerError::Unsupported`].
    async fn batch_get_scale_up_fabric_service_status(
        &self,
        _endpoints: &[SwitchEndpoint],
    ) -> Result<ScaleUpFabricServiceStatuses, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "scale-up fabric manager service status is not supported by the {} backend",
            self.name()
        )))
    }

    /// Converges the endpoint from its current NVOS credential to
    /// `next_password`.
    ///
    /// Implementations must make repeated identical requests safe after a
    /// controller or backend restart, including overlapping requests through
    /// different backend replicas. If the endpoint authenticates with the current
    /// password, apply the target. If it authenticates with the target, recognize
    /// convergence without applying another password change.
    ///
    /// The returned job ID can be passed to
    /// [`Self::get_password_rotation_job_status`] for an early completion
    /// observation. It is opaque and transient: callers must not derive
    /// credential state from it. Implementations must not log `next_password`
    /// or otherwise expose it outside the backend request.
    ///
    /// If dispatch may have reached the backend but no job ID is available, the
    /// implementation returns [`ComponentManagerError::OperationOutcomeUnknown`].
    /// Callers retain the exact staged current-to-target transition and retry it
    /// later. [`ComponentManagerError::RejectedBeforeDispatch`] is reserved for
    /// rejection that proves no mutation or job was accepted. The default
    /// implementation returns
    /// [`ComponentManagerError::Unsupported`].
    async fn ensure_password_rotation(
        &self,
        _endpoint: &SwitchEndpoint,
        _next_password: &str,
    ) -> Result<String, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "switch password rotation is not supported by the {} backend",
            self.name()
        )))
    }

    /// Returns the latest backend observation for a submitted rotation job.
    ///
    /// A job that cannot be resolved is returned as
    /// [`SwitchPasswordRotationState::NotFound`], not as an error. An error means
    /// no job observation was obtained and does not imply a terminal job state.
    /// The default implementation returns [`ComponentManagerError::Unsupported`].
    async fn get_password_rotation_job_status(
        &self,
        _job_id: &str,
    ) -> Result<SwitchPasswordRotationState, ComponentManagerError> {
        Err(ComponentManagerError::Unsupported(format!(
            "switch password rotation is not supported by the {} backend",
            self.name()
        )))
    }
}
