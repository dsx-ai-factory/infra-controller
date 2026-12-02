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

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use carbide_dpf::types::{
    DetachedDpfResourceObservation, DetachedDpuServiceChainDefinition,
    DetachedDpuServiceDefinition, DetachedDpuServiceInterfaceDefinition, DpfDeletePreconditions,
    DpfResourcePreconditions, DpuServiceObservation, DpuServiceVersion, HostDpfSnapshot,
    ServiceTemplateVersion, ServiceVpcChainObservation, ServiceVpcChainRequest,
    ServiceVpcNodeIdentity,
};
use carbide_dpf::{
    AstraRoutePrefixes, BmcCredentialObservation, BmcPasswordProvider, DPU_ENABLED_NODE_LABEL,
    DpfError, DpfSdk, DpuDeploymentType, DpuDeviceInfo, DpuNodeInfo, DpuPhaseObservation,
    DpuWatcher, KubeRepository, ResourceLabeler, node_id_from_dpu_node_cr_name,
};
use carbide_uuid::machine::{DpuMachineId, HostMachineId};
use futures::future::BoxFuture;
use model::dpu_machine_update::OutdatedDpfDpu;
use model::expected_machine::ExpectedMachine;
use model::machine::{DpuMachine, ManagedHostStateSnapshot};
use model::machine_pending_action::{MachinePendingAction, MachinePendingActionKind};
use sqlx::PgPool;
use state_controller::controller::Enqueuer;
use tokio::task::JoinSet;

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

    /// Get any observed DPUService by name for ownership and convergence checks.
    async fn get_dpu_service(
        &self,
        service_name: &str,
    ) -> Result<Option<DpuServiceObservation>, DpfError>;

    /// Apply an RFC 6902 JSON Patch to a detached DPUService.
    async fn patch_dpu_service(
        &self,
        service_name: &str,
        patch: serde_json::Value,
    ) -> Result<DpuServiceObservation, DpfError>;

    /// Delete the exact detached DPUService identified by Kubernetes preconditions.
    async fn delete_dpu_service(
        &self,
        service_name: &str,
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
///   creation and propagate to DPU CRs, but are not part of selectors.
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
        BTreeMap::from([(
            HOST_BMC_IP_LABEL.to_string(),
            host_bmc_ip_label_value(info.host_bmc_ip),
        )])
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
            .on_dpu_event(|event| async move {
                tracing::debug!(
                    dpu_name = %event.dpu_name,
                    device_name = %event.device_name,
                    node = %event.node_name,
                    phase = ?event.phase,
                    "DPF DPU event"
                );
                Ok(())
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
                let sdk = sdk.clone();
                let db_pool = db_pool.clone();
                move |event| {
                    let sdk = sdk.clone();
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
                            Some(Box::pin(sdk.maintenance_hold_is_active(&event.node_name))),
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

/// Observe the live maintenance without holding a database connection across the GET.
async fn record_pending_service_sync(
    db_pool: &PgPool,
    host_machine_id: &HostMachineId,
    hold_is_active: impl Future<Output = Result<bool, DpfError>>,
) -> Result<Option<MachinePendingAction>, DpfError> {
    let db_error = |e: db::DatabaseError| {
        DpfError::InvalidState(format!(
            "DB error recording pending action for machine {host_machine_id}: {e}"
        ))
    };
    let acquire_error = |e| db_error(db::DatabaseError::acquire(e));
    let observation = {
        let mut conn = db_pool.acquire().await.map_err(acquire_error)?;
        db::machine_pending_action::begin_observation(
            &mut conn,
            host_machine_id,
            MachinePendingActionKind::DpuServiceSync,
        )
        .await
        .map_err(db_error)?
    };
    if !hold_is_active.await? {
        return Ok(None);
    }
    let mut conn = db_pool.acquire().await.map_err(acquire_error)?;
    let db::ConditionalWrite::Applied(action) = observation
        .request_if_current(&mut conn)
        .await
        .map_err(db_error)?
    else {
        return Err(DpfError::InvalidState(format!(
            "Maintenance release raced with observation for machine {host_machine_id}; recheck the hold"
        )));
    };
    Ok(Some(action))
}

/// Look up a host by DPUNode CR name and enqueue it for state handling.
/// CR name format: `node-{dpf_id}`, where `dpf_id` is the host's BMC MAC
/// address with colons replaced by hyphens.
///
/// Maintenance notifications record an active hold before enqueueing the host.
/// The queue itself cannot carry that signal: it stores only an object id and
/// coalesces duplicates, so this enqueue is indistinguishable from the periodic
/// sweep's and is dropped outright if the sweep queued the host first.
async fn enqueue_host(
    db_pool: &PgPool,
    node_name: &str,
    reason: &str,
    maintenance_hold: Option<BoxFuture<'_, Result<bool, DpfError>>>,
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
    let marker_error = match maintenance_hold {
        Some(hold) => match record_pending_service_sync(db_pool, &host_machine_id, hold).await {
            Ok(None) => None,
            Ok(Some(action)) => {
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
    ) -> Result<Option<DpuServiceObservation>, DpfError> {
        self.sdk.get_dpu_service(service_name).await
    }

    async fn patch_dpu_service(
        &self,
        service_name: &str,
        patch: serde_json::Value,
    ) -> Result<DpuServiceObservation, DpfError> {
        self.sdk.patch_dpu_service(service_name, patch).await
    }

    async fn delete_dpu_service(
        &self,
        service_name: &str,
        preconditions: &DpfDeletePreconditions,
    ) -> Result<(), DpfError> {
        self.sdk
            .delete_dpu_service(service_name, preconditions)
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
mod maintenance_tests {
    use carbide_test_harness::prelude::{sqlx_test, sqlx_testing};
    use model::test_support::machine_snapshot::host_machine_id;

    use super::*;

    #[sqlx_test]
    async fn maintenance_callbacks_wake_provisioning_and_only_record_active_holds(
        pool: PgPool,
    ) -> eyre::Result<()> {
        let host = host_machine_id();
        let node = "node-02-00-00-00-00-01";
        sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
            .bind(host)
            .execute(&pool)
            .await?;
        sqlx::query("WITH segment AS (
               INSERT INTO network_segments (name, version, network_segment_type)
               VALUES ('maintenance-bmc', 'V1-T1', 'underlay') RETURNING id
            ) INSERT INTO machine_interfaces
               (machine_id, segment_id, mac_address, primary_interface, hostname, association_type, interface_type)
               SELECT $1, id, '02:00:00:00:00:01', false, 'bmc', 'Machine', 'Bmc' FROM segment")
            .bind(host)
            .execute(&pool)
            .await?;

        for (hold, retry, outstanding) in [
            (
                Err(DpfError::not_found("DPUNodeMaintenance", node)),
                true,
                false,
            ),
            (Ok(false), false, false),
            (Ok(true), false, true),
        ] {
            let result = enqueue_host(
                &pool,
                node,
                "maintenance",
                Some(Box::pin(std::future::ready(hold))),
            )
            .await;
            assert_eq!(result.is_err(), retry);
            let queued = sqlx::query(
                "DELETE FROM machine_state_controller_queued_objects WHERE object_id = $1",
            )
            .bind(host.to_string())
            .execute(&pool)
            .await?;
            assert_eq!(
                queued.rows_affected(),
                1,
                "every maintenance callback wakes provisioning"
            );
            assert_eq!(
                db::machine_pending_action::is_outstanding(
                    &pool,
                    host.as_machine_id(),
                    MachinePendingActionKind::DpuServiceSync
                )
                .await?,
                outstanding
            );
        }
        // Another DPU's GET saw the same active hold, but release commits
        // before that GET delivers its result to this callback.
        let late_read = async {
            let mut conn = pool.acquire().await.unwrap();
            assert!(
                db::machine_pending_action::complete(
                    &mut conn,
                    host.as_machine_id(),
                    MachinePendingActionKind::DpuServiceSync,
                    model::machine_pending_action::MachinePendingActionActor::Automatic,
                )
                .await
                .unwrap()
            );
            Ok(true)
        };
        assert!(
            enqueue_host(&pool, node, "maintenance", Some(Box::pin(late_read)))
                .await
                .is_err()
        );
        let history =
            db::machine_pending_action::find_all_for_machine(&pool, host.as_machine_id()).await?;
        assert_eq!(history.len(), 1);
        assert!(!history[0].is_outstanding());
        Ok(())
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
}
