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

//! DPF SDK trait abstraction for testability.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use carbide_dpf::crds::dpus_generated::DpuStatusPhase;
use carbide_dpf::types::{
    DetachedDpfResourceObservation, DetachedDpuServiceChainDefinition,
    DetachedDpuServiceDefinition, DetachedDpuServiceInterfaceDefinition, DpfDeletePreconditions,
    DpfResourcePreconditions, DpuServiceObservation, DpuServiceVersion, HostDpfSnapshot,
    ServiceTemplateVersion, ServiceVpcChainObservation, ServiceVpcChainRequest,
    ServiceVpcNodeIdentity,
};
use carbide_dpf::{
    AstraRoutePrefixes, BmcCredentialObservation, BmcPasswordProvider, DPU_ENABLED_NODE_LABEL,
    DpfError, DpfSdk, DpuDeploymentType, DpuDeviceInfo, DpuEvent, DpuNodeInfo, DpuPhaseObservation,
    DpuWatcher, KubeRepository, ResourceLabeler, node_id_from_dpu_node_cr_name,
};
use carbide_uuid::machine::{DpuMachineId, HostMachineId};
use model::dpu_machine_update::OutdatedDpfDpu;
use model::expected_machine::ExpectedMachine;
use model::machine::{DpuMachine, ManagedHostStateSnapshot};
use model::machine_pending_action::{MachinePendingAction, MachinePendingActionKind};
use sqlx::PgPool;
use state_controller::controller::Enqueuer;
use tokio::task::JoinSet;
use tokio::time::Instant;

pub(crate) mod deployment;
pub use deployment::validate_reprovision_compatibility;

use crate::handler::is_bf4_dmi_product;
use crate::io::MachineStateControllerIO;

/// Label key used by [`CarbideDPFLabeler`] to stamp the carbide `MachineId` of
/// the DPU onto its DPUDevice. Propagates to the DPU CR via DPF.
const DPU_MACHINE_ID_LABEL: &str = carbide_dpf::DPU_MACHINE_ID_LABEL;

/// Label key used by [`CarbideDPFLabeler`] to mark a DPU device as
/// carbide-controlled. Propagates to the DPU CR.
const CONTROLLED_DEVICE_LABEL: &str = "carbide.nvidia.com/controlled.device";

/// Host BMC address on DPUDevice and DPUNode resources.
/// IPv4 uses dotted decimal; IPv6 uses eight four-digit hexadecimal groups separated by hyphens.
pub const HOST_BMC_IP_LABEL: &str = "carbide.nvidia.com/host-bmc-ip";

/// Label key used by [`CarbideDPFLabeler`] to stamp the carbide `MachineId` of
/// the host onto its DPUNode. Registration may stamp a predicted host ID;
/// host discovery replaces it with the stable ID.
pub const HOST_MACHINE_ID_LABEL: &str = "carbide.nvidia.com/host-machine-id";

/// Trait for DPF SDK operations used by Carbide.
///
/// The DPF operator owns provisioning; Carbide declares setup (deployment, devices, node),
/// reacts to watcher callbacks, and performs reprovision/force-delete.
///
/// Reboot handling is managed via the watcher's `on_reboot_required` callback.
#[cfg_attr(feature = "test-support", mockall::automock)]
#[async_trait]
pub trait DpfOperations: Send + Sync + std::fmt::Debug {
    /// Whether the startup-cached DPF version supports per-DPU BMC credential Secrets.
    fn supports_per_dpu_bmc_credentials(&self) -> bool;

    async fn observe_bmc_credential(
        &self,
        device_id: &str,
    ) -> Result<BmcCredentialObservation, DpfError>;

    async fn ensure_bmc_rotation_secret(
        &self,
        device_id: &str,
        version: u32,
        password: &str,
    ) -> Result<String, DpfError>;

    async fn set_bmc_credential_reference(
        &self,
        observation: &BmcCredentialObservation,
        secret_name: &str,
    ) -> Result<(), DpfError>;

    async fn delete_old_bmc_credential_secret(
        &self,
        device_id: &str,
        old_secret_name: &str,
        target_secret_name: &str,
    ) -> Result<(), DpfError>;

    /// Register a DPU device using the full expected-machine entry when available.
    /// The expected-machine entry contains credentials and must not be logged.
    async fn register_dpu_device(
        &self,
        info: DpuDeviceInfo,
        expected_machine: Option<ExpectedMachine>,
        deployment_type: DpuDeploymentType,
    ) -> Result<(), DpfError>;

    /// Register a DPU node.
    async fn register_dpu_node(&self, info: DpuNodeInfo) -> Result<(), DpfError>;

    /// Release the maintenance hold on a DPU node.
    async fn release_maintenance_hold(&self, node_name: &str) -> Result<(), DpfError>;

    /// Identify the held maintenance object for this DPUNode, or return
    /// `None` when the hold is absent or released.
    async fn observe_maintenance_hold(
        &self,
        node_name: &str,
    ) -> Result<Option<DpfResourcePreconditions>, DpfError>;

    /// Release the observed object revision. Its deletion satisfies this
    /// release, and a changed revision requires a new admission decision.
    async fn release_observed_maintenance_hold(
        &self,
        node_name: &str,
        observed: &DpfResourcePreconditions,
    ) -> Result<(), DpfError>;

    /// Reprovision a DPU (delete DPU CR; operator creates a new one that waits on node effect).
    async fn reprovision_dpu(&self, dpu_device_name: &str, node_name: &str)
    -> Result<(), DpfError>;

    /// Force delete a host and all its DPU resources.
    async fn force_delete_host(
        &self,
        node_id: &str,
        dpu_device_names: &[String],
    ) -> Result<(), DpfError>;

    /// Delete the host's NICo-owned BMC credential Secrets after its DPF resources drain.
    /// Returns `false` until resources and Secrets, including finalizers, are gone.
    /// Returns `true` without cleanup on DPF versions lacking per-DPU BMC credential support.
    async fn delete_host_bmc_credential_secrets(
        &self,
        node_id: &str,
        dpu_device_names: &[String],
    ) -> Result<bool, DpfError>;

    async fn bmc_credential_resources_gone(
        &self,
        node_id: &str,
        device_id: &str,
    ) -> Result<bool, DpfError>;

    async fn bmc_rotation_secret_exists(&self, secret_name: &str) -> Result<bool, DpfError>;

    /// Read a DPU phase and terminal failure details from the same CR observation.
    ///
    /// `device_id` excludes the `device-` prefix. `node_name` accepts a node ID
    /// or DPUNode CR name; one leading `node-` prefix is stripped. Deletion
    /// returns `Deleting` without failure details, even with stale status.
    /// See [`DpfSdk::get_dpu_phase_observation`] for errors when the CR or
    /// status is missing.
    async fn get_dpu_phase_observation(
        &self,
        device_id: &str,
        node_name: &str,
    ) -> Result<DpuPhaseObservation, DpfError>;

    /// Read every requested DPU phase and failure details only when one deployment owns the full
    /// set and each `Ready` DPU matches its flavor and provisioning source.
    ///
    /// `device_ids` contains distinct IDs without the `device-` prefix; these
    /// IDs are also the returned map keys, ordered lexicographically.
    /// `node_name` accepts a node ID or DPUNode CR name; one leading `node-`
    /// prefix is stripped. No partial map is returned. See
    /// [`DpfSdk::get_dpu_phase_observations_for_deployment_type`] for `None`,
    /// empty input, and error behavior.
    async fn get_dpu_phase_observations_for_deployment_type(
        &self,
        device_ids: &[String],
        node_name: &str,
        deployment_type: DpuDeploymentType,
    ) -> Result<Option<BTreeMap<String, DpuPhaseObservation>>, DpfError>;

    /// Delete source deployment DPU CRs while preserving target replacements.
    async fn delete_source_dpus_for_deployment_migration(
        &self,
        dpu_device_names: &[String],
        node_name: &str,
        source_deployment_type: DpuDeploymentType,
        target_deployment_type: DpuDeploymentType,
    ) -> Result<(), DpfError>;

    /// Check if a DPU node is waiting for external reboot.
    async fn is_reboot_required(&self, node_name: &str) -> Result<bool, DpfError>;

    /// Mark DPU node as rebooted (clear the external reboot required annotation).
    async fn reboot_complete(&self, node_name: &str) -> Result<(), DpfError>;

    /// Resolve a DPU's base hardware deployment class (BF3 or BF4).
    ///
    /// `deployment_types_for_host` refines BF3 from the host rack and DPU
    /// profile. This returns `Err` when the DMI product name is absent.
    fn deployment_type_for_dpu(
        &self,
        dpu: &DpuMachine,
        astra_nics: bool,
    ) -> Result<DpuDeploymentType, DpfError>;

    /// Check that a DPUNode's labels match the current expected labels.
    /// Returns `false` when the node exists but has stale labels.
    /// A missing DPUNode returns `true`; this does not establish resource readiness.
    async fn verify_node_labels(
        &self,
        node_name: &str,
        deployment_type: DpuDeploymentType,
    ) -> Result<bool, DpfError>;

    /// Sets the host machine ID label on an existing DPUNode.
    /// Registration can label the node with a predicted host ID; this replaces it
    /// once discovery has committed the stable ID. A missing DPUNode returns a
    /// not-found error.
    async fn set_dpu_node_host_machine_id(
        &self,
        node_name: &str,
        host_machine_id: &str,
    ) -> Result<(), DpfError>;

    /// Atomically moves a DPUNode from one deployment selector to another.
    ///
    /// A completed transfer does nothing, while a node matching neither selector
    /// is rejected.
    async fn transfer_dpu_node_deployment_labels(
        &self,
        node_name: &str,
        source_deployment_type: DpuDeploymentType,
        target_deployment_type: DpuDeploymentType,
    ) -> Result<(), DpfError>;

    /// Curated snapshot of all DPF CRs related to one host (DPUNode +
    /// DPUDevices + DPUs). `node_name` is the full DPUNode CR name.
    async fn snapshot_host(&self, node_name: &str) -> Result<HostDpfSnapshot, DpfError>;

    /// Incident-only reads of the host's DPF provisioning and service resources.
    async fn snapshot_host_overview(&self, node_name: &str) -> Result<serde_json::Value, DpfError>;

    /// List helm-chart versions declared on each live `DPUServiceTemplate`
    /// CR — used for comparing config vs deployed state.
    async fn list_service_template_versions(&self)
    -> Result<Vec<ServiceTemplateVersion>, DpfError>;

    /// Get service versions for a DPU from its owning DPUDeployment.
    ///
    /// Looks up the DPU CR by its full node-device resource name, follows the
    /// `svc.dpu.nvidia.com/owned-by-dpudeployment` label to find the owning
    /// DPUDeployment, and resolves each service's version from its
    /// DPUServiceTemplate. Used to populate `agent_reported_inventory` once
    /// the DPU reaches `DpuPhase::Ready`.
    async fn get_service_versions_for_dpu(
        &self,
        dpu_name: &str,
    ) -> Result<Vec<DpuServiceVersion>, DpfError>;

    /// Return DPUs whose installed BFB or `spec.dpuFlavor` does not match
    /// the namespace's ready DPUDeployment, mapped back to carbide
    /// `MachineId` via the `carbide.nvidia.com/dpu-machine-id` label. The
    /// expected BFB and flavor are read from the live DPUDeployment, not
    /// from carbide config — see [`DpfSdk::find_outdated_dpus_dpf`] for
    /// details.
    async fn find_outdated_dpus_dpf(&self) -> Result<Vec<OutdatedDpfDpu>, DpfError>;

    /// Whether one DPU still differs from its owning DPUDeployment, i.e. a
    /// reprovision is still coming for it.
    ///
    /// Reports `true` for a DPU it cannot evaluate, so callers gated on "this
    /// DPU is already up to date" fail closed.
    async fn is_dpu_outdated(&self, dpu_name: &str) -> Result<bool, DpfError>;

    /// Create a direct, detached DPUService managed independently of a DPUDeployment.
    async fn create_dpu_service(
        &self,
        service: &DetachedDpuServiceDefinition,
    ) -> Result<DpuServiceObservation, DpfError>;

    /// Get a DPUService by name and namespace for ownership and convergence checks.
    async fn get_dpu_service(
        &self,
        service_name: &str,
        namespace: &str,
    ) -> Result<Option<DpuServiceObservation>, DpfError>;

    /// Apply an RFC 6902 JSON Patch to a detached DPUService in the supplied namespace.
    async fn patch_dpu_service(
        &self,
        service_name: &str,
        namespace: &str,
        patch: serde_json::Value,
    ) -> Result<DpuServiceObservation, DpfError>;

    /// Delete the detached DPUService in the supplied namespace using Kubernetes preconditions.
    async fn delete_dpu_service(
        &self,
        service_name: &str,
        namespace: &str,
        preconditions: &DpfDeletePreconditions,
    ) -> Result<(), DpfError>;

    /// List detached DPUServiceInterface parents, optionally restricted by a label selector.
    async fn list_detached_dpu_service_interfaces<'a>(
        &self,
        label_selector: Option<&'a str>,
    ) -> Result<Vec<DetachedDpfResourceObservation>, DpfError>;

    /// Get one detached DPUServiceInterface parent by name.
    async fn get_detached_dpu_service_interface(
        &self,
        name: &str,
    ) -> Result<Option<DetachedDpfResourceObservation>, DpfError>;

    /// Create one detached DPUServiceInterface registration parent.
    async fn create_detached_dpu_service_interface(
        &self,
        definition: &DetachedDpuServiceInterfaceDefinition,
    ) -> Result<DetachedDpfResourceObservation, DpfError>;

    /// Apply a revision-fenced JSON Patch to one detached DPUServiceInterface.
    async fn patch_detached_dpu_service_interface(
        &self,
        name: &str,
        patch: serde_json::Value,
    ) -> Result<DetachedDpfResourceObservation, DpfError>;

    /// Delete the exact detached DPUServiceInterface registration parent observed.
    async fn delete_detached_dpu_service_interface(
        &self,
        name: &str,
        preconditions: &DpfDeletePreconditions,
    ) -> Result<(), DpfError>;

    /// List detached DPUServiceChain parents, optionally restricted by a label selector.
    async fn list_detached_dpu_service_chains<'a>(
        &self,
        label_selector: Option<&'a str>,
    ) -> Result<Vec<DetachedDpfResourceObservation>, DpfError>;

    /// Get one detached DPUServiceChain parent by name.
    async fn get_detached_dpu_service_chain(
        &self,
        name: &str,
    ) -> Result<Option<DetachedDpfResourceObservation>, DpfError>;

    /// Create one detached DPUServiceChain registration parent.
    async fn create_detached_dpu_service_chain(
        &self,
        definition: &DetachedDpuServiceChainDefinition,
    ) -> Result<DetachedDpfResourceObservation, DpfError>;

    /// Replace the owned chain spec and stamp its observed UID using both write preconditions.
    /// Callers must validate chain ownership, reject deleting chains, and supply the observed UID and
    /// resource version as required by [DpfSdk::patch_detached_dpu_service_chain].
    async fn patch_detached_dpu_service_chain(
        &self,
        definition: &DetachedDpuServiceChainDefinition,
        preconditions: &DpfResourcePreconditions,
    ) -> Result<DetachedDpfResourceObservation, DpfError>;

    /// Delete the exact detached DPUServiceChain registration parent observed.
    async fn delete_detached_dpu_service_chain(
        &self,
        name: &str,
        preconditions: &DpfDeletePreconditions,
    ) -> Result<(), DpfError>;

    /// Backfills this DPU's declared Node identity, rejecting reassignment and stale patches.
    /// Callers must pair the raw device ID with its persisted DPU ID and verify the remote Node.
    /// Each management read or patch has a ten-second deadline without automatic retries.
    async fn ensure_dpu_device_node_identity(
        &self,
        dpu_device_name: &str,
        dpu_id: DpuMachineId,
    ) -> Result<(), DpfError>;

    /// Resolves current remote Node UIDs from persisted DPU/device pairs before ServiceChain activation.
    ///
    /// Device IDs exclude the device- prefix. The caller must retain each returned identity before
    /// authorizing creation and must not replace that baseline during retirement. Missing or
    /// ambiguous mappings omit affected DPUs; callers must leave them pending. A failed shared
    /// management list fails the lookup. This operation never changes placement.
    /// Completed clusters remain usable after another cluster exhausts its allotted time only
    /// after final management revalidation. See [DpfSdk::resolve_service_vpc_nodes] for batching,
    /// per-attempt limits and the caller's absolute deadline.
    async fn resolve_service_vpc_nodes(
        &self,
        devices: &BTreeMap<DpuMachineId, String>,
        deadline: tokio::time::Instant,
    ) -> Result<BTreeMap<DpuMachineId, ServiceVpcNodeIdentity>, DpfError>;

    /// Observes each requested chain using committed selector desire and retained Node identity.
    ///
    /// Results retain input order and caller request context; read failures are explicit
    /// ReadFailure evidence.
    /// Callers must serialize revalidation of persisted desire, request context, and retained Node identity
    /// with concurrent changes before consuming conclusive evidence.
    /// Callers must retain cleanup_bypass_observed as required by [DpfSdk::observe_service_vpc_chains],
    /// which also specifies acknowledgement ordering and supported cleanup. Completed clusters
    /// require final management revalidation before the caller's absolute deadline; timed-out
    /// clusters return ReadFailure rather than conclusive evidence.
    async fn observe_service_vpc_chains(
        &self,
        requests: &[ServiceVpcChainRequest],
        deadline: tokio::time::Instant,
    ) -> Vec<ServiceVpcChainObservation>;

    /// Reads the DPUDevice revision and labels with a ten-second attempt deadline so the caller
    /// can revalidate persisted desire before submitting a revision-fenced placement patch.
    /// `Some(expected_dpu_id)` also requires matching declared Node identity.
    /// Callers must pass `Some` for service VPC endpoint DPUs and `None` only for label-only
    /// placement on DPUs without service VPC endpoints.
    async fn get_dpu_device_placement(
        &self,
        dpu_device_name: &str,
        expected_dpu_id: Option<DpuMachineId>,
    ) -> Result<carbide_dpf::DpuDevicePlacementObservation, DpfError>;

    /// Patches placement using the observed UID and resource version with a ten-second attempt
    /// deadline. Callers must reread and revalidate desire after success; conflicts require a fresh
    /// read.
    async fn patch_dpu_device_placement(
        &self,
        dpu_device_name: &str,
        changes: BTreeMap<String, Option<String>>,
        config_version: &str,
        preconditions: &DpfResourcePreconditions,
    ) -> Result<(), DpfError>;

    /// Merge changes into a DPUDevice's DPU-cluster node labels.
    /// Attempts to set or remove [`carbide_dpf::DPU_MACHINE_ID_LABEL`] return an error.
    async fn merge_dpu_device_node_labels(
        &self,
        dpu_device_name: &str,
        changes: BTreeMap<String, Option<String>>,
    ) -> Result<(), DpfError>;

    /// Returns the DPU-cluster node labels on one DPUDevice CR.
    async fn get_dpu_device_node_labels(
        &self,
        dpu_device_name: &str,
    ) -> Result<BTreeMap<String, String>, DpfError>;
}

/// Check whether the DPUNode and DPUDevice CRs are missing for the given host.
/// Registration is all-or-nothing: `create_and_register_dpudevices_and_dpunode`
/// creates every DPUDevice followed by the DPUNode in one pass, and we never
/// delete a subset. A partial CR set (node without all devices, or devices
/// without a node) therefore indicates external tampering or a half-completed
/// force-delete and requires operator intervention -- it is reported as
/// `InvalidState` rather than silently re-registered.
/// - `Ok(true)`  : neither the node nor any devices exist -- safe to register.
/// - `Ok(false)` : node exists and device count matches DPU count -- nothing to do.
/// - `Err`       : host has no DPF id, OR the CR set is partial/mismatched.
pub async fn dpf_dpudevices_and_dpunode_crs_noexist(
    managed_host_state: &ManagedHostStateSnapshot,
    dpf_sdk: &dyn DpfOperations,
) -> Result<bool, DpfError> {
    let managed_host = &managed_host_state.host_snapshot;
    let Some(dpf_id) = managed_host.dpf_id() else {
        return Err(DpfError::InvalidState(format!(
            "Host {} is missing a DPF id",
            managed_host.id
        )));
    };

    let dpu_count = managed_host_state.dpu_snapshots.len();

    let node_name = carbide_dpf::dpu_node_cr_name(&dpf_id);
    let dpf_sdk_host_snapshot = dpf_sdk.snapshot_host(&node_name).await?;
    let dpunode_cr_exists = dpf_sdk_host_snapshot.dpu_node.is_some();
    let dpfdevice_cr_count = dpf_sdk_host_snapshot.dpu_devices.len();

    if !dpunode_cr_exists && dpfdevice_cr_count == 0 {
        return Ok(true);
    }

    if dpunode_cr_exists && dpfdevice_cr_count == dpu_count {
        return Ok(false);
    }

    Err(DpfError::InvalidState(format!(
        "Host {} has inconsistent DPF CRs for {} DPU(s): dpu_node_present={}, dpu_device_count={}",
        managed_host.id, dpu_count, dpunode_cr_exists, dpfdevice_cr_count,
    )))
}

/// Applies carbide-specific labels to DPF resources.
///
/// Label inheritance in DPF:
/// - DPUDevice labels propagate to the DPU CR created by the operator.
/// - DPUNode static labels (`node_labels`) are used by DPUDeployment's
///   `dpuNodeSelector` to match nodes, and also propagate to DPU CRs.
/// - DPUNode contextual labels (`node_context_labels`) are only set at
///   creation and propagate to DPU CRs, but are not part of selectors. The host
///   machine ID label is replaced once host discovery commits the stable ID.
pub struct CarbideDPFLabeler {
    node_label_key: String,
    /// Per-deployment-type node selector labels: DpuDeploymentType → labels.
    /// Populated for each configured deployment so that [`build_deployment`]
    /// can look up the correct `dpuNodeSelector.matchLabels` by type.
    deployment_type_labels: BTreeMap<DpuDeploymentType, BTreeMap<String, String>>,
}

impl CarbideDPFLabeler {
    pub fn new(node_label_key: String) -> Self {
        Self {
            node_label_key,
            deployment_type_labels: BTreeMap::new(),
        }
    }

    /// Register per-deployment-type node selector labels. Call once per configured
    /// DPUDeployment before passing the labeler to the DPF SDK builder.
    pub fn with_deployment_type_labels(
        mut self,
        deployment_type_labels: BTreeMap<DpuDeploymentType, BTreeMap<String, String>>,
    ) -> Self {
        self.deployment_type_labels = deployment_type_labels;
        self
    }
}

impl ResourceLabeler for CarbideDPFLabeler {
    fn device_labels(&self, info: &DpuDeviceInfo) -> BTreeMap<String, String> {
        BTreeMap::from([
            (CONTROLLED_DEVICE_LABEL.to_string(), "true".to_string()),
            (
                HOST_BMC_IP_LABEL.to_string(),
                host_bmc_ip_label_value(info.host_bmc_ip),
            ),
            (
                "carbide.nvidia.com/is-primary-dpu".to_string(),
                info.is_primary.to_string(),
            ),
            (
                DPU_MACHINE_ID_LABEL.to_string(),
                info.dpu_machine_id.clone(),
            ),
        ])
    }

    fn node_labels(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            (self.node_label_key.clone(), "true".to_string()),
            (DPU_ENABLED_NODE_LABEL.to_string(), "true".to_string()),
        ])
    }

    fn node_labels_for_deployment_type(
        &self,
        deployment_type: DpuDeploymentType,
    ) -> Result<BTreeMap<String, String>, DpfError> {
        self.deployment_type_labels
            .get(&deployment_type)
            .cloned()
            .ok_or_else(|| {
                DpfError::ConfigError(format!(
                    "no DPUDeployment configured for {deployment_type:?}",
                ))
            })
    }

    fn node_context_labels(&self, info: &DpuNodeInfo) -> BTreeMap<String, String> {
        BTreeMap::from([
            (
                HOST_BMC_IP_LABEL.to_string(),
                host_bmc_ip_label_value(info.host_bmc_ip),
            ),
            (
                HOST_MACHINE_ID_LABEL.to_string(),
                info.host_machine_id.clone(),
            ),
        ])
    }

    fn dpu_label_selector(&self) -> Option<String> {
        Some(format!("{CONTROLLED_DEVICE_LABEL}=true"))
    }
}

fn host_bmc_ip_label_value(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => ip.to_string(),
        // Kubernetes labels cannot contain colons or start/end with a hyphen.
        IpAddr::V6(ip) => ip
            .segments()
            .map(|segment| format!("{segment:04x}"))
            .join("-"),
    }
}

/// BMC password provider backed by the Carbide credential manager.
///
/// DPUDevices without per-device credential references use this shared site-wide BMC password.
/// It resolves the *current* site-wide version from
/// `sitewide_credential_rotation.target_version` rather than reading a fixed
/// unversioned path, so after a rotation it hands DPF the version the fleet has
/// moved to.
pub struct CarbideBmcPasswordProvider {
    credential_reader: Arc<dyn carbide_secrets::credentials::CredentialReader>,
    db_pool: sqlx::PgPool,
    local_v0_authoritative: bool,
}

impl CarbideBmcPasswordProvider {
    pub fn new(
        credential_reader: Arc<dyn carbide_secrets::credentials::CredentialReader>,
        db_pool: sqlx::PgPool,
        local_v0_authoritative: bool,
    ) -> Self {
        Self {
            credential_reader,
            db_pool,
            local_v0_authoritative,
        }
    }

    /// Resolve the live site-wide BMC root version from the rotation table.
    /// A `target_version` of 0 (no rotation yet) maps to the legacy unversioned
    /// path via [`BmcCredentialType::site_wide_root`]. A *missing* row is a
    /// broken/unmigrated database -- the backfill seeds a row at 0 for every
    /// active type -- and is surfaced as an error rather than silently assuming
    /// 0, matching the rest of the rotation code.
    async fn current_sitewide_bmc_version(&self) -> Result<u32, DpfError> {
        let target_version = db::credential_rotation::current_target_version(
            &self.db_pool,
            db::credential_rotation::CredentialRotationType::Bmc,
        )
        .await
        .map_err(|e| DpfError::InvalidState(format!("Failed to read BMC rotation target: {e}")))?
        .ok_or_else(|| {
            DpfError::InvalidState(
                "No site-wide BMC rotation target row exists; the backfill migration seeds one \
                 for every active credential type, so a missing row indicates a broken or \
                 unmigrated database"
                    .to_string(),
            )
        })?;
        // The column is constrained non-negative, so a failed conversion means a
        // corrupt value, not "no rotation" -- surface it rather than masking it as
        // the legacy v0 path.
        u32::try_from(target_version).map_err(|_| {
            DpfError::InvalidState(format!(
                "site-wide BMC rotation target version {target_version} is negative; the column \
                 is constrained non-negative, so this indicates a corrupt database"
            ))
        })
    }
}

fn require_nonempty_bmc_password(
    password: String,
    local_v0_authoritative: bool,
) -> Result<String, DpfError> {
    if password.is_empty() {
        let message = "site-wide BMC root credential is empty".to_string();
        if local_v0_authoritative {
            Err(DpfError::LocalBmcPasswordSourceUnavailable(message))
        } else {
            Err(DpfError::BmcPasswordSourceUnavailable(message))
        }
    } else {
        Ok(password)
    }
}

async fn classify_unresolved_rotation_target(
    credential_reader: &dyn carbide_secrets::credentials::CredentialReader,
    error: DpfError,
    local_v0_authoritative: bool,
) -> DpfError {
    use carbide_secrets::credentials::{BmcCredentialType, CredentialKey, Credentials};

    if !local_v0_authoritative {
        return error;
    }

    let v0_key = CredentialKey::BmcCredentials {
        credential_type: BmcCredentialType::SiteWideRoot,
    };
    match credential_reader.get_credentials(&v0_key).await {
        Ok(Some(Credentials::UsernamePassword { password, .. })) if !password.is_empty() => error,
        Ok(_) | Err(carbide_secrets::SecretsError::BmcSiteWideRootV0CredentialReadBlocked) => {
            DpfError::LocalBmcPasswordSourceUnavailable(format!(
                "cannot resolve the current site-wide BMC root and authoritative local version 0 is unavailable: {error}"
            ))
        }
        Err(source_error) => DpfError::LocalBmcPasswordSourceUnavailable(format!(
            "cannot resolve the current site-wide BMC root or verify authoritative local version 0: rotation target error: {error}; local source error: {source_error}"
        )),
    }
}

#[async_trait]
impl BmcPasswordProvider for CarbideBmcPasswordProvider {
    async fn get_bmc_password(&self) -> Result<String, DpfError> {
        use carbide_secrets::credentials::{BmcCredentialType, CredentialKey, Credentials};
        let version = match self.current_sitewide_bmc_version().await {
            Ok(version) => version,
            Err(error) => {
                return Err(classify_unresolved_rotation_target(
                    self.credential_reader.as_ref(),
                    error,
                    self.local_v0_authoritative,
                )
                .await);
            }
        };
        let key = CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::site_wide_root(version),
        };
        match self.credential_reader.get_credentials(&key).await {
            Ok(Some(Credentials::UsernamePassword { password, .. })) => {
                require_nonempty_bmc_password(password, version == 0 && self.local_v0_authoritative)
            }
            Ok(None) => Err(DpfError::BmcPasswordSourceUnavailable(
                "site-wide BMC root credential is not available from the configured sources"
                    .to_string(),
            )),
            Err(carbide_secrets::SecretsError::BmcSiteWideRootV0CredentialReadBlocked) => {
                Err(DpfError::LocalBmcPasswordSourceUnavailable(
                    "local site-wide BMC root version 0 is not available".to_string(),
                ))
            }
            Err(error) if version == 0 && self.local_v0_authoritative => {
                Err(DpfError::LocalBmcPasswordSourceUnavailable(format!(
                    "failed to read authoritative local site-wide BMC root version 0: {error}"
                )))
            }
            Err(e) => Err(DpfError::InvalidState(format!(
                "Failed to read BMC credentials: {e}"
            ))),
        }
    }
}

/// DPF SDK operations implementation that wraps the real DPF SDK.
pub struct DpfSdkOps {
    sdk: Arc<DpfSdk<KubeRepository, CarbideDPFLabeler>>,
    _watcher: DpuWatcher,
    astra_route_prefixes: AstraRoutePrefixes,
    credential_reader: Arc<dyn carbide_secrets::credentials::CredentialReader>,
    db_pool: PgPool,
}

impl DpfSdkOps {
    /// Create a new DpfSdkOps using the DPF SDK and sets up watcher callbacks to trigger carbide state handling.
    pub fn new(
        sdk: Arc<DpfSdk<KubeRepository, CarbideDPFLabeler>>,
        astra_route_prefixes: AstraRoutePrefixes,
        db_pool: PgPool,
        credential_reader: Arc<dyn carbide_secrets::credentials::CredentialReader>,
        join_set: &mut JoinSet<()>,
    ) -> std::io::Result<Self> {
        let registration_db_pool = db_pool.clone();
        let watcher = sdk
            .watcher()
            .on_dpu_event({
                // One record of the phases seen so far serves every event.
                let phases = Arc::new(Mutex::new(WatchedPhases::default()));
                move |event| {
                    let phases = phases.clone();
                    async move {
                        tracing::debug!(
                            dpu_name = %event.dpu_name,
                            device_name = %event.device_name,
                            node = %event.node_name,
                            phase = ?event.phase,
                            "DPF DPU event"
                        );
                        warn_if_phase_stuck(&phases, &event);
                        Ok(())
                    }
                }
            })
            .on_reboot_required({
                let db_pool = db_pool.clone();
                move |event| {
                    let db_pool = db_pool.clone();
                    async move {
                        tracing::info!(
                            node = %event.node_name,
                            host_bmc_ip_address = %event.host_bmc_ip,
                            "DPF reboot required"
                        );
                        enqueue_host(&db_pool, &event.node_name, "reboot", None).await
                    }
                }
            })
            .on_dpu_ready({
                let db_pool = db_pool.clone();
                move |event| {
                    let db_pool = db_pool.clone();
                    async move {
                        tracing::info!(
                            dpu_name = %event.dpu_name,
                            device_name = %event.device_name,
                            node = %event.node_name,
                            "DPF DPU ready"
                        );
                        enqueue_host(&db_pool, &event.node_name, "ready", None).await
                    }
                }
            })
            .on_maintenance_needed({
                let db_pool = db_pool.clone();
                move |event| {
                    let db_pool = db_pool.clone();
                    async move {
                        tracing::info!(
                            node = %event.node_name,
                            "DPF maintenance needed (NodeEffect phase)"
                        );
                        // A DPUService change is one of the things that drives a
                        // DPU here, and rolling it out needs carbide to release
                        // the hold once the DPU is confirmed up to date.
                        enqueue_host(
                            &db_pool,
                            &event.node_name,
                            "maintenance",
                            Some(MachinePendingActionKind::DpuServiceSync),
                        )
                        .await
                    }
                }
            })
            .on_error({
                move |event| {
                    let db_pool = db_pool.clone();
                    async move {
                        tracing::error!(
                            dpu_name = %event.dpu_name,
                            device_name = %event.device_name,
                            node = %event.node_name,
                            "DPF DPU entered error phase"
                        );
                        enqueue_host(&db_pool, &event.node_name, "error", None).await
                    }
                }
            })
            .with_join_set(join_set)
            .start()?;

        Ok(Self {
            sdk,
            _watcher: watcher,
            astra_route_prefixes,
            credential_reader,
            db_pool: registration_db_pool,
        })
    }
}

/// How long DPF may keep a DPU in one watched phase before NICo warns about it.
const DPU_PHASE_WARN_AFTER: Duration = Duration::from_secs(30 * 60);

/// How long a DPU that was warned about stays quiet while it remains in the same phase.
const DPU_PHASE_WARN_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// Whether NICo watches how long a DPU stays in `phase`.
///
/// A phase is watched when DPF neither limits it nor moves a DPU that overstays to the Error
/// phase. Every phase is listed, so a phase that DPF adds has to be placed here before this
/// compiles.
fn is_watched_phase(phase: &DpuStatusPhase) -> bool {
    match phase {
        // DPF sets no time limit on these, and a healthy DPU passes through each in seconds to
        // minutes.
        DpuStatusPhase::Initializing
        | DpuStatusPhase::InitializeInterface
        | DpuStatusPhase::ConfigFwParameters
        | DpuStatusPhase::PrepareBfb
        | DpuStatusPhase::DpuConfig
        | DpuStatusPhase::DpuClusterConfig
        | DpuStatusPhase::HostNetworkConfiguration
        | DpuStatusPhase::ServiceReadiness => true,
        // DPF limits the number of restarts here, not the time, and moves a DPU that uses them
        // up to the Error phase.
        DpuStatusPhase::PerformArmForceRestart => true,
        // DPF's `node-effect-removal-timeout` defaults to 0, which means no limit, and NICo does
        // not set it. A DPU that cannot finish here never reaches the Error phase. A DPU also
        // stays here until every other DPU of its node has reached this phase, so a warning can
        // name a DPU that is waiting for another one.
        DpuStatusPhase::NodeEffectRemoval => true,
        // DPF queues DPUs here behind `maxDPUParallelInstallations` (50 by default, not set by
        // NICo). A DPU under a maintenance hold keeps its place in that limit, so a healthy DPU
        // can wait here for days.
        DpuStatusPhase::Pending => false,
        // NICo sets `provisioningController.osInstallTimeout` to 90 minutes in
        // `helm-prereqs/operators/dpf/dpfoperatorconfig.yaml.tmpl`, after which DPF moves the DPU
        // to the Error phase.
        DpuStatusPhase::OsInstalling => false,
        // DPF's `firmware-update-timeout` defaults to 45 minutes, after which DPF moves the DPU
        // to the Error phase. The same limit covers the BMC restart that follows a firmware
        // bundle activation.
        DpuStatusPhase::UpdateFirmware | DpuStatusPhase::BmcForceRestart => false,
        // The maintenance hold, which lasts until NICo or an operator releases it.
        DpuStatusPhase::NodeEffect => false,
        // This waits for the host reboot that NICo carries out.
        DpuStatusPhase::Rebooting => false,
        // DPF's API lists this phase, but DPF never puts a DPU in it.
        DpuStatusPhase::CheckingHostRebootRequired => false,
        // Provisioning has ended. The Error phase has its own log line on every event.
        DpuStatusPhase::Ready | DpuStatusPhase::Deleting | DpuStatusPhase::Error => false,
    }
}

/// The watched phase each DPU was last seen in, and since when.
///
/// Time is counted by this process from the watcher events it receives, so a restart begins
/// every count again. DPF's `lastTransitionTime` is not used: it records a status change, not
/// the start of a phase.
///
/// A DPU has an entry only while its latest event shows a watched phase. A DPU that is removed
/// while the watcher receives no events keeps its entry until the process restarts.
#[derive(Default)]
struct WatchedPhases {
    dpus: HashMap<String, ObservedPhase>,
}

struct ObservedPhase {
    /// UID of the DPU resource the rest of this record describes.
    uid: Option<String>,
    /// The variant name of the phase.
    phase: &'static str,
    /// When this process first saw the DPU in `phase`.
    since: Instant,
    /// When a warning was last due for the DPU in `phase`.
    warned_at: Option<Instant>,
}

impl WatchedPhases {
    /// Records the phase a DPU is in and, when a warning is due, returns how long it has been
    /// there.
    ///
    /// A warning is due once the DPU has been in one watched phase for
    /// [`DPU_PHASE_WARN_AFTER`], and again every [`DPU_PHASE_WARN_INTERVAL`] for as long as it
    /// stays. Moving to another watched phase begins the count again, as does a replacement DPU
    /// that reuses the name under another `uid`, and a phase that is not watched forgets the DPU.
    fn observe(
        &mut self,
        dpu_name: &str,
        uid: Option<&str>,
        phase: &DpuStatusPhase,
        now: Instant,
    ) -> Option<Duration> {
        if !is_watched_phase(phase) {
            self.dpus.remove(dpu_name);
            return None;
        }
        let phase: &'static str = phase.into();
        let first_seen = || ObservedPhase {
            uid: uid.map(str::to_owned),
            phase,
            since: now,
            warned_at: None,
        };
        let observed = self
            .dpus
            .entry(dpu_name.to_owned())
            .or_insert_with(first_seen);
        if observed.phase != phase || observed.uid.as_deref() != uid {
            *observed = first_seen();
        }

        let time_in_phase = now.duration_since(observed.since);
        let due = match observed.warned_at {
            Some(warned_at) => now.duration_since(warned_at) >= DPU_PHASE_WARN_INTERVAL,
            None => time_in_phase >= DPU_PHASE_WARN_AFTER,
        };
        if !due {
            return None;
        }
        observed.warned_at = Some(now);
        Some(time_in_phase)
    }
}

/// Warns when `event` shows a DPU that DPF has kept in one watched phase for too long.
///
/// The DPU's conditions do not decide this. The one DPF changed last is added for the reader,
/// with its status because that can be `True`.
fn warn_if_phase_stuck(phases: &Mutex<WatchedPhases>, event: &DpuEvent) {
    // A poisoned lock still guards a usable map: the worst a panic leaves behind is one late or
    // repeated warning.
    let time_in_phase = phases
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .observe(
            &event.dpu_name,
            event.uid.as_deref(),
            &event.status_phase,
            Instant::now(),
        );
    let Some(time_in_phase) = time_in_phase else {
        return;
    };

    let latest = event.latest_condition.as_ref();
    tracing::warn!(
        dpu_name = %event.dpu_name,
        device_name = %event.device_name,
        node = %event.node_name,
        dpu_machine_id = event.labels.get(DPU_MACHINE_ID_LABEL).map(String::as_str),
        phase = %event.status_phase,
        time_in_phase_minutes = time_in_phase.as_secs() / 60,
        condition_type = latest.map(|condition| condition.type_.as_str()),
        condition_status = latest.map(|condition| condition.status.as_str()),
        reason = latest.map(|condition| condition.reason.as_str()),
        condition_message = latest.map(|condition| condition.message.as_str()),
        condition_last_transition_time = latest
            .map(|condition| tracing::field::display(&condition.last_transition_time.0)),
        "DPF DPU has not left its provisioning phase"
    );
}

/// Records that a host owes `kind`, returning the stored action.
async fn record_pending_action(
    db_pool: &PgPool,
    host_machine_id: &HostMachineId,
    kind: MachinePendingActionKind,
) -> Result<MachinePendingAction, DpfError> {
    let mut conn = db_pool.acquire().await.map_err(|e| {
        DpfError::InvalidState(format!("Failed to acquire database connection: {e}"))
    })?;
    db::machine_pending_action::request(&mut conn, host_machine_id, kind)
        .await
        .map_err(|e| {
            DpfError::InvalidState(format!(
                "DB error recording pending action for machine {host_machine_id}: {e}"
            ))
        })
}

/// Look up a host by DPUNode CR name and enqueue it for state handling.
/// CR name format: `node-{dpf_id}`, where `dpf_id` is the host's BMC MAC
/// address with colons replaced by hyphens.
///
/// `pending_action` records durable work the host owes before it is enqueued.
/// The queue itself cannot carry that signal: it stores only an object id and
/// coalesces duplicates, so this enqueue is indistinguishable from the periodic
/// sweep's and is dropped outright if the sweep queued the host first.
async fn enqueue_host(
    db_pool: &PgPool,
    node_name: &str,
    reason: &str,
    pending_action: Option<MachinePendingActionKind>,
) -> Result<(), DpfError> {
    let bmc_mac_id = node_id_from_dpu_node_cr_name(node_name);
    let bmc_mac: mac_address::MacAddress = bmc_mac_id
        .replace('-', ":")
        .parse()
        .map_err(|e| DpfError::InvalidState(format!("Invalid BMC MAC in node name: {e}")))?;

    let host_machine_id =
        db::machine_topology::find_machine_id_by_bmc_mac::<HostMachineId>(db_pool, bmc_mac)
            .await
            .map_err(|e| {
                DpfError::InvalidState(format!("DB error looking up host by BMC MAC: {e}"))
            })?;

    let Some(host_machine_id) = host_machine_id else {
        tracing::warn!(node = %node_name, bmc_mac_address = %bmc_mac, reason, "Could not find host for DPF node");
        return Ok(());
    };

    // Written before the enqueue so a processor cannot reach the host's handler
    // while the marker is still missing.
    //
    // A failure here must not suppress the enqueue: this callback's wake-up is
    // what the DPF provisioning handler relies on to release a node's hold, and
    // that is older and more important than the marker. The error is carried
    // past the enqueue and returned instead, so the watcher retries this event
    // (~30s) rather than leaving the marker to the next hourly resync.
    let marker_error = match pending_action {
        Some(kind) => match record_pending_action(db_pool, &host_machine_id, kind).await {
            Ok(action) => {
                tracing::info!(
                    node = %node_name,
                    machine_id = %host_machine_id,
                    requested_at = %action.requested_at,
                    "Recorded pending DPF action for host"
                );
                None
            }
            Err(error) => {
                tracing::warn!(
                    node = %node_name,
                    machine_id = %host_machine_id,
                    %error,
                    "Could not record pending DPF action; enqueueing the host before retrying"
                );
                Some(error)
            }
        },
        None => None,
    };

    Enqueuer::<MachineStateControllerIO>::new(db_pool.clone())
        .enqueue_object(&host_machine_id)
        .await
        .map_err(|e| {
            DpfError::InvalidState(format!("Failed to enqueue machine {host_machine_id}: {e}"))
        })?;

    tracing::info!(node = %node_name, machine_id = %host_machine_id, reason, "Enqueued host for DPF state handling");

    match marker_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

impl std::fmt::Debug for DpfSdkOps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DpfSdkOps").finish()
    }
}

async fn initial_dpu_bmc_credential(
    credential_reader: &dyn carbide_secrets::credentials::CredentialReader,
    db_pool: &PgPool,
    bmc_mac_address: mac_address::MacAddress,
) -> Result<(Option<u32>, String), DpfError> {
    use carbide_secrets::credentials::{BmcCredentialType, CredentialKey, Credentials};
    use db::credential_rotation::{CredentialRotationType, device_rotation_operation_state};
    if db::dpf_bmc_rotation::get(db_pool, bmc_mac_address)
        .await
        .map_err(|_| {
            DpfError::BmcPasswordSourceUnavailable(
                "could not read DPU BMC credential recovery state".to_string(),
            )
        })?
        .is_some()
    {
        return Err(DpfError::BmcPasswordSourceUnavailable(
            "DPU BMC credential recovery must complete before registration".to_string(),
        ));
    }
    let state =
        device_rotation_operation_state(db_pool, CredentialRotationType::Bmc, bmc_mac_address)
            .await
            .map_err(|_| {
                DpfError::BmcPasswordSourceUnavailable(
                    "could not read the DPU's confirmed BMC credential version".to_string(),
                )
            })?;
    if state
        .as_ref()
        .is_some_and(|state| state.rotating_to_version.is_some())
    {
        return Err(DpfError::BmcPasswordSourceUnavailable(
            "DPU BMC credential rotation is in progress".to_string(),
        ));
    }
    // Missing enrollment provides no proven version; the stored per-BMC credential
    // is still authoritative for initial registration.
    let version = state
        .and_then(|state| state.current_version)
        .map(u32::try_from)
        .transpose()
        .map_err(|_| {
            DpfError::InvalidState("invalid confirmed BMC credential version".to_string())
        })?;
    let key = CredentialKey::BmcCredentials {
        credential_type: BmcCredentialType::BmcRoot { bmc_mac_address },
    };
    let Some(Credentials::UsernamePassword { password, .. }) =
        credential_reader.get_credentials(&key).await.map_err(|_| {
            DpfError::BmcPasswordSourceUnavailable(
                "could not read the DPU's established BMC credential".to_string(),
            )
        })?
    else {
        return Err(DpfError::BmcPasswordSourceUnavailable(
            "DPU BMC credential is missing".to_string(),
        ));
    };
    Ok((version, password))
}

/// Delegates operations to the underlying DPF SDK using established ingestion credentials.
#[async_trait]
impl DpfOperations for DpfSdkOps {
    fn supports_per_dpu_bmc_credentials(&self) -> bool {
        self.sdk.supports_per_dpu_bmc_credentials()
    }

    async fn observe_bmc_credential(
        &self,
        device_id: &str,
    ) -> Result<BmcCredentialObservation, DpfError> {
        self.sdk.observe_bmc_credential(device_id).await
    }

    async fn ensure_bmc_rotation_secret(
        &self,
        device_id: &str,
        version: u32,
        password: &str,
    ) -> Result<String, DpfError> {
        self.sdk
            .ensure_bmc_credential_secret(device_id, Some(version), password)
            .await
    }

    async fn set_bmc_credential_reference(
        &self,
        observation: &BmcCredentialObservation,
        secret_name: &str,
    ) -> Result<(), DpfError> {
        self.sdk
            .set_bmc_credential_reference(observation, secret_name)
            .await
    }

    async fn delete_old_bmc_credential_secret(
        &self,
        device_id: &str,
        old_secret_name: &str,
        target_secret_name: &str,
    ) -> Result<(), DpfError> {
        self.sdk
            .delete_old_bmc_credential_secret(device_id, old_secret_name, target_secret_name)
            .await
    }

    async fn register_dpu_device(
        &self,
        info: DpuDeviceInfo,
        expected_machine: Option<ExpectedMachine>,
        deployment_type: DpuDeploymentType,
    ) -> Result<(), DpfError> {
        // For BF4 Astra, pair the expected-machine entry with site-configured route
        // prefixes. The SDK uses this to build the values passed to the dpudevice.
        let astra_provisioning_inputs = expected_machine
            .as_ref()
            .filter(|_| deployment_type == DpuDeploymentType::Bf4Astra)
            .map(|machine| (machine, self.astra_route_prefixes));
        if self.sdk.supports_per_dpu_bmc_credentials() {
            use carbide_dpf::repository::DpuDeviceRepository;

            let existing = DpuDeviceRepository::get(
                self.sdk.repo().as_ref(),
                &carbide_dpf::dpu_device_cr_name(&info.device_id),
                self.sdk.namespace(),
            )
            .await?;
            if existing.is_none() {
                let bmc_mac_address = info.device_id.replace('-', ":").parse().map_err(|_| {
                    DpfError::InvalidState("invalid DPU BMC MAC in device identity".to_string())
                })?;
                let (version, password) = initial_dpu_bmc_credential(
                    self.credential_reader.as_ref(),
                    &self.db_pool,
                    bmc_mac_address,
                )
                .await?;
                let secret_name = self
                    .sdk
                    .ensure_bmc_credential_secret(&info.device_id, version, &password)
                    .await?;
                return self
                    .sdk
                    .register_dpu_device_with_credential(
                        info,
                        astra_provisioning_inputs,
                        &secret_name,
                    )
                    .await;
            }
        }
        self.sdk
            .register_dpu_device(info, astra_provisioning_inputs)
            .await
    }

    async fn register_dpu_node(&self, info: DpuNodeInfo) -> Result<(), DpfError> {
        self.sdk.register_dpu_node(info).await
    }

    async fn release_maintenance_hold(&self, node_name: &str) -> Result<(), DpfError> {
        self.sdk.release_maintenance_hold(node_name).await
    }

    async fn observe_maintenance_hold(
        &self,
        node_name: &str,
    ) -> Result<Option<DpfResourcePreconditions>, DpfError> {
        self.sdk.observe_maintenance_hold(node_name).await
    }

    async fn release_observed_maintenance_hold(
        &self,
        node_name: &str,
        observed: &DpfResourcePreconditions,
    ) -> Result<(), DpfError> {
        self.sdk
            .release_observed_maintenance_hold(node_name, observed)
            .await
    }

    async fn force_delete_host(
        &self,
        node_id: &str,
        dpu_device_names: &[String],
    ) -> Result<(), DpfError> {
        self.sdk.force_delete_host(node_id, dpu_device_names).await
    }

    async fn delete_host_bmc_credential_secrets(
        &self,
        node_id: &str,
        dpu_device_names: &[String],
    ) -> Result<bool, DpfError> {
        self.sdk
            .delete_host_bmc_credential_secrets(node_id, dpu_device_names)
            .await
    }

    async fn bmc_credential_resources_gone(
        &self,
        node_id: &str,
        device_id: &str,
    ) -> Result<bool, DpfError> {
        self.sdk
            .bmc_credential_resources_gone(node_id, &[device_id.to_string()])
            .await
    }

    async fn bmc_rotation_secret_exists(&self, secret_name: &str) -> Result<bool, DpfError> {
        use carbide_dpf::repository::BmcCredentialRepository;

        Ok(self
            .sdk
            .repo()
            .get_bmc_credential_secret(secret_name, self.sdk.namespace())
            .await?
            .is_some())
    }

    async fn reprovision_dpu(
        &self,
        dpu_device_name: &str,
        node_name: &str,
    ) -> Result<(), DpfError> {
        self.sdk.reprovision_dpu(dpu_device_name, node_name).await
    }

    async fn get_dpu_phase_observation(
        &self,
        device_id: &str,
        node_name: &str,
    ) -> Result<DpuPhaseObservation, DpfError> {
        self.sdk
            .get_dpu_phase_observation(device_id, node_name)
            .await
    }

    async fn get_dpu_phase_observations_for_deployment_type(
        &self,
        device_ids: &[String],
        node_name: &str,
        deployment_type: DpuDeploymentType,
    ) -> Result<Option<BTreeMap<String, DpuPhaseObservation>>, DpfError> {
        self.sdk
            .get_dpu_phase_observations_for_deployment_type(device_ids, node_name, deployment_type)
            .await
    }

    async fn delete_source_dpus_for_deployment_migration(
        &self,
        dpu_device_names: &[String],
        node_name: &str,
        source_deployment_type: DpuDeploymentType,
        target_deployment_type: DpuDeploymentType,
    ) -> Result<(), DpfError> {
        self.sdk
            .delete_source_dpus_for_deployment_migration(
                dpu_device_names,
                node_name,
                source_deployment_type,
                target_deployment_type,
            )
            .await
    }

    async fn is_reboot_required(&self, node_name: &str) -> Result<bool, DpfError> {
        self.sdk.is_reboot_required(node_name).await
    }

    async fn reboot_complete(&self, node_name: &str) -> Result<(), DpfError> {
        self.sdk.reboot_complete(node_name).await
    }

    fn deployment_type_for_dpu(
        &self,
        dpu: &DpuMachine,
        astra_nics: bool,
    ) -> Result<DpuDeploymentType, DpfError> {
        let product_name = dpu
            .status
            .hardware_info
            .as_ref()
            .and_then(|hw| hw.dmi_data.as_ref())
            .map(|d| d.product_name.trim())
            .filter(|s| !s.is_empty());

        let Some(product_name) = product_name else {
            return Err(DpfError::InvalidState(format!(
                "cannot determine DPU deployment type for machine {}: product name is absent",
                dpu.id,
            )));
        };

        // Only a BF3 or BF4 DPU can reach here.
        let deployment_type = if is_bf4_dmi_product(product_name) {
            if astra_nics {
                DpuDeploymentType::Bf4Astra
            } else {
                DpuDeploymentType::Bf4Generic
            }
        } else {
            DpuDeploymentType::Bf3
        };

        tracing::info!(
            machine_id = %dpu.id,
            product_name,
            astra_nics,
            ?deployment_type,
            "selected base DPF deployment type for DPU"
        );

        Ok(deployment_type)
    }

    async fn verify_node_labels(
        &self,
        node_name: &str,
        deployment_type: DpuDeploymentType,
    ) -> Result<bool, DpfError> {
        self.sdk
            .verify_node_labels(node_name, deployment_type)
            .await
    }

    async fn set_dpu_node_host_machine_id(
        &self,
        node_name: &str,
        host_machine_id: &str,
    ) -> Result<(), DpfError> {
        self.sdk
            .merge_dpu_node_labels(
                node_name,
                BTreeMap::from([(
                    HOST_MACHINE_ID_LABEL.to_string(),
                    host_machine_id.to_string(),
                )]),
            )
            .await
    }

    async fn transfer_dpu_node_deployment_labels(
        &self,
        node_name: &str,
        source_deployment_type: DpuDeploymentType,
        target_deployment_type: DpuDeploymentType,
    ) -> Result<(), DpfError> {
        self.sdk
            .transfer_dpu_node_deployment_labels(
                node_name,
                source_deployment_type,
                target_deployment_type,
            )
            .await
    }

    async fn snapshot_host(&self, node_name: &str) -> Result<HostDpfSnapshot, DpfError> {
        self.sdk.snapshot_host(node_name).await
    }

    async fn snapshot_host_overview(&self, node_name: &str) -> Result<serde_json::Value, DpfError> {
        self.sdk.snapshot_host_overview(node_name).await
    }

    async fn is_dpu_outdated(&self, dpu_name: &str) -> Result<bool, DpfError> {
        self.sdk.is_dpu_outdated(dpu_name).await
    }

    async fn list_service_template_versions(
        &self,
    ) -> Result<Vec<ServiceTemplateVersion>, DpfError> {
        self.sdk.list_service_template_versions().await
    }

    async fn get_service_versions_for_dpu(
        &self,
        dpu_name: &str,
    ) -> Result<Vec<DpuServiceVersion>, DpfError> {
        self.sdk.get_service_versions_for_dpu(dpu_name).await
    }

    async fn find_outdated_dpus_dpf(&self) -> Result<Vec<OutdatedDpfDpu>, DpfError> {
        let label_selector = format!("{CONTROLLED_DEVICE_LABEL}=true");
        let mismatches = self
            .sdk
            .find_outdated_dpus_dpf(Some(label_selector.as_str()))
            .await?;

        let mut out = Vec::with_capacity(mismatches.len());
        for m in mismatches {
            let Some(machine_id_str) = m.dpu_labels.get(DPU_MACHINE_ID_LABEL) else {
                tracing::warn!(
                    dpu_name = %m.dpu_cr_name,
                    label = DPU_MACHINE_ID_LABEL,
                    "Outdated DPU missing label; skipping"
                );
                continue;
            };
            let dpu_machine_id: DpuMachineId = match machine_id_str.parse() {
                Ok(id) => id,
                Err(e) => {
                    tracing::warn!(
                        dpu_name = %m.dpu_cr_name,
                        label_value = %machine_id_str,
                        label = DPU_MACHINE_ID_LABEL,
                        error = %e,
                        "Outdated DPU has invalid label; skipping"
                    );
                    continue;
                }
            };
            out.push(OutdatedDpfDpu {
                dpu_machine_id,
                target_source: m.target_source,
            });
        }
        Ok(out)
    }

    async fn create_dpu_service(
        &self,
        service: &DetachedDpuServiceDefinition,
    ) -> Result<DpuServiceObservation, DpfError> {
        self.sdk.create_dpu_service(service).await
    }

    async fn get_dpu_service(
        &self,
        service_name: &str,
        namespace: &str,
    ) -> Result<Option<DpuServiceObservation>, DpfError> {
        self.sdk.get_dpu_service(service_name, namespace).await
    }

    async fn patch_dpu_service(
        &self,
        service_name: &str,
        namespace: &str,
        patch: serde_json::Value,
    ) -> Result<DpuServiceObservation, DpfError> {
        self.sdk
            .patch_dpu_service(service_name, namespace, patch)
            .await
    }

    async fn delete_dpu_service(
        &self,
        service_name: &str,
        namespace: &str,
        preconditions: &DpfDeletePreconditions,
    ) -> Result<(), DpfError> {
        self.sdk
            .delete_dpu_service(service_name, namespace, preconditions)
            .await
    }

    async fn list_detached_dpu_service_interfaces<'a>(
        &self,
        label_selector: Option<&'a str>,
    ) -> Result<Vec<DetachedDpfResourceObservation>, DpfError> {
        self.sdk
            .list_detached_dpu_service_interfaces(label_selector)
            .await
    }

    async fn get_detached_dpu_service_interface(
        &self,
        name: &str,
    ) -> Result<Option<DetachedDpfResourceObservation>, DpfError> {
        self.sdk.get_detached_dpu_service_interface(name).await
    }

    async fn create_detached_dpu_service_interface(
        &self,
        definition: &DetachedDpuServiceInterfaceDefinition,
    ) -> Result<DetachedDpfResourceObservation, DpfError> {
        self.sdk
            .create_detached_dpu_service_interface(definition)
            .await
    }

    async fn patch_detached_dpu_service_interface(
        &self,
        name: &str,
        patch: serde_json::Value,
    ) -> Result<DetachedDpfResourceObservation, DpfError> {
        self.sdk
            .patch_detached_dpu_service_interface(name, patch)
            .await
    }

    async fn delete_detached_dpu_service_interface(
        &self,
        name: &str,
        preconditions: &DpfDeletePreconditions,
    ) -> Result<(), DpfError> {
        self.sdk
            .delete_detached_dpu_service_interface(name, preconditions)
            .await
    }

    async fn list_detached_dpu_service_chains<'a>(
        &self,
        label_selector: Option<&'a str>,
    ) -> Result<Vec<DetachedDpfResourceObservation>, DpfError> {
        self.sdk
            .list_detached_dpu_service_chains(label_selector)
            .await
    }

    async fn get_detached_dpu_service_chain(
        &self,
        name: &str,
    ) -> Result<Option<DetachedDpfResourceObservation>, DpfError> {
        self.sdk.get_detached_dpu_service_chain(name).await
    }

    async fn create_detached_dpu_service_chain(
        &self,
        definition: &DetachedDpuServiceChainDefinition,
    ) -> Result<DetachedDpfResourceObservation, DpfError> {
        self.sdk.create_detached_dpu_service_chain(definition).await
    }

    async fn patch_detached_dpu_service_chain(
        &self,
        definition: &DetachedDpuServiceChainDefinition,
        preconditions: &DpfResourcePreconditions,
    ) -> Result<DetachedDpfResourceObservation, DpfError> {
        self.sdk
            .patch_detached_dpu_service_chain(definition, preconditions)
            .await
    }

    async fn delete_detached_dpu_service_chain(
        &self,
        name: &str,
        preconditions: &DpfDeletePreconditions,
    ) -> Result<(), DpfError> {
        self.sdk
            .delete_detached_dpu_service_chain(name, preconditions)
            .await
    }

    /// Forwards Node identity backfill to DpfSdk so machine reconciliation uses its fenced update.
    async fn ensure_dpu_device_node_identity(
        &self,
        dpu_device_name: &str,
        dpu_id: DpuMachineId,
    ) -> Result<(), DpfError> {
        self.sdk
            .ensure_dpu_device_node_identity(dpu_device_name, dpu_id)
            .await
    }

    /// Resolves DPU/device pairs through DpfSdk so callers can retain the actual remote Node UIDs.
    async fn resolve_service_vpc_nodes(
        &self,
        devices: &BTreeMap<DpuMachineId, String>,
        deadline: tokio::time::Instant,
    ) -> Result<BTreeMap<DpuMachineId, ServiceVpcNodeIdentity>, DpfError> {
        self.sdk.resolve_service_vpc_nodes(devices, deadline).await
    }

    /// Reads chain evidence through DpfSdk so callers receive its ordered identity checks.
    async fn observe_service_vpc_chains(
        &self,
        requests: &[ServiceVpcChainRequest],
        deadline: tokio::time::Instant,
    ) -> Vec<ServiceVpcChainObservation> {
        self.sdk
            .observe_service_vpc_chains(requests, deadline)
            .await
    }

    async fn get_dpu_device_placement(
        &self,
        dpu_device_name: &str,
        expected_dpu_id: Option<DpuMachineId>,
    ) -> Result<carbide_dpf::DpuDevicePlacementObservation, DpfError> {
        self.sdk
            .get_dpu_device_placement(dpu_device_name, expected_dpu_id)
            .await
    }

    async fn patch_dpu_device_placement(
        &self,
        dpu_device_name: &str,
        changes: BTreeMap<String, Option<String>>,
        config_version: &str,
        preconditions: &DpfResourcePreconditions,
    ) -> Result<(), DpfError> {
        self.sdk
            .patch_dpu_device_placement(dpu_device_name, changes, config_version, preconditions)
            .await
    }

    async fn merge_dpu_device_node_labels(
        &self,
        dpu_device_name: &str,
        changes: BTreeMap<String, Option<String>>,
    ) -> Result<(), DpfError> {
        self.sdk
            .merge_dpu_device_node_labels(dpu_device_name, changes)
            .await
    }

    async fn get_dpu_device_node_labels(
        &self,
        dpu_device_name: &str,
    ) -> Result<BTreeMap<String, String>, DpfError> {
        self.sdk.get_dpu_device_node_labels(dpu_device_name).await
    }
}

#[cfg(test)]
mod bmc_password_tests {
    use carbide_secrets::MemoryCredentialStore;
    use carbide_secrets::credentials::{CredentialKey, CredentialWriter, Credentials};
    use carbide_test_harness::prelude::{sqlx_test, sqlx_testing};

    use super::*;

    #[sqlx_test]
    async fn initial_dpu_credential_uses_confirmed_version_and_waits_for_rotation(pool: PgPool) {
        use carbide_secrets::credentials::BmcCredentialType;
        use db::credential_rotation::{
            CredentialRotationType, mark_device_rotating_to_version, record_device_enrolled,
        };

        let store = MemoryCredentialStore::default();
        let mac = "02:00:00:00:00:01".parse().unwrap();
        assert!(
            initial_dpu_bmc_credential(&store, &pool, mac)
                .await
                .is_err()
        );
        let mut conn = pool.acquire().await.unwrap();
        record_device_enrolled(&mut conn, mac, CredentialRotationType::Bmc, Some(3))
            .await
            .unwrap();
        assert!(
            initial_dpu_bmc_credential(&store, &pool, mac)
                .await
                .is_err()
        );
        store
            .set_credentials(
                &CredentialKey::BmcCredentials {
                    credential_type: BmcCredentialType::BmcRoot {
                        bmc_mac_address: mac,
                    },
                },
                &Credentials::new("admin", "established-password"),
            )
            .await
            .unwrap();
        assert_eq!(
            initial_dpu_bmc_credential(&store, &pool, mac)
                .await
                .unwrap(),
            (Some(3), "established-password".to_string())
        );

        mark_device_rotating_to_version(&mut conn, mac, CredentialRotationType::Bmc, 4)
            .await
            .unwrap();
        assert!(
            initial_dpu_bmc_credential(&store, &pool, mac)
                .await
                .is_err()
        );

        let retained_mac = "02:00:00:00:00:02".parse().unwrap();
        store
            .set_credentials(
                &CredentialKey::BmcCredentials {
                    credential_type: BmcCredentialType::BmcRoot {
                        bmc_mac_address: retained_mac,
                    },
                },
                &Credentials::new("admin", "retained-password"),
            )
            .await
            .unwrap();
        assert_eq!(
            initial_dpu_bmc_credential(&store, &pool, retained_mac)
                .await
                .unwrap(),
            (None, "retained-password".to_string())
        );
        assert!(
            db::credential_rotation::device_rotation_operation_state(
                &pool,
                CredentialRotationType::Bmc,
                retained_mac,
            )
            .await
            .unwrap()
            .is_none()
        );

        record_device_enrolled(&mut conn, retained_mac, CredentialRotationType::Bmc, None)
            .await
            .unwrap();
        assert_eq!(
            initial_dpu_bmc_credential(&store, &pool, retained_mac)
                .await
                .unwrap(),
            (None, "retained-password".to_string())
        );
    }

    #[test]
    fn empty_password_preserves_local_v0_source_policy() {
        assert!(matches!(
            require_nonempty_bmc_password(String::new(), true),
            Err(DpfError::LocalBmcPasswordSourceUnavailable(_))
        ));
        assert!(matches!(
            require_nonempty_bmc_password(String::new(), false),
            Err(DpfError::BmcPasswordSourceUnavailable(_))
        ));
    }

    #[tokio::test]
    async fn unresolved_target_fails_closed_only_when_local_v0_is_unavailable() {
        let store = MemoryCredentialStore::default();
        let error = DpfError::InvalidState("rotation table unavailable".to_string());
        assert!(matches!(
            classify_unresolved_rotation_target(&store, error, true).await,
            DpfError::LocalBmcPasswordSourceUnavailable(_)
        ));

        let key = CredentialKey::BmcCredentials {
            credential_type: carbide_secrets::credentials::BmcCredentialType::SiteWideRoot,
        };
        store
            .set_credentials(&key, &Credentials::new("root", "local-password"))
            .await
            .expect("seed local v0");
        let error = DpfError::InvalidState("rotation table unavailable".to_string());
        assert!(matches!(
            classify_unresolved_rotation_target(&store, error, true).await,
            DpfError::InvalidState(_)
        ));

        let empty_store = MemoryCredentialStore::default();
        let error = DpfError::InvalidState("rotation table unavailable".to_string());
        assert!(matches!(
            classify_unresolved_rotation_target(&empty_store, error, false).await,
            DpfError::InvalidState(_)
        ));
    }
}

#[cfg(test)]
mod watched_phase_tests {
    use carbide_dpf::DpuPhase;
    use carbide_instrument::testing::capture_logs;
    use carbide_test_support::value_scenarios;
    use serde_json::json;

    use super::*;

    const NODE_NAME: &str = "node-aa-bb-cc-dd-ee-ff";
    const DEVICE_NAME: &str = "device-11-22-33-44-55-66";
    const DPU_NAME: &str = "node-aa-bb-cc-dd-ee-ff-device-11-22-33-44-55-66";
    const SECOND_DPU_NAME: &str = "node-aa-bb-cc-dd-ee-ff-device-11-22-33-44-55-67";
    const DPU_MACHINE_ID: &str = "fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng";
    const TRANSITION_TIME: &str = "2026-01-01T10:40:00Z";

    /// Verifies the placements that decide what an operator sees: a phase DPF never ends is
    /// watched, while its queue, the phases it times out itself, the maintenance hold and a
    /// provisioned DPU stay silent however long a DPU is in them.
    #[test]
    fn phases_dpf_never_ends_are_watched() {
        value_scenarios!(
            // Whether a DPU seen in the phase is due a warning once it has been there for the
            // threshold.
            run = |phase: DpuStatusPhase| {
                let start = Instant::now();
                let mut phases = WatchedPhases::default();
                phases.observe(DPU_NAME, None, &phase, start);
                phases
                    .observe(DPU_NAME, None, &phase, start + DPU_PHASE_WARN_AFTER)
                    .is_some()
            };

            "DPF never ends the phase" {
                DpuStatusPhase::DpuClusterConfig => true,
                // DPF's limit on this one is off by default.
                DpuStatusPhase::NodeEffectRemoval => true,
            }

            "hold, queue, DPF's own timeout, provisioned, or failed" {
                DpuStatusPhase::NodeEffect => false,
                DpuStatusPhase::Pending => false,
                DpuStatusPhase::OsInstalling => false,
                DpuStatusPhase::UpdateFirmware => false,
                DpuStatusPhase::Ready => false,
                // The Error phase has its own log line.
                DpuStatusPhase::Error => false,
            }
        );
    }

    /// Verifies that a DPU is due a warning only after DPF has kept it in one watched phase for
    /// the threshold, that the warning repeats no faster than the interval, and that leaving the
    /// phase starts over, so normal progress and redelivered events stay silent.
    #[test]
    fn warning_is_due_after_time_in_one_watched_phase() {
        value_scenarios!(
            // Each sighting is `(minutes since the first sighting, phase)`. The result is the time
            // in phase, in minutes, reported for each sighting that is due a warning.
            run = |sightings: Vec<(u64, DpuStatusPhase)>| {
                let start = Instant::now();
                let mut phases = WatchedPhases::default();
                sightings
                    .into_iter()
                    .map(|(minutes, phase)| {
                        let now = start + Duration::from_secs(minutes * 60);
                        phases
                            .observe(DPU_NAME, None, &phase, now)
                            .map(|time_in_phase| time_in_phase.as_secs() / 60)
                    })
                    .collect::<Vec<_>>()
            };

            "same phase before and at the threshold" {
                vec![
                    (0, DpuStatusPhase::DpuClusterConfig),
                    (29, DpuStatusPhase::DpuClusterConfig),
                    (30, DpuStatusPhase::DpuClusterConfig),
                ] => vec![None, None, Some(30)],
            }

            "same phase before and at the reminder interval" {
                // The interval runs from the previous warning, not from the threshold.
                vec![
                    (0, DpuStatusPhase::DpuClusterConfig),
                    (45, DpuStatusPhase::DpuClusterConfig),
                    (74, DpuStatusPhase::DpuClusterConfig),
                    (75, DpuStatusPhase::DpuClusterConfig),
                ] => vec![None, Some(45), None, Some(75)],
            }

            "another watched phase" {
                vec![
                    (0, DpuStatusPhase::PrepareBfb),
                    (20, DpuStatusPhase::DpuClusterConfig),
                    (49, DpuStatusPhase::DpuClusterConfig),
                    (50, DpuStatusPhase::DpuClusterConfig),
                ] => vec![None, None, None, Some(30)],
            }

            "phase that is not watched, then back" {
                // The wait for a host reboot is silent however long it lasts, and the time before
                // it counts for nothing, so a DPU that keeps cycling through one is never due.
                vec![
                    (0, DpuStatusPhase::DpuConfig),
                    (20, DpuStatusPhase::Rebooting),
                    (60, DpuStatusPhase::Rebooting),
                    (65, DpuStatusPhase::DpuConfig),
                    (94, DpuStatusPhase::DpuConfig),
                    (95, DpuStatusPhase::DpuConfig),
                ] => vec![None, None, None, None, None, Some(30)],
            }
        );
    }

    /// Verifies that a DPU created under the name of an earlier one starts its own count, so it is
    /// not reported as stuck for the time its predecessor spent in the same phase.
    #[test]
    fn replacement_dpu_with_the_same_name_starts_its_own_count() {
        let start = Instant::now();
        let mut phases = WatchedPhases::default();
        let mut observe = |minutes: u64, uid| {
            phases.observe(
                DPU_NAME,
                Some(uid),
                &DpuStatusPhase::Initializing,
                start + Duration::from_secs(minutes * 60),
            )
        };

        assert_eq!(observe(0, "uid-1"), None);
        assert_eq!(observe(30, "uid-2"), None);
        assert_eq!(observe(59, "uid-2"), None);
        assert_eq!(observe(60, "uid-2"), Some(DPU_PHASE_WARN_AFTER));
    }

    /// Verifies the warning an operator searches for. It is written once the DPU has been seen in
    /// one watched phase for the threshold, with a separate count for each DPU. It carries the
    /// DPU's identity, the phase, the time in it and the condition DPF changed last, and leaves
    /// out the fields the DPU has no value for.
    #[tokio::test(start_paused = true)]
    async fn stuck_dpu_is_warned_with_identity_phase_and_latest_condition() {
        let condition_fields = [
            "condition_type",
            "condition_status",
            "reason",
            "condition_message",
            "condition_last_transition_time",
        ];
        let firmware_check = [
            "DPUClusterReady",
            "False",
            "CheckFwVersionError",
            "DPU UEFI version 4.9.0 was not updated, expected 4.13.0",
            TRANSITION_TIME,
        ];

        for (machine_id, latest) in [(Some(DPU_MACHINE_ID), Some(firmware_check)), (None, None)] {
            let phases = Mutex::new(WatchedPhases::default());
            let warnings = |event: &DpuEvent| {
                capture_logs(|| warn_if_phase_stuck(&phases, event))
                    .into_iter()
                    .filter(|log| log.level == tracing::Level::WARN)
                    .collect::<Vec<_>>()
            };
            let event = DpuEvent {
                dpu_name: DPU_NAME.to_string(),
                uid: None,
                device_name: DEVICE_NAME.to_string(),
                node_name: NODE_NAME.to_string(),
                phase: DpuPhase::from(DpuStatusPhase::DpuClusterConfig),
                status_phase: DpuStatusPhase::DpuClusterConfig,
                labels: machine_id
                    .map(|id| (DPU_MACHINE_ID_LABEL.to_string(), id.to_string()))
                    .into_iter()
                    .collect(),
                latest_condition: latest.map(|[condition_type, status, reason, message, time]| {
                    serde_json::from_value(json!({
                        "type": condition_type,
                        "status": status,
                        "reason": reason,
                        "message": message,
                        "lastTransitionTime": time,
                    }))
                    .expect("condition fixture deserializes")
                }),
            };
            // The node's other DPU is in a different phase and must not disturb this one's count.
            let sibling = DpuEvent {
                dpu_name: SECOND_DPU_NAME.to_string(),
                phase: DpuPhase::from(DpuStatusPhase::PrepareBfb),
                status_phase: DpuStatusPhase::PrepareBfb,
                ..event.clone()
            };

            assert!(warnings(&event).is_empty());
            tokio::time::advance(DPU_PHASE_WARN_AFTER / 2).await;
            assert!(warnings(&sibling).is_empty());
            tokio::time::advance(DPU_PHASE_WARN_AFTER / 2).await;
            let logs = warnings(&event);

            assert_eq!(logs.len(), 1, "{machine_id:?}");
            let log = &logs[0];
            assert_eq!(log.message, "DPF DPU has not left its provisioning phase");
            assert_eq!(log.field("dpu_name"), Some(DPU_NAME));
            assert_eq!(log.field("device_name"), Some(DEVICE_NAME));
            assert_eq!(log.field("node"), Some(NODE_NAME));
            assert_eq!(log.field("dpu_machine_id"), machine_id);
            assert_eq!(log.field("phase"), Some("DpuClusterConfig"));
            assert_eq!(log.field("time_in_phase_minutes"), Some("30"));
            assert_eq!(
                condition_fields.map(|field| log.field(field)),
                latest.map_or([None; 5], |values| values.map(Some)),
            );
        }
    }
}

#[cfg(test)]
mod label_tests {
    use super::*;

    #[test]
    fn host_bmc_ip_labels_preserve_ipv4_and_encode_ipv6() {
        let labeler = CarbideDPFLabeler::new("test/deployment".to_string());
        for (address, expected) in [
            ("192.0.2.10", "192.0.2.10"),
            ("::1", "0000-0000-0000-0000-0000-0000-0000-0001"),
            ("2001:db8::", "2001-0db8-0000-0000-0000-0000-0000-0000"),
        ] {
            let host_bmc_ip = address.parse().unwrap();
            let device = DpuDeviceInfo {
                device_id: "device-1".to_string(),
                dpu_bmc_ip: "192.0.2.20".parse().unwrap(),
                host_bmc_ip,
                serial_number: "SN1".to_string(),
                dpu_machine_id: "machine-1".to_string(),
                is_primary: true,
            };
            let node = DpuNodeInfo {
                node_id: "node-1".to_string(),
                host_bmc_ip,
                host_machine_id: "host-machine-1".to_string(),
                device_ids: vec![device.device_id.clone()],
                deployment_type: DpuDeploymentType::Bf3,
            };
            assert_eq!(labeler.device_labels(&device)[HOST_BMC_IP_LABEL], expected);
            assert_eq!(
                labeler.node_context_labels(&node)[HOST_BMC_IP_LABEL],
                expected
            );
            assert_eq!(
                expected.replace('-', ":").parse::<IpAddr>().unwrap(),
                host_bmc_ip
            );
        }
    }

    #[test]
    fn node_context_labels_identify_host_machine() {
        let labeler = CarbideDPFLabeler::new("test/deployment".to_string());
        let node = DpuNodeInfo {
            node_id: "node-1".to_string(),
            host_bmc_ip: "192.0.2.10".parse().unwrap(),
            host_machine_id: "host-machine-1".to_string(),
            device_ids: vec!["device-1".to_string()],
            deployment_type: DpuDeploymentType::Bf3,
        };
        assert_eq!(
            labeler.node_context_labels(&node)[HOST_MACHINE_ID_LABEL],
            "host-machine-1"
        );
    }
}
