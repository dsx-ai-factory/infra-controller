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

//! DPF SDK - High-level interface for DPF operations.

mod bmc_credentials;
mod host_snapshot;
mod node_identity;
mod service_vpc;
mod version;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub use bmc_credentials::{
    BmcCredentialFailureReason, BmcCredentialHealth, BmcCredentialObservation,
    bmc_credential_secret_name,
};
use carbide_utils::none_if_empty::NoneIfEmpty;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::core::ObjectMeta;
use model::expected_machine::{ExpectedInterface, ExpectedMachine};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::crds::bfbs_generated::{BFB, BfbSpec};
use crate::crds::bluefieldsoftwares_generated::{BlueFieldSoftware, BlueFieldSoftwareSpec};
use crate::crds::dpudeployments_generated::{
    DPUDeployment, DpuDeploymentDpus, DpuDeploymentDpusDpuSetStrategy,
    DpuDeploymentDpusDpuSetStrategyType, DpuDeploymentDpusDpuSets,
    DpuDeploymentDpusDpuSetsDpuNodeSelector, DpuDeploymentDpusNodeEffect,
    DpuDeploymentServiceChains, DpuDeploymentServiceChainsSwitches,
    DpuDeploymentServiceChainsSwitchesPorts, DpuDeploymentServiceChainsSwitchesPortsService,
    DpuDeploymentServiceChainsSwitchesPortsServiceInterface,
    DpuDeploymentServiceChainsUpgradePolicy, DpuDeploymentServices, DpuDeploymentServicesDependsOn,
    DpuDeploymentSpec,
};
use crate::crds::dpudevices_generated::{
    DPUDevice, DpuDeviceBmcFactoryResetPolicy, DpuDeviceCluster, DpuDeviceSpec,
};
use crate::crds::dpunodes_generated::{
    DPUNode, DpuNodeDpus, DpuNodeNodeRebootMethod, DpuNodeNodeRebootMethodExternal, DpuNodeSpec,
};
use crate::crds::dpus_generated::DPU;
use crate::crds::dpuservicechains_generated::DPUServiceChain;
use crate::crds::dpuserviceconfigurations_generated::{
    DPUServiceConfiguration, DpuServiceConfigurationInterfaces,
    DpuServiceConfigurationServiceConfiguration,
    DpuServiceConfigurationServiceConfigurationConfigPorts,
    DpuServiceConfigurationServiceConfigurationConfigPortsPorts,
    DpuServiceConfigurationServiceConfigurationConfigPortsPortsProtocol,
    DpuServiceConfigurationServiceConfigurationConfigPortsServiceType,
    DpuServiceConfigurationServiceConfigurationHelmChart,
    DpuServiceConfigurationServiceConfigurationMetadata,
    DpuServiceConfigurationServiceConfigurationServiceDaemonSet,
    DpuServiceConfigurationServiceConfigurationServiceDaemonSetUpdateStrategy,
    DpuServiceConfigurationServiceConfigurationServiceDaemonSetUpdateStrategyRollingUpdate,
    DpuServiceConfigurationSpec, DpuServiceConfigurationUpgradePolicy,
};
use crate::crds::dpuserviceinterfaces_generated::{
    DPUServiceInterface, DpuServiceInterfaceSpec, DpuServiceInterfaceTemplate,
    DpuServiceInterfaceTemplateSpec, DpuServiceInterfaceTemplateSpecNodeSelector,
    DpuServiceInterfaceTemplateSpecTemplate, DpuServiceInterfaceTemplateSpecTemplateMetadata,
    DpuServiceInterfaceTemplateSpecTemplateSpec,
    DpuServiceInterfaceTemplateSpecTemplateSpecInterfaceType,
    DpuServiceInterfaceTemplateSpecTemplateSpecPatch,
    DpuServiceInterfaceTemplateSpecTemplateSpecPf,
    DpuServiceInterfaceTemplateSpecTemplateSpecPfNicSelector,
    DpuServiceInterfaceTemplateSpecTemplateSpecPfNicSelectorType,
    DpuServiceInterfaceTemplateSpecTemplateSpecPhysical,
    DpuServiceInterfaceTemplateSpecTemplateSpecVf,
    DpuServiceInterfaceTemplateSpecTemplateSpecVfNicSelector,
    DpuServiceInterfaceTemplateSpecTemplateSpecVfNicSelectorType,
};
use crate::crds::dpuservicenads_generated::{
    DPUServiceNAD, DpuServiceNadResourceType, DpuServiceNadSpec,
};
use crate::crds::dpuservices_generated::{
    DPUService, DpuServiceHelmChart, DpuServiceHelmChartSource, DpuServiceSecurity,
    DpuServiceSecuritySpiffe, DpuServiceServiceDaemonSet, DpuServiceServiceDaemonSetNodeSelector,
    DpuServiceServiceDaemonSetNodeSelectorNodeSelectorTerms,
    DpuServiceServiceDaemonSetNodeSelectorNodeSelectorTermsMatchExpressions,
    DpuServiceServiceDaemonSetUpdateStrategy,
    DpuServiceServiceDaemonSetUpdateStrategyRollingUpdate, DpuServiceSpec,
};
use crate::crds::dpuservicetemplates_generated::{
    DPUServiceTemplate, DpuServiceTemplateHelmChart, DpuServiceTemplateHelmChartSource,
    DpuServiceTemplateSpec,
};
use crate::error::DpfError;
use crate::repository::{
    BfbRepository, BlueFieldSoftwareRepository, DpfOperatorConfigRepository,
    DpuDeploymentRepository, DpuDeviceRepository, DpuFlavorRepository, DpuFlavorTemplateRepository,
    DpuNodeMaintenanceRepository, DpuNodeRepository, DpuRepository, DpuServiceChainRepository,
    DpuServiceConfigurationRepository, DpuServiceInterfaceRepository, DpuServiceNADRepository,
    DpuServiceRepository, DpuServiceTemplateRepository, K8sConfigRepository,
};
use crate::service_vpc_slot::MAX_HBN_SERVICE_INTERFACES;
use crate::types::{
    AstraRoutePrefixes, BlueFieldSoftwareParams, BmcPasswordProvider, ConfigPortsServiceType,
    DHCP_SERVER_SERVICE_NAME, DOCA_HBN_SERVICE_NAME, DOCA_WEAVE_DHCP_AGENT_PF_TOTAL_SF,
    DPU_AGENT_SERVICE_NAME, DPU_ENABLED_NODE_LABEL, DPU_MACHINE_ID_LABEL, DTS_SERVICE_NAME,
    DetachedDpfResourceObservation, DetachedDpuServiceChainDefinition,
    DetachedDpuServiceDefinition, DetachedDpuServiceInterface,
    DetachedDpuServiceInterfaceDefinition, DpfDeletePreconditions, DpfInterceptBridging,
    DpfResourcePreconditions, DpuDeploymentType, DpuDeviceInfo, DpuDeviceSummary,
    DpuFailureObservation, DpuMismatch, DpuNodeInfo, DpuNodeSummary, DpuPhase, DpuPhaseObservation,
    DpuServiceDaemonSetObservation, DpuServiceHelmChartObservation, DpuServiceInterfacePatch,
    DpuServiceInterfaceTemplateDefinition, DpuServiceInterfaceTemplateType, DpuServiceObservation,
    DpuServiceSecurityObservation, DpuServiceVersion, DpuSummary, FMDS_SERVICE_NAME,
    HostDpfSnapshot, InitDpfResourcesConfig, MAX_BLUEFIELD_VFS_PER_PF, OTEL_COLLECTOR_SERVICE_NAME,
    PF_TOTAL_SF_BF4_ASTRA_FUDGE, SERVICE_VPC_CHAIN_REGISTRATION_UID_LABEL,
    SERVICE_VPC_CHAIN_SELECTOR_VERSION_ANNOTATION, ServiceConfigPortProtocol, ServiceDefinition,
    ServiceNAD, ServiceNADResourceType, ServiceTemplateVersion, latest_condition,
};
#[cfg(test)]
use crate::types::{DEFAULT_PF_TOTAL_SF_RESERVED, InitDpfResourcesConfigBuilder};
use crate::watcher::DpuWatcherBuilder;

const SECRET_NAME: &str = "bmc-shared-password";
const BFB_NAME_PREFIX: &str = "bf-bundle";
const BLUEFIELD_SOFTWARE_NAME_PREFIX: &str = "bf-software";
/// Label set by DPF on deployment-owned resources and propagated to the corresponding
/// DPU-cluster Node. Value format: `<namespace>_<deployment_name>`.
const DPU_OWNED_BY_DEPLOYMENT_LABEL: &str = "svc.dpu.nvidia.com/owned-by-dpudeployment";
const SERVICE_INTERFACE_MIGRATION_BLOCKED_LOG_DELAY: Duration = Duration::from_secs(10 * 60);
// Bound optional startup cleanup to two minutes for the whole batch, including lookup,
// delete, and finalizer polling, so stuck deletion cannot indefinitely delay the API listener.
const STALE_PF1_INTERFACE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const SERVICE_INTERFACE_DELETE_INITIAL_POLL_INTERVAL: Duration = Duration::from_secs(1);
const SERVICE_INTERFACE_DELETE_MAX_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// Returns DPF's canonical ownership-label value for one DPUDeployment.
fn dpu_deployment_owner_label_value(namespace: &str, deployment_name: &str) -> String {
    format!("{namespace}_{deployment_name}")
}

/// Selects the DPU-cluster Node owned by one DPUDeployment.
fn dpu_cluster_node_selector(namespace: &str, deployment_name: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(
        DPU_OWNED_BY_DEPLOYMENT_LABEL.to_string(),
        dpu_deployment_owner_label_value(namespace, deployment_name),
    )])
}

pub(crate) const RESTART_ANNOTATION: &str =
    "provisioning.dpu.nvidia.com/dpunode-external-reboot-required";
pub(crate) const HOLD_ANNOTATION: &str = "provisioning.dpu.nvidia.com/wait-for-external-nodeeffect";
/// Provides custom labels for DPF resources.
///
/// Implement this trait to attach caller-specific labels to DPUDevice
/// and DPUNode resources.
pub trait ResourceLabeler: Send + Sync {
    /// Labels to apply to DPUDevice resources on creation.
    fn device_labels(&self, _info: &DpuDeviceInfo) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    /// Static labels applied to DPUNode resources on creation.
    /// Also used for removal patches on node deletion.
    fn node_labels(&self) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    /// Node selector labels for a specific deployment type.
    /// Used by [`build_deployment`] to populate `dpuNodeSelector.matchLabels`.
    /// Returns `ConfigError` if no deployment is configured for the requested type.
    fn node_labels_for_deployment_type(
        &self,
        deployment_type: DpuDeploymentType,
    ) -> Result<BTreeMap<String, String>, crate::DpfError>;

    /// Contextual labels applied to DPUNode resources on creation only.
    /// Unlike `node_labels`, these are NOT used for selectors or removal
    /// patches — they carry per-registration metadata (e.g. machine IDs).
    fn node_context_labels(&self, _info: &DpuNodeInfo) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    /// Optional Kubernetes label selector to scope DPU watches and listings
    /// (e.g. `"app=foo,env=prod"`). Returns `None` by default.
    fn dpu_label_selector(&self) -> Option<String> {
        None
    }
}

/// Default labeler that applies no labels.
pub struct NoLabels;

impl ResourceLabeler for NoLabels {
    fn node_labels_for_deployment_type(
        &self,
        _deployment_type: DpuDeploymentType,
    ) -> Result<BTreeMap<String, String>, crate::DpfError> {
        Ok(BTreeMap::new())
    }
}

/// The main DPF SDK interface.
///
/// This SDK provides high-level operations for managing DPF resources,
/// abstracting away the details of Kubernetes CRD manipulation.
///
/// Trait bounds are on the impl blocks, not the struct, so tests can
/// instantiate `DpfSdk` with a mock that only implements the traits
/// needed by the methods under test.
///
/// Construct via [`DpfSdkBuilder`].
pub struct DpfSdk<R, L = NoLabels> {
    repo: Arc<R>,
    namespace: String,
    labeler: L,
    operator_version: semver::Version,
    shared_bmc_password_ready: Arc<AtomicBool>,
    _bmc_bootstrap_guard: Option<tokio_util::sync::DropGuard>,
}

impl<R, L> DpfSdk<R, L> {
    /// Get the namespace this SDK operates in.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Get a reference to the repository.
    pub fn repo(&self) -> &Arc<R> {
        &self.repo
    }
}

/// Builder for [`DpfSdk`].
pub struct DpfSdkBuilder<'a, R, P, L = NoLabels> {
    repo: R,
    namespace: String,
    labeler: L,
    bmc_password_provider: P,
    bmc_secret_retry_interval: Option<Duration>,
    join_set: Option<&'a mut tokio::task::JoinSet<()>>,
}

impl<R, P> DpfSdkBuilder<'_, R, P> {
    pub fn new(repo: R, namespace: impl Into<String>, bmc_password_provider: P) -> Self {
        DpfSdkBuilder {
            repo,
            namespace: namespace.into(),
            labeler: NoLabels,
            bmc_password_provider,
            bmc_secret_retry_interval: None,
            join_set: None,
        }
    }
}

impl<'a, R, P, L> DpfSdkBuilder<'a, R, P, L> {
    // enables custom labels to be applied to the DPUDevice and DPUNode resources.
    pub fn with_labeler<L2>(self, labeler: L2) -> DpfSdkBuilder<'a, R, P, L2> {
        DpfSdkBuilder {
            repo: self.repo,
            namespace: self.namespace,
            labeler,
            bmc_password_provider: self.bmc_password_provider,
            bmc_secret_retry_interval: self.bmc_secret_retry_interval,
            join_set: self.join_set,
        }
    }

    /// Enables background retries while the shared BMC Secret is missing.
    pub fn with_bmc_secret_retry_interval(mut self, interval: Duration) -> Self {
        self.bmc_secret_retry_interval = Some(interval);
        self
    }

    /// Spawn background tasks into the provided `JoinSet` instead of
    /// via `tokio::spawn`. Use this in production to join all background
    /// tasks via a single `JoinSet` to catch panics.
    pub fn with_join_set(mut self, join_set: &'a mut tokio::task::JoinSet<()>) -> Self {
        self.join_set = Some(join_set);
        self
    }
}

impl<R, P, L> DpfSdkBuilder<'_, R, P, L>
where
    R: K8sConfigRepository + DpfOperatorConfigRepository + 'static,
    P: BmcPasswordProvider + 'static,
{
    /// Publish the shared BMC Secret once. A fresh site can start before an
    /// operator sets the site-wide BMC credential through the API. In that case
    /// the bootstrap task retries until the Secret exists.
    ///
    /// Authoritative local ownership still requires local version 0 at startup.
    ///
    /// Reads the installed operator version once. A missing operator config or version,
    /// invalid version, read failure, or expired read deadline fails SDK construction.
    async fn init_secret_and_task(self) -> Result<DpfSdk<R, L>, DpfError> {
        let repo = Arc::new(self.repo);
        let namespace = self.namespace;
        let provider = self.bmc_password_provider;
        let shared_bmc_password_ready = Arc::new(AtomicBool::new(false));
        let operator_version = version::read_operator_version(repo.as_ref(), &namespace).await?;
        version::version_requirement()?.check_operator_version(&operator_version)?;

        let ready = match provider.get_bmc_password().await {
            Ok(password) => {
                write_bmc_secret(&*repo, &namespace, &password).await?;
                true
            }
            Err(error) if self.bmc_secret_retry_interval.is_some() => {
                if error.is_local_bmc_password_source_unavailable() {
                    return Err(error);
                }
                tracing::warn!(
                    %error,
                    secret = SECRET_NAME,
                    "BMC password unavailable; waiting to create the shared DPF Secret"
                );
                false
            }
            Err(error) => return Err(error),
        };
        shared_bmc_password_ready.store(ready, Ordering::Release);

        let guard = match self.bmc_secret_retry_interval.filter(|_| !ready) {
            Some(interval) => Some(spawn_bmc_secret_bootstrap(
                repo.clone(),
                namespace.clone(),
                provider,
                interval,
                shared_bmc_password_ready.clone(),
                self.join_set,
            )?),
            None => None,
        };

        Ok(DpfSdk {
            repo,
            namespace,
            labeler: self.labeler,
            operator_version,
            shared_bmc_password_ready,
            _bmc_bootstrap_guard: guard,
        })
    }

    /// Consume the builder, create the K8s BMC secret, cache the installed operator version,
    /// and optionally retry publication in the background. Does not create DPF CRDs.
    pub async fn build_without_resources(self) -> Result<DpfSdk<R, L>, DpfError> {
        self.init_secret_and_task().await
    }
}

impl<R, P, L> DpfSdkBuilder<'_, R, P, L>
where
    R: BfbRepository
        + BlueFieldSoftwareRepository
        + DpuFlavorRepository
        + DpuFlavorTemplateRepository
        + DpuDeploymentRepository
        + DpuServiceTemplateRepository
        + DpuServiceConfigurationRepository
        + DpuServiceNADRepository
        + crate::repository::DpuServiceInterfaceRepository
        + K8sConfigRepository
        + DpfOperatorConfigRepository
        + 'static,
    P: BmcPasswordProvider + 'static,
    L: ResourceLabeler,
{
    /// Consume the builder, validate initialization, create the Kubernetes BMC Secret and optional bootstrap task, then run the resource and migration workflow documented by [`DpfSdk::create_initialization_objects`].
    pub async fn initialize(
        self,
        config: &InitDpfResourcesConfig,
    ) -> Result<DpfSdk<R, L>, DpfError> {
        // Validate inventory and capacity before writing the shared BMC Secret.
        let resolved = resolve_initialization_inventory(config, Some(&self.namespace))?;
        let sdk = self.init_secret_and_task().await?;
        sdk.create_initialization_objects_resolved(config, resolved)
            .await?;
        Ok(sdk)
    }
}

async fn write_bmc_secret<R: K8sConfigRepository>(
    repo: &R,
    namespace: &str,
    password: &str,
) -> Result<(), DpfError> {
    let mut data = BTreeMap::new();
    data.insert("password".to_string(), password.as_bytes().to_vec());
    K8sConfigRepository::create_secret_if_absent(repo, SECRET_NAME, namespace, data).await
}

// separate function to drop the 'a lifetime from the builder
fn spawn_bmc_secret_bootstrap<R, P>(
    repo: Arc<R>,
    namespace: String,
    provider: P,
    interval: Duration,
    shared_bmc_password_ready: Arc<AtomicBool>,
    join_set: Option<&mut tokio::task::JoinSet<()>>,
) -> Result<tokio_util::sync::DropGuard, DpfError>
where
    R: K8sConfigRepository + 'static,
    P: BmcPasswordProvider + 'static,
{
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let guard = cancel_token.clone().drop_guard();
    let task = async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.tick().await;
        while cancel_token
            .run_until_cancelled(ticker.tick())
            .await
            .is_some()
        {
            let result = match provider.get_bmc_password().await {
                Ok(password) => write_bmc_secret(&*repo, &namespace, &password).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => {
                    shared_bmc_password_ready.store(true, Ordering::Release);
                    break;
                }
                Err(error) => tracing::warn!(%error, "Waiting to create the shared DPF BMC Secret"),
            }
        }
        // The API supervises background tasks until shutdown. Once the Secret
        // exists, wait for cancellation without polling the credential source.
        cancel_token.cancelled().await;
    };

    if let Some(js) = join_set {
        js.build_task()
            .name("dpf_bmc_secret_bootstrap")
            .spawn(task)
            .map_err(|e| {
                DpfError::InvalidState(format!(
                    "Failed to spawn DPF BMC Secret bootstrap task: {e}"
                ))
            })?;
    } else {
        tokio::task::Builder::new()
            .name("dpf_bmc_secret_bootstrap")
            .spawn(task)
            .map_err(|e| {
                DpfError::InvalidState(format!(
                    "Failed to spawn DPF BMC Secret bootstrap task: {e}"
                ))
            })?;
    }

    Ok(guard)
}

/// DPUNode CR name: `node-{node_id}`.
/// `node_id` is a compact, stable machine identifier (e.g. `01-02-03-04-05-06`).
/// The DPF CRD limits resource names to 48 characters.
pub fn dpu_node_cr_name(node_id: &str) -> String {
    format!("node-{}", node_id)
}

/// DPUDevice CR name: `device-{device_id}`.
/// The DPF operator uses the DPUDevice CR name verbatim when constructing
/// the DPU CR name (`{dpuNodeName}-{dpuDeviceName}`), so the `device-`
/// prefix produces the expected `node-{node_id}-device-{device_id}` format.
pub fn dpu_device_cr_name(device_id: &str) -> String {
    format!("device-{}", device_id)
}

/// DPU CR name: `node-{node_id}-device-{device_id}`.
/// This matches the DPF operator's naming: `{dpuNodeName}-{dpuDeviceName}`
/// where dpuNodeName = `node-{node_id}` and dpuDeviceName = `device-{device_id}`.
pub fn dpu_cr_name(device_id: &str, node_id: &str) -> String {
    format!(
        "{}-{}",
        dpu_node_cr_name(node_id),
        dpu_device_cr_name(device_id)
    )
}

/// Extract the node ID from a DPUNode CR name by stripping the `node-` prefix.
pub fn node_id_from_dpu_node_cr_name(node_cr_name: &str) -> &str {
    node_cr_name.strip_prefix("node-").unwrap_or(node_cr_name)
}

impl<R, L: ResourceLabeler> DpfSdk<R, L> {
    /// Build a JSON patch that nulls every node label key.
    fn node_label_removal_patch(&self) -> serde_json::Value {
        let nulls: serde_json::Map<String, serde_json::Value> = self
            .labeler
            .node_labels()
            .keys()
            .map(|k| (k.clone(), serde_json::Value::Null))
            .collect();
        json!({ "metadata": { "labels": nulls } })
    }
}

/// Must match the `configMapKeyRef.key` the BF4 flavors declare in `flavor.rs`.
const EXTRA_SCRIPT_CONFIGMAP_KEY: &str = "script";

/// No-op body seeded into a new extra-script ConfigMap; the flavor runs it by path.
const EXTRA_SCRIPT_PLACEHOLDER: &str =
    "#!/usr/bin/env bash\necho \"NICo extra script: nothing to run\"\n";

/// Must match the Astra flavor's `configMapKeyRef` in `flavor.rs`.
const BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_NAME: &str = "ra2.2-runtime";
const BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_KEY: &str = "RA2.2-runtime.yaml";

/// ConfigMaps the deployment's flavor references, in run order. Empty for BF3,
/// which inlines its scripts instead of using `contentFrom`.
fn extra_script_configmap_names(deployment_type: DpuDeploymentType) -> &'static [&'static str] {
    match deployment_type {
        DpuDeploymentType::Bf3 | DpuDeploymentType::Bf3Gb200 => &[],
        DpuDeploymentType::Bf4Generic => &[
            "extra-script-pre-ovs-bf4-generic",
            "extra-script-post-ovs-bf4-generic",
        ],
        DpuDeploymentType::Bf4Astra => &[
            "extra-script-pre-ovs-bf4-astra",
            "extra-script-post-ovs-bf4-astra",
        ],
    }
}

/// Seed the extra-script ConfigMaps a BF4 DPUFlavor sources via `contentFrom`.
///
/// Create-only. NICo never updates these: the content belongs to the operator, so
/// an existing ConfigMap is left exactly as found. A plain create is also atomic,
/// so an edit racing this cannot be clobbered.
async fn create_extra_script_configmaps<R: K8sConfigRepository>(
    repo: &R,
    namespace: &str,
    deployment_type: DpuDeploymentType,
) -> Result<(), DpfError> {
    for name in extra_script_configmap_names(deployment_type) {
        let data = BTreeMap::from([(
            EXTRA_SCRIPT_CONFIGMAP_KEY.to_string(),
            EXTRA_SCRIPT_PLACEHOLDER.to_string(),
        )]);
        if repo.create_configmap(name, namespace, data).await? {
            tracing::info!(
                configmap = %name,
                %namespace,
                "Created extra-script ConfigMap with a no-op placeholder script"
            );
        } else {
            tracing::debug!(
                configmap = %name,
                %namespace,
                "Extra-script ConfigMap already exists; leaving it untouched"
            );
        }
    }
    Ok(())
}

/// Require the RA2.2 runtime ConfigMap referenced by the BF4 Astra flavor.
async fn validate_bf4_astra_ra2_2_runtime_configmap<R: K8sConfigRepository>(
    repo: &R,
    namespace: &str,
    deployment_type: DpuDeploymentType,
) -> Result<(), DpfError> {
    if deployment_type != DpuDeploymentType::Bf4Astra {
        return Ok(());
    }

    let configmap = repo
        .get_configmap(BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_NAME, namespace)
        .await?
        .ok_or_else(|| {
            DpfError::ConfigError(format!(
                "BF4 Astra requires Spectrum-X runtime ConfigMap {namespace}/{} with key {}; create it before initializing Astra",
                BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_NAME,
                BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_KEY,
            ))
        })?;
    if !configmap.contains_key(BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_KEY) {
        return Err(DpfError::ConfigError(format!(
            "BF4 Astra Spectrum-X runtime ConfigMap {namespace}/{} must contain key {}",
            BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_NAME, BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_KEY,
        )));
    }
    Ok(())
}

async fn create_bfb<R: BfbRepository>(
    repo: &R,
    namespace: &str,
    bfb_url: &str,
) -> Result<String, DpfError> {
    let bfb_name = format!(
        "{}-{}",
        BFB_NAME_PREFIX,
        hex::encode(Sha256::digest(bfb_url.as_bytes()))
    );

    let bfb = BFB {
        metadata: ObjectMeta {
            name: Some(bfb_name.clone()),
            namespace: Some(namespace.to_string()),
            ..Default::default()
        },
        spec: BfbSpec {
            url: bfb_url.to_string(),
            file_name: None,
            versions: None,
        },
        status: None,
    };
    match BfbRepository::create(repo, &bfb).await {
        Ok(_) => Ok(bfb_name),
        Err(DpfError::KubeError(kube::Error::Api(ref err)))
            if err.is_already_exists() || err.is_conflict() =>
        {
            tracing::debug!(bfb = %bfb_name, "BFB already exists, reusing");
            Ok(bfb_name)
        }
        Err(e) => Err(e),
    }
}

/// Reference to the resource a DPUDeployment provisions DPUs from. Exactly one
/// variant is populated per deployment, matching the DPUDeployment CRD rule that
/// exactly one of `spec.dpus.bfb` / `spec.dpus.blueFieldSoftware` be set.
pub enum DpuProvisioningSource {
    /// Name of a `BFB` CR (BF3-class DPUs).
    Bfb(String),
    /// Name of a `BlueFieldSoftware` CR (BF4-class DPUs).
    BlueFieldSoftware(String),
}

/// Creates a `BlueFieldSoftware` CR with a hash-derived name
/// (`{prefix}-{sha256(os_iso[+pldm_fw_bundle])}`). Like [`create_bfb`], any
/// change to the spec produces a new name so DPUs are detected as outdated.
/// Idempotent: an already-existing CR with the same name is reused.
async fn create_bluefield_software<R: BlueFieldSoftwareRepository>(
    repo: &R,
    namespace: &str,
    params: &BlueFieldSoftwareParams,
) -> Result<String, DpfError> {
    let mut hasher = Sha256::new();
    hasher.update(params.os_iso.as_bytes());
    if let Some(bundle) = &params.pldm_fw_bundle {
        for (psid, url) in bundle {
            hasher.update(b"\0");
            hasher.update(psid.as_bytes());
            hasher.update(b"\0");
            hasher.update(url.as_bytes());
        }
    }
    let name = format!(
        "{}-{}",
        BLUEFIELD_SOFTWARE_NAME_PREFIX,
        hex::encode(hasher.finalize())
    );

    let bfs = BlueFieldSoftware {
        metadata: ObjectMeta {
            name: Some(name.clone()),
            namespace: Some(namespace.to_string()),
            ..Default::default()
        },
        spec: BlueFieldSoftwareSpec {
            os_iso: params.os_iso.clone(),
            pldm_fw_bundle: params.pldm_fw_bundle.clone(),
            nic_fw: None,
            platform_pldm_fw_bundle: None,
        },
        status: None,
    };
    match BlueFieldSoftwareRepository::create(repo, &bfs).await {
        Ok(_) => Ok(name),
        Err(DpfError::KubeError(kube::Error::Api(ref err)))
            if err.is_already_exists() || err.is_conflict() =>
        {
            // Reuse the existing CR only if it is not being torn down; otherwise
            // the DPUDeployment would reference a source that is disappearing.
            let existing = BlueFieldSoftwareRepository::get(repo, &name, namespace).await?;
            if existing
                .as_ref()
                .is_some_and(|b| b.metadata.deletion_timestamp.is_some())
            {
                return Err(DpfError::InvalidState(format!(
                    "BlueFieldSoftware {name} is being deleted (has deletionTimestamp); \
                     cannot reuse until the old resource is fully removed"
                )));
            }
            tracing::debug!(bluefield_software = %name, "BlueFieldSoftware already exists, reusing");
            Ok(name)
        }
        Err(e) => Err(e),
    }
}

/// Creates a DPUFlavor with a hash-derived name (`{default_flavor_name}-{spec_hash}`).
/// Any change in the spec produces a different hash and therefore a new flavor name, which
/// causes MachineUpdateManager to detect the DPUs as outdated and trigger reprovisioning.
async fn create_dpu_flavor<R: DpuFlavorRepository>(
    repo: &R,
    namespace: &str,
    config: &InitDpfResourcesConfig,
    resolved: &ResolvedInitialization<'_>,
) -> Result<String, DpfError> {
    let mut flavor = crate::flavor::default_flavor_for_with_topology(
        namespace,
        &config.proxy,
        &config.registry_mirrors,
        config.deployment_type,
        config.num_of_vfs,
        resolved.pf_total_sf,
        config.intercept_bridging.as_ref(),
        config
            .intercept_bridging
            .as_ref()
            .map(|_| resolved.interfaces.as_ref()),
        config.service_vpc_slots,
        &config.extra_bfcfg_parameters,
        config.enable_delay_host_init,
        config.enable_pci_switch_emulation,
    )?;
    let name = flavor.unique_name(&config.flavor_name)?;
    flavor.metadata.name = Some(name.clone());

    match DpuFlavorRepository::create(repo, &flavor).await {
        Ok(_) => Ok(name),
        Err(DpfError::KubeError(kube::Error::Api(ref err)))
            if err.is_already_exists() || err.is_conflict() =>
        {
            // The hash-named flavor already exists (e.g. created by a concurrent reconcile).
            // Guard against the case where it is being deleted — re-creating while
            // deletionTimestamp is set would conflict again once the finalizers clear.
            let existing = DpuFlavorRepository::get(repo, &name, namespace).await?;
            match existing {
                None => Err(DpfError::InvalidState(format!(
                    "DPUFlavor {name} disappeared after AlreadyExists conflict; \
                     will retry on next reconcile",
                ))),
                Some(f) if f.metadata.deletion_timestamp.is_some() => {
                    Err(DpfError::InvalidState(format!(
                        "DPUFlavor {name} is being deleted (has deletionTimestamp); \
                         cannot re-create until the old resource is fully removed",
                    )))
                }
                Some(_) => {
                    tracing::debug!(flavor = %name, "DPU flavor already exists");
                    Ok(name)
                }
            }
        }
        Err(e) => Err(e),
    }
}

/// Creates the Astra flavor template with a hash-derived name.
async fn create_dpu_flavor_template<R: DpuFlavorTemplateRepository>(
    repo: &R,
    namespace: &str,
    config: &InitDpfResourcesConfig,
    resolved: &ResolvedInitialization<'_>,
) -> Result<String, DpfError> {
    // Derive configured ACLs from the canonical inventory, but retain the topology-free Astra ACL
    // verbatim so an upgrade alone does not change the immutable flavor-template hash.
    let dhcp_acl_interfaces = config
        .intercept_bridging
        .as_ref()
        .map(|_| resolved.interfaces.as_ref());
    let mut template = crate::flavor::flavor_bf4_astra_with_topology(
        namespace,
        &config.proxy,
        &config.registry_mirrors,
        resolved.pf_total_sf,
        config.intercept_bridging.as_ref(),
        dhcp_acl_interfaces,
        config.service_vpc_slots,
        &config.extra_bfcfg_parameters,
        config.enable_delay_host_init,
        !config.partial_multiplane_disabled,
        config.enable_pci_switch_emulation,
    )?;
    let name = template.unique_name(&config.flavor_name)?;
    template.metadata.name = Some(name.clone());

    match DpuFlavorTemplateRepository::create(repo, &template).await {
        Ok(_) => {
            tracing::info!(flavor_template = %name, "DPU flavor template created");
            Ok(name)
        }
        Err(DpfError::KubeError(kube::Error::Api(ref err)))
            if err.is_already_exists() || err.is_conflict() =>
        {
            let existing = DpuFlavorTemplateRepository::get(repo, &name, namespace).await?;
            match existing {
                None => Err(DpfError::InvalidState(format!(
                    "DPUFlavorTemplate {name} disappeared after AlreadyExists conflict; \
                     will retry on next reconcile",
                ))),
                Some(template) if template.metadata.deletion_timestamp.is_some() => {
                    Err(DpfError::InvalidState(format!(
                        "DPUFlavorTemplate {name} is being deleted (has deletionTimestamp); \
                         cannot re-create until the old resource is fully removed",
                    )))
                }
                Some(_) => {
                    tracing::info!(flavor_template = %name, "DPU flavor template already exists");
                    Ok(name)
                }
            }
        }
        Err(e) => Err(e),
    }
}

/// Short, per-deployment suffix appended to service CR names so that each
/// DPUDeployment gets its own DPUServiceTemplate/Configuration/NAD CRs. Without
/// this, two deployments in the same namespace (e.g. BF3 and BF4) would create
/// identically-named CRs and the second `apply` would overwrite the first's
/// Helm values/version.
///
/// BF3 intentionally uses an empty suffix so its CR names are unchanged — this
/// keeps existing BF3 clusters untouched (no CR rename / orphaning on upgrade).
/// Additional deployment classes are suffixed to avoid colliding with BF3.
pub fn deployment_cr_suffix(deployment_type: DpuDeploymentType) -> &'static str {
    match deployment_type {
        DpuDeploymentType::Bf3 => "",
        DpuDeploymentType::Bf3Gb200 => "bf3gb200",
        DpuDeploymentType::Bf4Generic => "bf4generic",
        DpuDeploymentType::Bf4Astra => "bf4astra",
    }
}

/// Suffix appended to deployment-scoped DPUServiceInterface CR names.
///
/// Unlike the existing service CR compatibility scheme, every deployment type
/// is suffixed. Scoped initialization prunes old unscoped interfaces to
/// prevent unscoped and scoped interfaces from binding to the same DPU nodes.
fn service_interface_cr_suffix(deployment_type: DpuDeploymentType) -> &'static str {
    match deployment_type {
        DpuDeploymentType::Bf3 => "bf3",
        DpuDeploymentType::Bf3Gb200 => "bf3gb200",
        DpuDeploymentType::Bf4Generic => "bf4",
        DpuDeploymentType::Bf4Astra => "astra",
    }
}

/// Per-deployment CR name for a service or NAD: its logical name with the
/// deployment suffix appended (or the logical name unchanged when the suffix is
/// empty, as for BF3). The logical name (used as the DPUDeployment `services`
/// map key, `deploymentServiceName`, `dependsOn`, and service-chain references)
/// is left unchanged; only the CR `metadata.name` and the references pointing at
/// it are suffixed.
fn service_cr_name(logical_name: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        logical_name.to_string()
    } else {
        format!("{logical_name}-{suffix}")
    }
}

/// Maps local NAD names to deployed CR names so validation and rendering resolve references consistently.
fn service_nad_renames(services: &[ServiceDefinition], suffix: &str) -> BTreeMap<String, String> {
    // Include every resource type so a logical non-SF name retains its rendering precedence.
    services
        .iter()
        .flat_map(|service| &service.service_nads)
        .map(|nad| (nad.name.clone(), service_cr_name(&nad.name, suffix)))
        .collect()
}

pub fn build_service_template(
    svc: &ServiceDefinition,
    namespace: &str,
    suffix: &str,
) -> DPUServiceTemplate {
    let helm_values: Option<BTreeMap<String, serde_json::Value>> =
        svc.helm_values.as_ref().and_then(|v| {
            v.as_object()
                .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        });

    DPUServiceTemplate {
        metadata: ObjectMeta {
            name: Some(service_cr_name(&svc.name, suffix)),
            namespace: Some(namespace.to_string()),
            ..Default::default()
        },
        spec: DpuServiceTemplateSpec {
            deployment_service_name: svc.name.clone(),
            helm_chart: DpuServiceTemplateHelmChart {
                source: DpuServiceTemplateHelmChartSource {
                    chart: Some(svc.helm_chart.clone()),
                    path: None,
                    release_name: None,
                    repo_url: svc.helm_repo_url.clone(),
                    version: svc.helm_version.clone(),
                },
                values: helm_values,
            },
            metadata: None,
            resource_requirements: None,
            security: None,
        },
        status: None,
    }
}

/// Builds a service configuration, gating upgrades on NodeEffect unless explicitly disabled.
pub fn build_service_configuration(
    svc: &ServiceDefinition,
    namespace: &str,
    suffix: &str,
    nad_rename: &BTreeMap<String, String>,
) -> DPUServiceConfiguration {
    let interfaces: Vec<DpuServiceConfigurationInterfaces> = svc
        .interfaces
        .iter()
        .map(|i| DpuServiceConfigurationInterfaces {
            name: i.name.clone(),
            // A `network` that names a NAD created for this deployment is
            // suffixed to match the (now per-deployment) NAD CR name. Networks
            // that are not deployment-local NADs are left untouched.
            network: nad_rename
                .get(&i.network)
                .cloned()
                .unwrap_or_else(|| i.network.clone()),
            virtual_network: None,
        })
        .collect();

    let config_ports_crd = svc.config_ports.as_ref().and_then(|ports| {
        svc.config_ports_service_type.map(|st| {
            DpuServiceConfigurationServiceConfigurationConfigPorts {
                ports: ports
                    .iter()
                    .map(|p| DpuServiceConfigurationServiceConfigurationConfigPortsPorts {
                        name: p.name.clone(),
                        node_port: p.node_port,
                        port: p.port,
                        protocol: match p.protocol {
                            ServiceConfigPortProtocol::Tcp => {
                                DpuServiceConfigurationServiceConfigurationConfigPortsPortsProtocol::Tcp
                            }
                            ServiceConfigPortProtocol::Udp => {
                                DpuServiceConfigurationServiceConfigurationConfigPortsPortsProtocol::Udp
                            }
                        },
                    })
                    .collect(),
                service_type: match st {
                    ConfigPortsServiceType::NodePort => {
                        DpuServiceConfigurationServiceConfigurationConfigPortsServiceType::NodePort
                    }
                    ConfigPortsServiceType::ClusterIp => {
                        DpuServiceConfigurationServiceConfigurationConfigPortsServiceType::ClusterIp
                    }
                    ConfigPortsServiceType::None => {
                        DpuServiceConfigurationServiceConfigurationConfigPortsServiceType::None
                    }
                },
            }
        })
    });

    let helm_chart_config = svc.config_values.as_ref().and_then(|v| {
        v.as_object().map(|obj| {
            let values: BTreeMap<String, serde_json::Value> =
                obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            DpuServiceConfigurationServiceConfigurationHelmChart {
                values: Some(values),
            }
        })
    });

    let service_daemon_set = DpuServiceConfigurationServiceConfigurationServiceDaemonSet {
        annotations: svc.service_daemon_set_annotations.clone(),
        labels: None,
        resources: svc.service_daemon_set_resources.clone(),
        update_strategy: Some(
            DpuServiceConfigurationServiceConfigurationServiceDaemonSetUpdateStrategy {
                rolling_update: Some(
                    DpuServiceConfigurationServiceConfigurationServiceDaemonSetUpdateStrategyRollingUpdate {
                        max_surge: None,
                        max_unavailable: Some(IntOrString::String("100%".to_string())),
                    },
                ),
                r#type: Some("RollingUpdate".into()),
            },
        ),
    };

    let service_configuration = Some(DpuServiceConfigurationServiceConfiguration {
        config_ports: config_ports_crd,
        deploy_in_cluster: None,
        helm_chart: helm_chart_config,
        metadata: svc
            .critical
            .then(|| DpuServiceConfigurationServiceConfigurationMetadata {
                annotations: None,
                labels: Some(BTreeMap::from([(
                    "svc.dpu.nvidia.com/critical".to_string(),
                    String::new(),
                )])),
            }),
        service_daemon_set: Some(service_daemon_set),
    });

    DPUServiceConfiguration {
        metadata: ObjectMeta {
            name: Some(service_cr_name(&svc.name, suffix)),
            namespace: Some(namespace.to_string()),
            ..Default::default()
        },
        spec: DpuServiceConfigurationSpec {
            deployment_service_name: svc.name.clone(),
            interfaces: interfaces.none_if_empty(),
            service_configuration,
            // Service upgrades wait for the NodeEffect gate unless explicitly overridden.
            upgrade_policy: DpuServiceConfigurationUpgradePolicy {
                apply_node_effect: Some(svc.apply_node_effect.unwrap_or(true)),
            },
        },
    }
}

/// Renders one deployment-local NAD so each fixed listener can select its own bridge.
pub fn build_service_nad(service_nad: &ServiceNAD, namespace: &str, suffix: &str) -> DPUServiceNAD {
    DPUServiceNAD {
        metadata: ObjectMeta {
            name: Some(service_cr_name(&service_nad.name, suffix)),
            namespace: Some(namespace.to_string()),
            ..Default::default()
        },
        spec: DpuServiceNadSpec {
            bridge: service_nad.bridge.clone(),
            chained_cn_is: None,
            ipam: service_nad.ipam,
            dpu_cluster_selector: None,
            resource_type: match service_nad.resource_type {
                ServiceNADResourceType::Sf => DpuServiceNadResourceType::Sf,
                ServiceNADResourceType::Vf => DpuServiceNadResourceType::Vf,
                ServiceNADResourceType::Veth => DpuServiceNadResourceType::Veth,
            },
            service_mtu: service_nad.mtu,
        },
        status: None,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_deployment(
    services: &[ServiceDefinition],
    deployment_name: &str,
    source: &DpuProvisioningSource,
    flavor_name: &str,
    namespace: &str,
    interfaces: &[DpuServiceInterfaceTemplateDefinition],
    deployment_node_labels: BTreeMap<String, String>,
    deployment_type: DpuDeploymentType,
) -> DPUDeployment {
    let suffix = deployment_cr_suffix(deployment_type);
    let services_map: BTreeMap<String, DpuDeploymentServices> = services
        .iter()
        .map(|svc| {
            (
                svc.name.clone(),
                DpuDeploymentServices {
                    depends_on: match svc.name.as_str() {
                        DPU_AGENT_SERVICE_NAME => Some(vec![
                            DpuDeploymentServicesDependsOn {
                                name: DHCP_SERVER_SERVICE_NAME.to_string(),
                            },
                            DpuDeploymentServicesDependsOn {
                                name: FMDS_SERVICE_NAME.to_string(),
                            },
                            DpuDeploymentServicesDependsOn {
                                name: DOCA_HBN_SERVICE_NAME.to_string(),
                            },
                        ]),
                        OTEL_COLLECTOR_SERVICE_NAME => Some(vec![
                            DpuDeploymentServicesDependsOn {
                                name: DPU_AGENT_SERVICE_NAME.to_string(),
                            },
                            DpuDeploymentServicesDependsOn {
                                name: FMDS_SERVICE_NAME.to_string(),
                            },
                            // otelcol templates the DTS scrape target from
                            // `{{ (index .Services "dts").Name }}`; without this
                            // dependency that lookup renders empty.
                            DpuDeploymentServicesDependsOn {
                                name: DTS_SERVICE_NAME.to_string(),
                            },
                        ]),

                        _ => None,
                    },
                    // The map key stays the logical service name (so dependsOn
                    // and service chains resolve), but the template/config
                    // references point at the per-deployment CR names.
                    service_configuration: Some(service_cr_name(&svc.name, suffix)),
                    service_template: Some(service_cr_name(&svc.name, suffix)),
                },
            )
        })
        .collect();

    let mut all_switches = Vec::new();
    for iface in interfaces {
        let Some(chained_svc_if) = iface.chained_svc_if.as_ref() else {
            continue;
        };

        let mut ports = vec![DpuDeploymentServiceChainsSwitchesPorts {
            service_interface: Some(DpuDeploymentServiceChainsSwitchesPortsServiceInterface {
                match_labels: BTreeMap::from([("interface".to_string(), iface.name.clone())]),
                ipam: None,
            }),
            service: None,
        }];

        for (service_name, chain_ifname) in chained_svc_if {
            ports.push(DpuDeploymentServiceChainsSwitchesPorts {
                service_interface: None,
                service: Some(DpuDeploymentServiceChainsSwitchesPortsService {
                    name: service_name.clone(),
                    interface: chain_ifname.clone(),
                    ipam: None,
                }),
            });
        }

        // Preserve DPF's default for ordinary chains while fixed service-VPC patches carry their
        // qualified jumbo MTU explicitly.
        let service_mtu = match &iface.iface_type {
            DpuServiceInterfaceTemplateType::Patch(patch) => patch.service_mtu,
            _ => None,
        };
        all_switches.push(DpuDeploymentServiceChainsSwitches { ports, service_mtu });
    }
    if matches!(deployment_type, DpuDeploymentType::Bf4Astra) {
        all_switches.extend(build_astra_patch_service_chain_switches(interfaces));
    }

    let service_chains = if all_switches.is_empty() {
        None
    } else {
        Some(DpuDeploymentServiceChains {
            switches: all_switches,
            // Disruptive for the same reason as the per-service policy above: a
            // service-chain change must wait for carbide to release the hold.
            upgrade_policy: DpuDeploymentServiceChainsUpgradePolicy {
                apply_node_effect: Some(true),
            },
        })
    };

    let mut node_labels =
        BTreeMap::from([(DPU_ENABLED_NODE_LABEL.to_string(), "true".to_string())]);
    node_labels.extend(deployment_node_labels);

    DPUDeployment {
        metadata: ObjectMeta {
            name: Some(deployment_name.to_string()),
            namespace: Some(namespace.to_string()),
            annotations: Some(BTreeMap::from([(
                "svc.dpu.nvidia.com/dpudeployment-skip-chain-requestor".to_string(),
                "".to_string(),
            )])),
            ..Default::default()
        },
        spec: DpuDeploymentSpec {
            dpus: DpuDeploymentDpus {
                bfb: match source {
                    DpuProvisioningSource::Bfb(name) => Some(name.clone()),
                    DpuProvisioningSource::BlueFieldSoftware(_) => None,
                },
                dpu_sets: Some(vec![DpuDeploymentDpusDpuSets {
                    dpu_annotations: None,
                    dpu_selector: None,
                    name_suffix: "default".to_string(),
                    dpu_node_selector: Some(DpuDeploymentDpusDpuSetsDpuNodeSelector {
                        match_expressions: None,
                        match_labels: Some(node_labels),
                    }),
                    dpu_cluster_selector: None,
                    dpu_device_selector: None,
                    node_selector: None,
                }]),
                flavor: (!matches!(deployment_type, DpuDeploymentType::Bf4Astra))
                    .then(|| flavor_name.to_string()),
                node_effect: DpuDeploymentDpusNodeEffect {
                    custom_action: None,
                    custom_label: None,
                    drain: None,
                    force: Some(false),
                    hold: Some(true),
                    no_effect: None,
                    taint: None,
                },
                dpu_set_strategy: DpuDeploymentDpusDpuSetStrategy {
                    rolling_update: None,
                    r#type: DpuDeploymentDpusDpuSetStrategyType::OnDelete,
                },
                secure_boot: Some(false),
                astra_enabled: matches!(deployment_type, DpuDeploymentType::Bf4Astra)
                    .then_some(true),
                blue_field_software: match source {
                    DpuProvisioningSource::Bfb(_) => None,
                    DpuProvisioningSource::BlueFieldSoftware(name) => Some(name.clone()),
                },
                flavor_template: matches!(deployment_type, DpuDeploymentType::Bf4Astra)
                    .then(|| flavor_name.to_string()),
            },
            revision_history_limit: Some(1000),
            service_chains,
            services: services_map,
        },
        status: None,
    }
}

// Pair each NIC's br-xplane patch with its Weave-managed brcx bridge patch on br-sfc.
// DPF programs forwarding between their br-sfc endpoints using these interface resource names.
fn build_astra_patch_service_chain_switches(
    interfaces: &[DpuServiceInterfaceTemplateDefinition],
) -> Vec<DpuDeploymentServiceChainsSwitches> {
    let interface_names = interfaces
        .iter()
        .map(|interface| interface.name.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    astra_xplane_group_ids()
        .iter()
        .filter_map(|group_id| {
            let cx_interface = format!("p-brcx-{}-to-br-sfc", group_id.to_ascii_lowercase());
            let xplane_interface =
                format!("p-br-xplane-{}-to-br-sfc", group_id.to_ascii_lowercase());
            (interface_names.contains(cx_interface.as_str())
                && interface_names.contains(xplane_interface.as_str()))
            .then(|| DpuDeploymentServiceChainsSwitches {
                ports: [cx_interface, xplane_interface]
                    .into_iter()
                    .map(|interface| DpuDeploymentServiceChainsSwitchesPorts {
                        service_interface: Some(
                            DpuDeploymentServiceChainsSwitchesPortsServiceInterface {
                                match_labels: BTreeMap::from([(
                                    "interface".to_string(),
                                    interface,
                                )]),
                                ipam: None,
                            },
                        ),
                        service: None,
                    })
                    .collect(),
                service_mtu: None,
            })
        })
        .collect()
}

fn astra_xplane_group_ids() -> [&'static str; 8] {
    ["A56", "A53", "A43", "A46", "A6", "A3", "A13", "A16"]
}

/// Returns the Astra component that owns an OVS name reserved outside intercept topology.
/// Central ownership classification prevents configured names from aliasing fixed Astra, Weave,
/// or DPF-generated OVS state.
fn astra_ovs_name_owner(name: &str) -> Option<String> {
    let has_generated_hash = |prefix: &str| {
        name.strip_prefix(prefix).is_some_and(|hash| {
            hash.len() == 8
                && hash
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
    };

    if name == "br-xplane" {
        return Some("BF4 Astra aggregate xplane bridge".to_string());
    }

    for group_id in astra_xplane_group_ids() {
        for (reserved_name, owner) in [
            (format!("brcx-{group_id}"), "BF4 Astra rail bridge"),
            (format!("br-dhcp-{group_id}"), "DOCA Weave DHCP bridge"),
            (format!("br-drop-{group_id}"), "DOCA Weave drop bridge"),
        ] {
            if name == reserved_name {
                return Some(format!("{owner} for {group_id}"));
            }
        }

        // DPF removes bridge-name hyphens before adding its eight-character FNV-1a suffix.
        let rail_bridge = format!("brcx{group_id}");
        if has_generated_hash(&format!("p_brsfc_to_{rail_bridge}_"))
            || has_generated_hash(&format!("p_{rail_bridge}_to_brsfc_"))
        {
            return Some("DPF-generated BF4 Astra rail patch port".to_string());
        }
    }

    (has_generated_hash("p_brsfc_to_brxplane_") || has_generated_hash("p_brxplane_to_brsfc_"))
        .then(|| "DPF-generated BF4 Astra aggregate patch port".to_string())
}

pub fn build_dpu_interfaces_vec() -> Vec<DpuServiceInterfaceTemplateDefinition> {
    let interfaces: Vec<DpuServiceInterfaceTemplateDefinition> = vec![
        DpuServiceInterfaceTemplateDefinition {
            name: "p0".into(),
            iface_type: DpuServiceInterfaceTemplateType::Physical,
            pf_id: 0,
            vf_id: 0,
            chained_svc_if: Some(vec![(DOCA_HBN_SERVICE_NAME.into(), "p0_if".into())]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0hpf".into(),
            iface_type: DpuServiceInterfaceTemplateType::Pf,
            pf_id: 0,
            vf_id: 0,
            chained_svc_if: Some(vec![
                (DOCA_HBN_SERVICE_NAME.into(), "pf0hpf_if".into()),
                (DHCP_SERVER_SERVICE_NAME.into(), "d_pf0hpf_if".into()),
                (FMDS_SERVICE_NAME.into(), "f_pf0hpf_if".into()),
            ]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf0".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 0,
            chained_svc_if: Some(vec![
                (DOCA_HBN_SERVICE_NAME.into(), "pf0vf0_if".into()),
                (DHCP_SERVER_SERVICE_NAME.into(), "d_pf0vf0_if".into()),
            ]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf1".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 1,
            chained_svc_if: Some(vec![
                (DOCA_HBN_SERVICE_NAME.into(), "pf0vf1_if".into()),
                (DHCP_SERVER_SERVICE_NAME.into(), "d_pf0vf1_if".into()),
            ]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf2".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 2,
            chained_svc_if: Some(vec![
                (DOCA_HBN_SERVICE_NAME.into(), "pf0vf2_if".into()),
                (DHCP_SERVER_SERVICE_NAME.into(), "d_pf0vf2_if".into()),
            ]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf3".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 3,
            chained_svc_if: Some(vec![
                (DOCA_HBN_SERVICE_NAME.into(), "pf0vf3_if".into()),
                (DHCP_SERVER_SERVICE_NAME.into(), "d_pf0vf3_if".into()),
            ]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf4".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 4,
            chained_svc_if: Some(vec![
                (DOCA_HBN_SERVICE_NAME.into(), "pf0vf4_if".into()),
                (DHCP_SERVER_SERVICE_NAME.into(), "d_pf0vf4_if".into()),
            ]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf5".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 5,
            chained_svc_if: Some(vec![
                (DOCA_HBN_SERVICE_NAME.into(), "pf0vf5_if".into()),
                (DHCP_SERVER_SERVICE_NAME.into(), "d_pf0vf5_if".into()),
            ]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf6".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 6,
            chained_svc_if: Some(vec![
                (DOCA_HBN_SERVICE_NAME.into(), "pf0vf6_if".into()),
                (DHCP_SERVER_SERVICE_NAME.into(), "d_pf0vf6_if".into()),
            ]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf7".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 7,
            chained_svc_if: Some(vec![
                (DOCA_HBN_SERVICE_NAME.into(), "pf0vf7_if".into()),
                (DHCP_SERVER_SERVICE_NAME.into(), "d_pf0vf7_if".into()),
            ]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf8".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 8,
            chained_svc_if: Some(vec![(DOCA_HBN_SERVICE_NAME.into(), "pf0vf8_if".into())]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf9".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 9,
            chained_svc_if: Some(vec![(DOCA_HBN_SERVICE_NAME.into(), "pf0vf9_if".into())]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf10".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 10,
            chained_svc_if: Some(vec![(DOCA_HBN_SERVICE_NAME.into(), "pf0vf10_if".into())]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf11".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 11,
            chained_svc_if: Some(vec![(DOCA_HBN_SERVICE_NAME.into(), "pf0vf11_if".into())]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf12".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 12,
            chained_svc_if: Some(vec![(DOCA_HBN_SERVICE_NAME.into(), "pf0vf12_if".into())]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf0vf13".into(),
            iface_type: DpuServiceInterfaceTemplateType::Vf,
            pf_id: 0,
            vf_id: 13,
            chained_svc_if: Some(vec![(DOCA_HBN_SERVICE_NAME.into(), "pf0vf13_if".into())]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "p1".into(),
            iface_type: DpuServiceInterfaceTemplateType::Physical,
            pf_id: 1,
            vf_id: 0,
            chained_svc_if: Some(vec![(DOCA_HBN_SERVICE_NAME.into(), "p1_if".into())]),
        },
        DpuServiceInterfaceTemplateDefinition {
            name: "pf1hpf".into(),
            iface_type: DpuServiceInterfaceTemplateType::Pf,
            pf_id: 1,
            vf_id: 0,
            chained_svc_if: Some(vec![(DOCA_HBN_SERVICE_NAME.into(), "pf1hpf_if".into())]),
        },
    ];
    interfaces
}

/// Builds the platform-independent BF3/generic-BF4 inventory before host-PF
/// filtering.
pub fn build_effective_dpu_interfaces(
    num_of_vfs: u32,
    intercept_bridging: Option<&DpfInterceptBridging>,
) -> Vec<DpuServiceInterfaceTemplateDefinition> {
    // Absence preserves the supported static inventory while projecting the hardware VF count.
    let Some(topology) = intercept_bridging else {
        return build_dpu_interfaces_vec()
            .into_iter()
            .filter(|interface| {
                !matches!(&interface.iface_type, DpuServiceInterfaceTemplateType::Vf)
                    || u32::try_from(interface.vf_id).is_ok_and(|vf_id| vf_id < num_of_vfs)
            })
            .collect();
    };

    // Configured intercept bridging replaces every ordinary PF/VF while retaining platform physical ports.
    let mut interfaces: Vec<_> = build_dpu_interfaces_vec()
        .into_iter()
        .filter(|interface| {
            matches!(
                &interface.iface_type,
                DpuServiceInterfaceTemplateType::Physical
            )
        })
        .collect();
    interfaces.extend(topology.interfaces().iter().map(|interface| {
        let identity = interface.identity;
        let name = identity.resource_name();
        let service_interface_stem = identity.service_interface_stem();
        let mut chained_svc_if = vec![
            (
                DOCA_HBN_SERVICE_NAME.to_string(),
                format!("{service_interface_stem}_if"),
            ),
            (
                DHCP_SERVER_SERVICE_NAME.to_string(),
                format!("d_{service_interface_stem}_if"),
            ),
        ];

        // PFs additionally expose FMDS; VFs must never receive that endpoint.
        if identity.vf_id.is_none() {
            chained_svc_if.push((
                FMDS_SERVICE_NAME.to_string(),
                format!("f_{service_interface_stem}_if"),
            ));
        }

        DpuServiceInterfaceTemplateDefinition {
            name,
            iface_type: DpuServiceInterfaceTemplateType::Patch(DpuServiceInterfacePatch {
                peer_bridge: interface.bridge.clone(),
                peer_patch_name: interface.patch_port.clone(),
                peer_external_ids: None,
                service_mtu: None,
            }),
            pf_id: i64::from(identity.pf_id),
            vf_id: i64::from(identity.vf_id.unwrap_or_default()),
            chained_svc_if: Some(chained_svc_if),
        }
    }));
    interfaces
}

/// Extends a topology-free static inventory so every retained static VF chains the DHCP server.
///
/// The legacy static inventory gives VF0 through VF7 both HBN and DHCP endpoints, while VF8
/// through VF13 are HBN-only, so tenants on those VFs get no address unless they configure a
/// static IP. This opt-in adds the missing `d_pf0vfN_if` DHCP endpoint to every static VF that
/// already has an HBN endpoint. Each added endpoint consumes one SF from the legacy
/// `dpf.pf_total_sf_reserved` pool and adds one DHCP ServiceInterface, so enabling it on an
/// existing site is an inventory transition that requires DPU re-ingestion. The function is
/// idempotent and leaves physical ports, PFs and intercept-topology inventories unchanged.
pub fn with_dhcp_on_all_static_vfs(
    mut interfaces: Vec<DpuServiceInterfaceTemplateDefinition>,
) -> Vec<DpuServiceInterfaceTemplateDefinition> {
    for interface in &mut interfaces {
        if !matches!(interface.iface_type, DpuServiceInterfaceTemplateType::Vf) {
            continue;
        }
        let Some(chains) = interface.chained_svc_if.as_mut() else {
            continue;
        };
        let has_hbn = chains
            .iter()
            .any(|(service, _)| service == DOCA_HBN_SERVICE_NAME);
        let has_dhcp = chains
            .iter()
            .any(|(service, _)| service == DHCP_SERVER_SERVICE_NAME);
        if has_hbn && !has_dhcp {
            chains.push((
                DHCP_SERVER_SERVICE_NAME.to_string(),
                format!("d_{}_if", interface.name),
            ));
        }
    }
    interfaces
}

/// Highest VF ID that the topology-free static inventory may claim with
/// [`with_static_vfs_through_vf15`]. Matches the intercept-bridging `vf_id <= 15` bound.
const STATIC_INVENTORY_MAX_VF_ID: u32 = 15;

/// Extends a topology-free static inventory with `pf0vf14` and `pf0vf15`, each chaining HBN and
/// the DHCP server.
///
/// The legacy static inventory claims VF0 through VF13 although BF3 and generic BF4 provision 16
/// host VFs by default and the topology-free DHCP ACL already covers `pf0vf0_if` through
/// `pf0vf15_if`. Instances admitted on VF14 or VF15 therefore get neither an HBN port nor a DHCP
/// endpoint. This opt-in adds each missing VF directly after its predecessor, only while the
/// VF ID is below `num_of_vfs` and not above VF15, using the same names intercept bridging uses
/// (`pf0vfN_if`, `d_pf0vfN_if`). Each added VF consumes two SFs from the legacy
/// `dpf.pf_total_sf_reserved` pool, adds one HBN interface, and adds two ServiceInterfaces, so
/// enabling it on an existing site is an inventory transition that requires DPU re-ingestion.
/// The function is idempotent and leaves inventories without the preceding static VF, such as
/// intercept-topology inventories, unchanged.
pub fn with_static_vfs_through_vf15(
    mut interfaces: Vec<DpuServiceInterfaceTemplateDefinition>,
    num_of_vfs: u32,
) -> Vec<DpuServiceInterfaceTemplateDefinition> {
    for vf_id in 14..=STATIC_INVENTORY_MAX_VF_ID.min(num_of_vfs.saturating_sub(1)) {
        let name = format!("pf0vf{vf_id}");
        if interfaces.iter().any(|interface| interface.name == name) {
            continue;
        }
        // Insert after the preceding static VF so the inventory keeps its VF order. Without that
        // VF this is not the static layout, so leave it unchanged.
        let previous = format!("pf0vf{}", vf_id - 1);
        let Some(position) = interfaces.iter().position(|interface| {
            interface.name == previous
                && matches!(interface.iface_type, DpuServiceInterfaceTemplateType::Vf)
        }) else {
            break;
        };
        interfaces.insert(
            position + 1,
            DpuServiceInterfaceTemplateDefinition {
                iface_type: DpuServiceInterfaceTemplateType::Vf,
                pf_id: 0,
                vf_id: i64::from(vf_id),
                chained_svc_if: Some(vec![
                    (DOCA_HBN_SERVICE_NAME.to_string(), format!("{name}_if")),
                    (DHCP_SERVER_SERVICE_NAME.to_string(), format!("d_{name}_if")),
                ]),
                name,
            },
        );
    }
    interfaces
}

/// Builds the interface inventory for a deployment's platform profile.
///
/// Without intercept bridging, BF3 and generic BF4 derive their inventory from
/// [`build_dpu_interfaces_vec`] and omit static VFs whose IDs are not below `num_of_vfs`. BF3 also
/// omits `pf1hpf`, while generic BF4 retains it. Topology-free Astra deliberately does not apply
/// that VF filter: it retains the complete static VF0 through VF13 inventory and adds its fixed
/// `brcx-*` and `br-xplane` patch interfaces.
///
/// When intercept bridging is configured, its PF/VF topology replaces the ordinary PF/VF entries
/// for every deployment profile and is authoritative. Deployment-specific static-name filtering
/// does not alter that configured topology; Astra adds its fixed patch interfaces afterward.
pub fn build_deployment_dpu_interfaces(
    deployment_type: DpuDeploymentType,
    num_of_vfs: u32,
    intercept_bridging: Option<&DpfInterceptBridging>,
) -> Vec<DpuServiceInterfaceTemplateDefinition> {
    match deployment_type {
        DpuDeploymentType::Bf3 | DpuDeploymentType::Bf3Gb200 => {
            let mut interfaces = build_effective_dpu_interfaces(num_of_vfs, intercept_bridging);
            interfaces.retain(|interface| interface.name != "pf1hpf");
            interfaces
        }
        DpuDeploymentType::Bf4Generic => {
            build_effective_dpu_interfaces(num_of_vfs, intercept_bridging)
        }
        DpuDeploymentType::Bf4Astra => {
            // Astra's fixed flavor keeps its established static VF population when no replacement
            // topology exists; num_of_vfs bounds only a configured shared topology.
            intercept_bridging.map_or_else(build_astra_dpu_interfaces_vec, |topology| {
                let mut interfaces = build_effective_dpu_interfaces(num_of_vfs, Some(topology));
                interfaces.extend(build_astra_patch_dpu_interfaces_vec());
                interfaces
            })
        }
    }
}

/// Builds the static BF4 Astra interface inventory.
/// Astra starts with the common physical/PF/VF inventory, then adds two
/// NICo-owned Patch interfaces for each fixed xplane group: one from the
/// group's `brcx-*` bridge to `br-sfc`, and one from `br-xplane` to `br-sfc`.
/// The DPUDeployment service chains refer to those patch names.
pub fn build_astra_dpu_interfaces_vec() -> Vec<DpuServiceInterfaceTemplateDefinition> {
    let mut interfaces = build_dpu_interfaces_vec();
    interfaces.extend(build_astra_patch_dpu_interfaces_vec());
    interfaces
}

/// Adds Astra's NICo-owned patch interfaces to a caller-provided inventory.
///
/// The patch names are reserved because the DPUDeployment service chains refer to them by name.
/// Accepting a caller-provided definition with one of those names could bind a chain to the wrong
/// interface type or peer bridge.
fn augment_astra_dpu_interfaces(
    mut interfaces: Vec<DpuServiceInterfaceTemplateDefinition>,
) -> Result<Vec<DpuServiceInterfaceTemplateDefinition>, DpfError> {
    for interface in build_astra_patch_dpu_interfaces_vec() {
        if let Some(existing) = interfaces
            .iter()
            .find(|existing| existing.name == interface.name)
        {
            if existing != &interface {
                return Err(DpfError::ConfigError(format!(
                    "Astra interface {} is reserved for NICo's CX/xplane patch topology and must use the canonical definition",
                    interface.name
                )));
            }
        } else {
            interfaces.push(interface);
        }
    }
    Ok(interfaces)
}

// Define patch interfaces from br-sfc to each NIC's Weave-managed brcx bridge and from
// br-sfc to br-xplane. build_astra_patch_service_chain_switches pairs these patch interfaces.
fn build_astra_patch_dpu_interfaces_vec() -> Vec<DpuServiceInterfaceTemplateDefinition> {
    astra_xplane_group_ids()
        .into_iter()
        .flat_map(|group_id| {
            // DPF patch-interface resource names require lowercase group IDs.
            [
                DpuServiceInterfaceTemplateDefinition {
                    name: format!("p-brcx-{}-to-br-sfc", group_id.to_ascii_lowercase()),
                    iface_type: DpuServiceInterfaceTemplateType::Patch(DpuServiceInterfacePatch {
                        peer_bridge: format!("brcx-{group_id}"),
                        peer_patch_name: String::new(),
                        peer_external_ids: None,
                        service_mtu: None,
                    }),
                    pf_id: 0,
                    vf_id: 0,
                    chained_svc_if: None,
                },
                DpuServiceInterfaceTemplateDefinition {
                    name: format!("p-br-xplane-{}-to-br-sfc", group_id.to_ascii_lowercase()),
                    iface_type: DpuServiceInterfaceTemplateType::Patch(DpuServiceInterfacePatch {
                        peer_bridge: "br-xplane".to_string(),
                        peer_patch_name: String::new(),
                        peer_external_ids: Some(BTreeMap::from([
                            ("xplane".to_string(), "true".to_string()),
                            ("xplane-group-id".to_string(), group_id.to_string()),
                            ("xplane-downlink".to_string(), "patch".to_string()),
                        ])),
                        service_mtu: None,
                    }),
                    pf_id: 0,
                    vf_id: 0,
                    chained_svc_if: None,
                },
            ]
        })
        .collect()
}

/// Calculates the managed SF requirement used by BF3 and generic BF4.
///
/// With intercept topology, `additional_managed_sf` increases the returned total. Without
/// topology, generated endpoints and additional capacity must fit inside `reserved`, which is the
/// returned legacy total. Regular BF3 and generic BF4 emit the returned value as `PF_TOTAL_SF`;
/// BF3 GB200 uses the same validation result but emits its platform-fixed value of 128.
pub fn calculate_pf_total_sf(
    interfaces: &[DpuServiceInterfaceTemplateDefinition],
    intercept_bridging: Option<&DpfInterceptBridging>,
    reserved: u32,
    additional_managed_sf: u32,
) -> Result<u32, DpfError> {
    calculate_pf_sf_capacity(
        interfaces,
        intercept_bridging,
        reserved,
        additional_managed_sf,
    )
    .map(|(_, total)| total)
}

/// Returns managed commitment and the configured pool together so fixed hardware profiles can
/// distinguish managed SF commitment from optional reserve without counting endpoints twice.
fn calculate_pf_sf_capacity(
    interfaces: &[DpuServiceInterfaceTemplateDefinition],
    intercept_bridging: Option<&DpfInterceptBridging>,
    reserved: u32,
    additional_managed_sf: u32,
) -> Result<(u32, u32), DpfError> {
    // HBN's chart supports at most 32 attached interfaces. Validate the rendered topology rather
    // than relying only on the configured one-PF/VF15 limit so custom public-SDK inventories
    // cannot bypass the service boundary.
    let hbn_interfaces = interfaces
        .iter()
        .flat_map(|interface| interface.chained_svc_if.iter().flatten())
        .filter(|(service, _)| service == DOCA_HBN_SERVICE_NAME)
        .count();
    if hbn_interfaces > MAX_HBN_SERVICE_INTERFACES {
        return Err(DpfError::ConfigError(format!(
            "configured DPF topology requires {hbn_interfaces} HBN interfaces, exceeding the supported maximum of {MAX_HBN_SERVICE_INTERFACES}"
        )));
    }

    // Configured inventory expands the SF pool by exactly the endpoints NICo asks DPF services to
    // consume. The reserved population remains available to DPF, firmware, and non-NICo users.
    let managed_endpoints = interfaces.iter().try_fold(0u32, |total, interface| {
        let interface_endpoints =
            u32::try_from(interface.chained_svc_if.as_ref().map_or(0, Vec::len)).map_err(|_| {
                DpfError::ConfigError("DPF service endpoint count exceeds u32".to_string())
            })?;
        total.checked_add(interface_endpoints).ok_or_else(|| {
            DpfError::ConfigError("DPF service endpoint count exceeds u32".to_string())
        })
    })?;
    let managed_sf_count = managed_endpoints
        .checked_add(additional_managed_sf)
        .ok_or_else(|| DpfError::ConfigError("DPF managed SF count exceeds u32".to_string()))?;

    // ROLLOUT COMPATIBILITY (DPU REPROVISIONING): inventory-free deployments must retain the
    // historical behavior where the configured reserved value is the complete PF_TOTAL_SF pool.
    // The managed SFs consume that pool rather than changing the flavor, but
    // must still fit inside it.
    if intercept_bridging.is_none() {
        if managed_sf_count > reserved {
            return Err(DpfError::ConfigError(format!(
                "configured DPF managed SFs ({managed_sf_count}) exceed the legacy \
                 dpf.pf_total_sf_reserved pool ({reserved})"
            )));
        }
        return Ok((managed_sf_count, reserved));
    }

    managed_sf_count
        .checked_add(reserved)
        .map(|total| (managed_sf_count, total))
        .ok_or_else(|| {
            DpfError::ConfigError(format!(
                "configured DPF managed SFs ({managed_sf_count}) plus \
             dpf.pf_total_sf_reserved ({reserved}) exceed u32"
            ))
        })
}

pub(crate) fn calculate_astra_pf_total_sf(
    interfaces: &[DpuServiceInterfaceTemplateDefinition],
) -> Result<u32, DpfError> {
    // Astra has a fixed Weave DHCP Agent allocation and capacity headroom, but does not use
    // pf_total_sf_reserved. Its base capacity follows the actual NICo-managed endpoints.
    let managed_endpoints = interfaces.iter().try_fold(0u32, |total, interface| {
        let interface_endpoints =
            u32::try_from(interface.chained_svc_if.as_ref().map_or(0, Vec::len)).map_err(|_| {
                DpfError::ConfigError("DPF service endpoint count exceeds u32".to_string())
            })?;
        total.checked_add(interface_endpoints).ok_or_else(|| {
            DpfError::ConfigError("DPF service endpoint count exceeds u32".to_string())
        })
    })?;
    let managed_and_dhcp_agent = managed_endpoints
        .checked_add(DOCA_WEAVE_DHCP_AGENT_PF_TOTAL_SF)
        .ok_or_else(|| {
            DpfError::ConfigError(format!(
                "calculated Astra PF_TOTAL_SF plus DOCA Weave DHCP Agent PF SFs ({DOCA_WEAVE_DHCP_AGENT_PF_TOTAL_SF}) exceed u32"
            ))
        })?;
    managed_and_dhcp_agent
        .checked_add(PF_TOTAL_SF_BF4_ASTRA_FUDGE)
        .ok_or_else(|| {
            DpfError::ConfigError(format!(
                "calculated Astra PF_TOTAL_SF plus PF_TOTAL_SF_FUDGE ({PF_TOTAL_SF_BF4_ASTRA_FUDGE}) exceed u32"
            ))
        })
}

/// Validated initialization state that borrows caller-provided interfaces and owns SDK defaults.
struct ResolvedInitialization<'a> {
    interfaces: Cow<'a, [DpuServiceInterfaceTemplateDefinition]>,
    pf_total_sf: u32,
}

/// Validates namespace-independent initialization configuration without exposing its resolved SDK state.
pub(crate) fn validate_initialization_config(
    config: &InitDpfResourcesConfig,
) -> Result<(), DpfError> {
    resolve_initialization_inventory(config, None)?;
    // Reject malformed registry mirrors here, before initialization writes anything.
    crate::flavor::registry_mirror_config_files(&config.registry_mirrors)?;
    Ok(())
}

/// Resolves the final interface inventory and PF SF capacity for a deployment.
///
/// Normal NICo startup builds the shared intercept topology in `setup.rs` before it
/// constructs service definitions. It passes that inventory here in `config.interfaces`. This
/// function rebuilds the expected inventory and verifies it against the `config.interfaces`
/// passed in; on success it keeps using the caller's list. Topology-free direct Astra callers may
/// pass only the base interface set; this function then augments Astra's required xplane patch
/// interfaces before applying DPF CRs.
///
/// For direct SDK callers with an empty inventory, this function builds the
/// appropriate default or topology projection itself.
///
/// The resolved list is used to calculate the `pf_total_sf`, which is used during flavor creation,
/// DPUServiceInterface creation, and DPUDeployment service chains so those resources cannot
/// diverge.
///
/// This function performs no Kubernetes writes and is the validation boundary for both the normal
/// and direct-SDK paths. Without a namespace, it checks namespace-independent demand; SDK
/// initialization supplies its target namespace to also classify qualified local NAD references.
fn resolve_initialization_inventory<'a>(
    config: &'a InitDpfResourcesConfig,
    namespace: Option<&str>,
) -> Result<ResolvedInitialization<'a>, DpfError> {
    if config.num_of_vfs > MAX_BLUEFIELD_VFS_PER_PF {
        return Err(DpfError::ConfigError(format!(
            "DPF num_of_vfs must be <= {MAX_BLUEFIELD_VFS_PER_PF}"
        )));
    }

    // Provisioning slots without endpoint admission is valid; the reverse cannot serve a VPC.
    if config.max_active_service_vpc_interfaces_per_dpu > 0 && config.service_vpc_slots.is_empty() {
        return Err(DpfError::ConfigError(
            "max_active_service_vpc_interfaces_per_dpu requires service-VPC slots".to_string(),
        ));
    }

    // Astra's distinct interface inventory is safe only when deployment selectors isolate it from
    // BF3 and generic-BF4 nodes.
    if matches!(config.deployment_type, DpuDeploymentType::Bf4Astra)
        && !config.deployment_scoped_service_interfaces
    {
        return Err(DpfError::ConfigError(
            "BF4 Astra requires deployment_scoped_service_interfaces=true".to_string(),
        ));
    }

    // Astra, DPF's autogenerated patch pairs, Weave, and the intercept topology share one OVS namespace.
    if matches!(config.deployment_type, DpuDeploymentType::Bf4Astra)
        && let Some(topology) = &config.intercept_bridging
    {
        for interface in topology.interfaces() {
            // DPF creates this br-sfc-side name from the configured peer-side patch name.
            let local_patch_port = format!("p_brsfc_to_{}", interface.patch_port);
            for (name, purpose) in [
                (interface.bridge.as_str(), "intermediate bridge"),
                (interface.patch_port.as_str(), "peer patch port"),
                (local_patch_port.as_str(), "DPF-generated local patch port"),
            ] {
                if let Some(owner) = astra_ovs_name_owner(name) {
                    return Err(DpfError::ConfigError(format!(
                        "OVS name {name} for {purpose} on DPF intercept-bridging interface {} conflicts with {owner}",
                        interface.identity.resource_name()
                    )));
                }
            }
        }
    }

    // A normalized topology is valid only for the VF population supplied to its constructor.
    // Direct SDK callers can construct both inputs independently, so reject mismatches before
    // building a flavor or writing any initialization resource.
    if let Some(topology) = &config.intercept_bridging
        && topology.num_of_vfs() != config.num_of_vfs
    {
        return Err(DpfError::ConfigError(format!(
            "DPF intercept bridging was validated for num_of_vfs={}, but initialization requested num_of_vfs={}",
            topology.num_of_vfs(),
            config.num_of_vfs
        )));
    }

    let interfaces = if let Some(topology) = config.intercept_bridging.as_ref() {
        let projected = build_deployment_dpu_interfaces(
            config.deployment_type,
            config.num_of_vfs,
            Some(topology),
        );

        // Topology is the authoritative PF/VF inventory. Compare any explicit caller projection
        // with the canonical projection in order, reporting the first differing name so operators
        // can diagnose the mismatch. Accepting it would make flavor OVS state, DHCP ACLs,
        // ServiceInterfaces, and service chains disagree.
        if !config.interfaces.is_empty() && config.interfaces != projected {
            let first_mismatch = config
                .interfaces
                .iter()
                .zip(&projected)
                .find(|(received, expected)| received != expected)
                .map(|(received, expected)| {
                    (Some(received.name.as_str()), Some(expected.name.as_str()))
                })
                .or_else(|| {
                    config
                        .interfaces
                        .get(projected.len())
                        .map(|received| (Some(received.name.as_str()), None))
                })
                .or_else(|| {
                    projected
                        .get(config.interfaces.len())
                        .map(|expected| (None, Some(expected.name.as_str())))
                })
                .unwrap_or((None, None));
            return Err(DpfError::ConfigError(format!(
                "custom DPF interface inventory must match the effective intercept-bridging topology projection (first differing interface: received {}, expected {}; received {} interfaces, expected {})",
                first_mismatch.0.unwrap_or("<missing>"),
                first_mismatch.1.unwrap_or("<missing>"),
                config.interfaces.len(),
                projected.len(),
            )));
        }

        if config.interfaces.is_empty() {
            Cow::Owned(projected)
        } else {
            Cow::Borrowed(config.interfaces.as_slice())
        }
    } else if config.interfaces.is_empty() {
        // If this function is directly called and config.interfaces
        // is empty build the deployment interfaces.
        Cow::Owned(build_deployment_dpu_interfaces(
            config.deployment_type,
            config.num_of_vfs,
            None,
        ))
    } else if matches!(config.deployment_type, DpuDeploymentType::Bf4Astra) {
        // For Astra augment the patch interfaces.
        Cow::Owned(augment_astra_dpu_interfaces(config.interfaces.clone())?)
    } else {
        Cow::Borrowed(config.interfaces.as_slice())
    };

    let mut interfaces = interfaces;
    config
        .service_vpc_slots
        .apply(&config.services, interfaces.to_mut())?;

    // Direct-to-bridge SFs are present in service/NAD inventory but absent from service chains.
    // Exclude chained endpoints (including ordinary DHCP) so each SF is committed exactly once.
    let suffix = deployment_cr_suffix(config.deployment_type);
    let nad_rename = service_nad_renames(&config.services, suffix);
    let sf_networks = config
        .services
        .iter()
        .flat_map(|service| &service.service_nads)
        .filter(|nad| matches!(nad.resource_type, ServiceNADResourceType::Sf))
        .map(|nad| service_cr_name(&nad.name, suffix))
        .collect::<BTreeSet<_>>();
    let direct_sf_endpoints = config.services.iter().try_fold(0u32, |total, service| {
        service
            .interfaces
            .iter()
            .filter(|endpoint| {
                // Logical names win over literal CR names, matching service configuration rendering.
                let network = nad_rename
                    .get(&endpoint.network)
                    .unwrap_or(&endpoint.network);
                // Qualified names are literal; only the SDK namespace has known local NAD types.
                network.split_once('/').map_or_else(
                    || sf_networks.contains(network),
                    |(network_namespace, name)| {
                        Some(network_namespace) == namespace && sf_networks.contains(name)
                    },
                ) && !interfaces
                    .iter()
                    .flat_map(|interface| interface.chained_svc_if.iter().flatten())
                    .any(|(name, interface_name)| {
                        name == &service.name && interface_name == &endpoint.name
                    })
            })
            .try_fold(total, |total, _| {
                total.checked_add(1).ok_or_else(|| {
                    DpfError::ConfigError("DPF direct SF endpoint count exceeds u32".to_string())
                })
            })
    })?;
    let additional_managed_sf = config
        .additional_managed_sf
        .checked_add(config.max_active_service_vpc_interfaces_per_dpu)
        .and_then(|total| total.checked_add(direct_sf_endpoints))
        .ok_or_else(|| {
            DpfError::ConfigError("DPF managed SF reservation exceeds u32".to_string())
        })?;

    // GB200's firmware profile fixes both the SF ceiling and its BAR envelope; reject instead of
    // allowing flavor generation to conceal an excessive calculated requirement.
    let (sf_limit, sf_bar_exponent) = match config.deployment_type {
        DpuDeploymentType::Bf3Gb200 => (
            carbide_libmlx_model::nvconfig::GB200_B3240_V1_PF_TOTAL_SF,
            10,
        ),
        DpuDeploymentType::Bf3 => (config.max_sf_per_pf, 10),
        DpuDeploymentType::Bf4Generic => (config.max_sf_per_pf, 14),
        DpuDeploymentType::Bf4Astra => (config.max_sf_per_pf, 14),
    };
    let (managed_sf_count, pf_total_sf) = if config.deployment_type == DpuDeploymentType::Bf4Astra {
        // HBN slot SFs are already chained; add direct SF consumers (including DHCP slot SFs),
        // endpoint reservations, and independent headroom to the topology-derived Astra commitment.
        let total = calculate_astra_pf_total_sf(interfaces.as_ref())?
            .checked_add(additional_managed_sf)
            .ok_or_else(|| {
                DpfError::ConfigError("calculated Astra SF commitment exceeds u32".to_string())
            })?;
        (total, total)
    } else {
        calculate_pf_sf_capacity(
            interfaces.as_ref(),
            config.intercept_bridging.as_ref(),
            config.pf_total_sf_reserved,
            additional_managed_sf,
        )?
    };

    // GB200 must always fit managed SF commitment. Its historical fixed profile need not honor the
    // entire shared intercept reserve when slots, endpoint reservations, and extra headroom are zero.
    let sf_requirement = if config.deployment_type == DpuDeploymentType::Bf3Gb200
        && (config.intercept_bridging.is_none()
            || (config.service_vpc_slots.is_empty()
                && config.max_active_service_vpc_interfaces_per_dpu == 0
                && config.additional_managed_sf == 0))
    {
        managed_sf_count
    } else {
        pf_total_sf
    };
    // Preserve Astra's legacy ceiling behavior without slots, headroom, or direct SF demand.
    // BF3/BF4 legacy pool overrides remain valid without slots; GB200 is always fixed.
    // Astra direct SF consumers and headroom change its pool without slots, so both must fit the ceiling.
    // The BAR calculations and GB200 profile context below only add detail to the error message.
    if (config.deployment_type == DpuDeploymentType::Bf3Gb200
        || !config.service_vpc_slots.is_empty()
        || (config.deployment_type == DpuDeploymentType::Bf4Astra && additional_managed_sf != 0))
        && sf_requirement > sf_limit
    {
        // These platform-sized allocations fit in u64; the ceiling does not qualify physical BAR support.
        let sf_bar_kib = 1_u64 << sf_bar_exponent;
        let required_bar_kib = u64::from(sf_requirement) * sf_bar_kib;
        let ceiling_bar_kib = u64::from(sf_limit) * sf_bar_kib;
        let profile_context = if config.deployment_type == DpuDeploymentType::Bf3Gb200 {
            format!(
                "; GB200 fixed profile (configured dpf.pf_total_sf_reserved={})",
                config.pf_total_sf_reserved
            )
        } else {
            String::new()
        };
        return Err(DpfError::ConfigError(format!(
            "{:?} requires PF_TOTAL_SF={sf_requirement} ({required_bar_kib} KiB SF BAR per PF), exceeding the SF ceiling {sf_limit} ({ceiling_bar_kib} KiB per PF){profile_context}",
            config.deployment_type,
        )));
    }
    // Keep the resolved total aligned with GB200's fixed emitted profile.
    let pf_total_sf = if config.deployment_type == DpuDeploymentType::Bf3Gb200 {
        sf_limit
    } else {
        pf_total_sf
    };

    Ok(ResolvedInitialization {
        interfaces,
        pf_total_sf,
    })
}

/// Builds one DPUServiceInterface with an optional deployment suffix and node selector.
fn build_service_interface_with_scope(
    iface: &DpuServiceInterfaceTemplateDefinition,
    namespace: &str,
    suffix: &str,
    dpu_cluster_node_labels: Option<&BTreeMap<String, String>>,
) -> DPUServiceInterface {
    let (interface_type, physical, pf, vf, patch) = match &iface.iface_type {
        DpuServiceInterfaceTemplateType::Physical => (
            DpuServiceInterfaceTemplateSpecTemplateSpecInterfaceType::Physical,
            Some(DpuServiceInterfaceTemplateSpecTemplateSpecPhysical {
                interface_name: iface.name.clone(),
            }),
            None,
            None,
            None,
        ),
        DpuServiceInterfaceTemplateType::Pf => (
            DpuServiceInterfaceTemplateSpecTemplateSpecInterfaceType::Pf,
            None,
            Some(DpuServiceInterfaceTemplateSpecTemplateSpecPf {
                pf_id: iface.pf_id,
                virtual_network: None,
                // Preserve the legacy unscoped spec; controller selection belongs to the explicit
                // deployment-scoping migration and would otherwise reconcile existing resources.
                nic_selector: dpu_cluster_node_labels.is_some().then_some(
                    DpuServiceInterfaceTemplateSpecTemplateSpecPfNicSelector {
                        controller_number: Some(1),
                        pci: None,
                        r#type: DpuServiceInterfaceTemplateSpecTemplateSpecPfNicSelectorType::Dpu,
                    },
                ),
            }),
            None,
            None,
        ),
        DpuServiceInterfaceTemplateType::Vf => (
            DpuServiceInterfaceTemplateSpecTemplateSpecInterfaceType::Vf,
            None,
            None,
            Some(DpuServiceInterfaceTemplateSpecTemplateSpecVf {
                parent_interface_ref: Some(if iface.pf_id == 0 {
                    "p0".to_string()
                } else {
                    "p1".to_string()
                }),
                pf_id: iface.pf_id,
                vf_id: iface.vf_id,
                virtual_network: None,
                // Keep the VF selector symmetric with its parent PF and absent in legacy mode.
                nic_selector: dpu_cluster_node_labels.is_some().then_some(
                    DpuServiceInterfaceTemplateSpecTemplateSpecVfNicSelector {
                        controller_number: Some(1),
                        pci: None,
                        r#type: DpuServiceInterfaceTemplateSpecTemplateSpecVfNicSelectorType::Dpu,
                    },
                ),
            }),
            None,
        ),
        DpuServiceInterfaceTemplateType::Patch(patch) => (
            DpuServiceInterfaceTemplateSpecTemplateSpecInterfaceType::Patch,
            None,
            None,
            None,
            Some(DpuServiceInterfaceTemplateSpecTemplateSpecPatch {
                peer_bridge: patch.peer_bridge.clone(),
                peer_external_i_ds: patch.peer_external_ids.clone(),
                peer_patch_name: (!patch.peer_patch_name.is_empty())
                    .then(|| patch.peer_patch_name.clone()),
            }),
        ),
    };

    let resource_name = service_cr_name(&iface.name, suffix);
    let mut cr = DPUServiceInterface::new(
        &resource_name,
        DpuServiceInterfaceSpec {
            cluster_selector: None,
            template: DpuServiceInterfaceTemplate {
                metadata: None,
                spec: DpuServiceInterfaceTemplateSpec {
                    node_selector: dpu_cluster_node_labels.map(|labels| {
                        DpuServiceInterfaceTemplateSpecNodeSelector {
                            match_expressions: None,
                            match_labels: Some(labels.clone()),
                        }
                    }),
                    template: DpuServiceInterfaceTemplateSpecTemplate {
                        metadata: Some(DpuServiceInterfaceTemplateSpecTemplateMetadata {
                            annotations: None,
                            labels: Some(std::collections::BTreeMap::from([(
                                "interface".to_string(),
                                iface.name.clone(),
                            )])),
                        }),
                        spec: DpuServiceInterfaceTemplateSpecTemplateSpec {
                            interface_type,
                            node: None,
                            ovn: None,
                            pf,
                            physical,
                            service: None,
                            vf,
                            vlan: None,
                            patch,
                        },
                    },
                },
            },
            dpu_cluster_selector: None,
        },
    );
    cr.metadata = ObjectMeta {
        name: cr.metadata.name.clone(),
        namespace: Some(namespace.to_string()),
        ..Default::default()
    };
    cr
}

/// Builds the legacy unscoped DPUServiceInterface retained for compatibility.
pub fn build_service_interface(
    iface: &DpuServiceInterfaceTemplateDefinition,
    namespace: &str,
) -> DPUServiceInterface {
    build_service_interface_with_scope(iface, namespace, "", None)
}

/// Builds and applies DPUServiceInterfaces. Deployment-scoped names are
/// used if deployment_scoped_service_interfaces=true is configured.
async fn apply_service_interface_templates_with_scope<
    R: crate::repository::DpuServiceInterfaceRepository,
>(
    repo: &R,
    namespace: &str,
    interfaces: &[DpuServiceInterfaceTemplateDefinition],
    suffix: &str,
    dpu_cluster_node_labels: Option<&BTreeMap<String, String>>,
) -> Result<(), crate::error::DpfError> {
    for iface in interfaces {
        let cr =
            build_service_interface_with_scope(iface, namespace, suffix, dpu_cluster_node_labels);
        crate::repository::DpuServiceInterfaceRepository::apply(repo, &cr).await?;
    }
    Ok(())
}

async fn wait_for_service_interface_deletions<
    R: crate::repository::DpuServiceInterfaceRepository,
>(
    repo: &R,
    names: &[String],
    namespace: &str,
) -> Result<(), DpfError> {
    let mut poll_interval = SERVICE_INTERFACE_DELETE_INITIAL_POLL_INTERVAL;
    loop {
        let remaining_names = futures::future::try_join_all(names.iter().map(|name| async move {
            crate::repository::DpuServiceInterfaceRepository::get(repo, name, namespace)
                .await
                .map(|interface| interface.is_some().then(|| name.clone()))
        }))
        .await?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        if remaining_names.is_empty() {
            return Ok(());
        }
        tokio::time::sleep(poll_interval).await;
        poll_interval = poll_interval
            .saturating_mul(2)
            .min(SERVICE_INTERFACE_DELETE_MAX_POLL_INTERVAL);
    }
}

/// Deletes one migration's exact stale ServiceInterface set and waits for DPF finalizers before
/// the caller applies replacements. After ten minutes it logs operator guidance and keeps waiting.
async fn delete_service_interfaces_for_migration<
    R: crate::repository::DpuServiceInterfaceRepository,
>(
    repo: &R,
    namespace: &str,
    mut stale_names: Vec<String>,
    migration: &'static str,
) -> Result<(), crate::error::DpfError> {
    stale_names.sort_unstable();
    stale_names.dedup();
    if stale_names.is_empty() {
        tracing::info!(
            namespace,
            migration,
            "No stale DPUServiceInterfaces require one-way migration cleanup"
        );
        return Ok(());
    }

    tracing::info!(
        namespace,
        migration,
        service_interfaces = ?stale_names,
        blocked_log_delay = ?SERVICE_INTERFACE_MIGRATION_BLOCKED_LOG_DELAY,
        "Starting DPUServiceInterface cleanup for one-way migration"
    );
    for name in &stale_names {
        tracing::info!(
            namespace,
            migration,
            service_interface = %name,
            "Deleting stale DPUServiceInterface during one-way migration"
        );
    }
    // Continue waiting after the blocked-migration log. This leaves the startup attempt intact
    // instead of restarting NICo and submitting the same deletes again.
    let cleanup = async {
        futures::future::try_join_all(stale_names.iter().map(|name| async {
            crate::repository::DpuServiceInterfaceRepository::delete(repo, name, namespace).await
        }))
        .await?;
        wait_for_service_interface_deletions(repo, &stale_names, namespace).await
    };
    tokio::pin!(cleanup);
    let cleanup_result = tokio::select! {
        result = &mut cleanup => result,
        _ = tokio::time::sleep(SERVICE_INTERFACE_MIGRATION_BLOCKED_LOG_DELAY) => {
            tracing::error!(
                namespace,
                migration,
                service_interfaces = ?stale_names,
                "DPUServiceInterface cleanup remains blocked after ten minutes during one-way migration; NICo will continue waiting and replacements will not be created. Inspect DPUServiceInterface deletion and finalizer status in this namespace; once DPF completes cleanup, initialization resumes automatically"
            );
            cleanup.await
        }
    };
    match cleanup_result {
        Ok(()) => {}
        Err(error) => {
            tracing::error!(
                namespace,
                migration,
                service_interfaces = ?stale_names,
                error = %error,
                "DPUServiceInterface cleanup failed during one-way migration"
            );
            return Err(error);
        }
    }
    tracing::info!(
        namespace,
        migration,
        "DPUServiceInterface cleanup completed; applying replacements"
    );

    Ok(())
}

async fn delete_stale_unscoped_legacy_service_interfaces<
    R: crate::repository::DpuServiceInterfaceRepository,
>(
    repo: &R,
    namespace: &str,
) -> Result<(), crate::error::DpfError> {
    let stale_names = crate::repository::DpuServiceInterfaceRepository::list(repo, namespace, None)
        .await?
        .into_iter()
        .filter(|interface| interface.spec.template.spec.node_selector.is_none())
        .filter_map(|interface| interface.metadata.name)
        .collect::<Vec<_>>();
    delete_service_interfaces_for_migration(repo, namespace, stale_names, "unscoped-to-scoped")
        .await
}

/// Removes only the scoped PF/VF resources emitted by topology-free Astra releases.
///
/// Physical `p0`/`p1`, fixed CX/xplane Patch resources, and immutable flavor templates are shared
/// or retained across the transition and therefore are deliberately outside this cleanup.
async fn delete_pre_topology_scoped_astra_pf_vf_interfaces<
    R: crate::repository::DpuServiceInterfaceRepository,
>(
    repo: &R,
    namespace: &str,
) -> Result<(), crate::error::DpfError> {
    let suffix = service_interface_cr_suffix(DpuDeploymentType::Bf4Astra);

    // Pin the exact historical generation so future inventory changes cannot broaden deletion.
    let pre_topology_names = ["pf0hpf", "pf1hpf"]
        .into_iter()
        .map(|name| service_cr_name(name, suffix))
        .chain((0..=13).map(|vf_id| service_cr_name(&format!("pf0vf{vf_id}"), suffix)))
        .collect::<BTreeSet<_>>();
    let stale_names = crate::repository::DpuServiceInterfaceRepository::list(repo, namespace, None)
        .await?
        .into_iter()
        .filter(|interface| interface.spec.template.spec.node_selector.is_some())
        .filter_map(|interface| interface.metadata.name)
        .filter(|name| pre_topology_names.contains(name))
        .collect::<Vec<_>>();

    delete_service_interfaces_for_migration(
        repo,
        namespace,
        stale_names,
        "pre-topology-scoped-astra-to-topology",
    )
    .await
}

async fn create_flavor_services_and_deployment<
    R: DpuServiceTemplateRepository
        + DpuServiceConfigurationRepository
        + DpuDeploymentRepository
        + DpuFlavorRepository
        + DpuFlavorTemplateRepository
        + DpuServiceNADRepository
        + crate::repository::DpuServiceInterfaceRepository,
    L: ResourceLabeler,
>(
    repo: &R,
    namespace: &str,
    labeler: &L,
    services: &[ServiceDefinition],
    source: &DpuProvisioningSource,
    config: &InitDpfResourcesConfig,
    resolved: &ResolvedInitialization<'_>,
) -> Result<(), DpfError> {
    let deployment_type = config.deployment_type;
    let interfaces = resolved.interfaces.as_ref();
    let deployment_node_labels = labeler.node_labels_for_deployment_type(deployment_type)?;
    if config.deployment_scoped_service_interfaces && deployment_node_labels.is_empty() {
        return Err(DpfError::ConfigError(format!(
            "deployment-scoped initialization requires management-plane DPUNode labels for {deployment_type:?}"
        )));
    }

    let flavor_name = match deployment_type {
        DpuDeploymentType::Bf4Astra => {
            create_dpu_flavor_template(repo, namespace, config, resolved).await?
        }
        DpuDeploymentType::Bf3 | DpuDeploymentType::Bf3Gb200 | DpuDeploymentType::Bf4Generic => {
            create_dpu_flavor(repo, namespace, config, resolved).await?
        }
    };

    let interface_suffix = if config.deployment_scoped_service_interfaces {
        service_interface_cr_suffix(deployment_type)
    } else {
        ""
    };
    let dpu_cluster_node_labels = config
        .deployment_scoped_service_interfaces
        .then(|| dpu_cluster_node_selector(namespace, &config.deployment_name));

    // ROLLOUT SAFETY (DPF DATA PLANE):
    //
    // The disabled path must retain the legacy resource names and empty selectors so installing a
    // new NICo release does not trigger a scoping migration for existing BF3/BF4 interfaces. The
    // enabled path intentionally creates `-bf3`, `-bf3gb200`, `-bf4`, and `-astra` resources.
    //
    // LABEL-PLANE SAFETY: A DPUServiceInterface node selector is evaluated against Nodes in the
    // remote DPU cluster, not management-cluster DPUNode CRs. DPF propagates its canonical
    // `owned-by-dpudeployment=<namespace>_<deployment>` label to those remote Nodes, so scoped
    // interfaces must select that label. The deployment-class labels above remain exclusively for
    // management-plane DPUNode and DPUDeployment selection. Reusing them here matches zero remote
    // Nodes and prevents DPF from instantiating concrete ServiceInterfaces.
    //
    // Enabling scoped mode changes names and selectors, triggering DPF reconciliation.
    //
    // A legacy interface matches every remote DPU-cluster Node and needs
    // to be removed before creating its scoped replacement.
    if config.deployment_scoped_service_interfaces {
        delete_stale_unscoped_legacy_service_interfaces(repo, namespace)
            .await
            .map_err(|error| {
                DpfError::InvalidState(format!(
                    "failed to remove legacy DPUServiceInterfaces ({error}); resolve the deletion failure, then retry initialization. Check for legacy interfaces that may be only partially removed"
                ))
            })?;
    }

    // Replace only Astra's historical static PF/VF generation. Waiting for deletion prevents
    // omitted static resources from coexisting with topology-specific replacements.
    if config.deployment_scoped_service_interfaces
        && deployment_type == DpuDeploymentType::Bf4Astra
        && config.intercept_bridging.is_some()
    {
        delete_pre_topology_scoped_astra_pf_vf_interfaces(repo, namespace)
            .await
            .map_err(|source| DpfError::MigrationFailed {
                context: "failed to remove pre-topology scoped Astra PF/VF DPUServiceInterfaces; resolve the deletion failure, then retry initialization".to_string(),
                source: Box::new(source),
            })?;
    }

    // Reducing the service-VPC slot count intentionally does not prune higher-index templates here.
    // Deleting a DPUServiceInterface removes live per-DPU interfaces; operators must prune
    // obsolete slot CRs only after every DPU has stopped using them.
    //
    // Patch CRs require their peer bridge, so preserve flavor creation before interface templates.
    // DPF may keep patch interfaces Pending until the deployment reprovisions onto that flavor.
    apply_service_interface_templates_with_scope(
        repo,
        namespace,
        interfaces,
        interface_suffix,
        dpu_cluster_node_labels.as_ref(),
    )
    .await
    .map_err(|error| {
        tracing::error!(
            namespace,
            ?deployment_type,
            deployment_scoped_service_interfaces = config.deployment_scoped_service_interfaces,
            error = %error,
            "Failed to apply DPUServiceInterfaces"
        );
        DpfError::InvalidState(format!(
            "failed to apply DPUServiceInterfaces ({error}); resolve the apply failure, then retry initialization. If a scoped migration was in progress, legacy interfaces may have been removed and replacements may be only partially created"
        ))
    })?;
    if config.deployment_scoped_service_interfaces {
        tracing::info!(
            namespace,
            ?deployment_type,
            "Scoped DPUServiceInterface replacements applied successfully"
        );
    }
    // Each deployment gets its own service/NAD CRs (suffixed by deployment type)
    // so BF3 and BF4 do not overwrite each other's Helm values/versions in the
    // shared namespace. `nad_rename` maps each deployment-local NAD name to its
    // suffixed CR name so service configurations reference the right NAD.
    let suffix = deployment_cr_suffix(deployment_type);
    let nad_rename = service_nad_renames(services, suffix);

    for svc in services {
        DpuServiceTemplateRepository::apply(repo, &build_service_template(svc, namespace, suffix))
            .await?;
        DpuServiceConfigurationRepository::apply(
            repo,
            &build_service_configuration(svc, namespace, suffix, &nad_rename),
        )
        .await?;
        for nad in &svc.service_nads {
            DpuServiceNADRepository::apply(repo, &build_service_nad(nad, namespace, suffix))
                .await?;
        }
    }

    let deployment = build_deployment(
        services,
        &config.deployment_name,
        source,
        &flavor_name,
        namespace,
        interfaces,
        deployment_node_labels,
        deployment_type,
    );
    DpuDeploymentRepository::apply(repo, &deployment).await?;
    Ok(())
}

impl<
    R: BfbRepository
        + BlueFieldSoftwareRepository
        + DpuFlavorRepository
        + DpuFlavorTemplateRepository
        + DpuDeploymentRepository
        + DpuServiceTemplateRepository
        + DpuServiceConfigurationRepository
        + DpuServiceNADRepository
        + crate::repository::DpuServiceInterfaceRepository
        + K8sConfigRepository
        + DpfOperatorConfigRepository,
    L: ResourceLabeler,
> DpfSdk<R, L>
{
    /// Create all initialization resources for the "Provision a DPU" flow.
    ///
    /// Resources are applied in dependency order: provisioning source (BFB or BlueFieldSoftware), flavor support ConfigMaps, DPUFlavor or Astra DPUFlavorTemplate, DPUServiceInterfaces, service templates/configurations/NADs, and DPUDeployment.
    ///
    /// Scoped initialization first removes legacy unscoped DPUServiceInterfaces. Topology-backed Astra additionally removes only the historical scoped static PF/VF interfaces. Cleanup waits for DPF finalizers without a timeout; after ten minutes it logs operator guidance and continues waiting. No replacement DPUServiceInterfaces, dependent services, or deployment are published until cleanup completes.
    ///
    /// Kubernetes writes are not transactional. Cancellation or repository failure may leave accepted deletions or replacement interfaces partially persisted; retrying the same initialization discovers that state and safely converges.
    ///
    /// See: https://docs.nvidia.com/networking/display/dpf2507/component+description#ProvisionaDPU
    pub async fn create_initialization_objects(
        &self,
        config: &InitDpfResourcesConfig,
    ) -> Result<(), DpfError> {
        // Keep validation here for split-phase callers that construct the SDK separately.
        let resolved = resolve_initialization_inventory(config, Some(&self.namespace))?;
        self.create_initialization_objects_resolved(config, resolved)
            .await
    }

    /// Applies initialization resources from state that has already passed pure preflight.
    async fn create_initialization_objects_resolved(
        &self,
        config: &InitDpfResourcesConfig,
        resolved: ResolvedInitialization<'_>,
    ) -> Result<(), DpfError> {
        validate_bf4_astra_ra2_2_runtime_configmap(
            &*self.repo,
            &self.namespace,
            config.deployment_type,
        )
        .await?;

        let source = match &config.bluefield_software {
            Some(params) => DpuProvisioningSource::BlueFieldSoftware(
                create_bluefield_software(&*self.repo, &self.namespace, params).await?,
            ),
            None => DpuProvisioningSource::Bfb(
                create_bfb(&*self.repo, &self.namespace, &config.bfb_url).await?,
            ),
        };
        let services = if config.services.is_empty() {
            crate::services::default_services(&crate::services::ServiceRegistryConfig::default())
        } else {
            config.services.clone()
        };
        // Before the flavor: it references these with `optional` unset, so a DPU
        // instantiated in between would point at a ConfigMap that does not exist.
        create_extra_script_configmaps(&*self.repo, &self.namespace, config.deployment_type)
            .await?;
        create_flavor_services_and_deployment(
            &*self.repo,
            &self.namespace,
            &self.labeler,
            &services,
            &source,
            config,
            &resolved,
        )
        .await?;

        Ok(())
    }
}

impl<R: crate::repository::DpuServiceInterfaceRepository, L> DpfSdk<R, L> {
    /// Removes NICo's obsolete static PF1 interface after deployment updates and waits until
    /// DPF completes deletion. Only BF3 profiles are called here. Explicit PF1 inventories and
    /// VMaaS PF1 topology are preserved. Note that if `bf4_configured` is set
    /// then BF3 unscoped pf1 is not removed.
    /// Deletes are submitted concurrently, with duplicate unscoped names
    /// removed. Lookup, deletion, and polling share one two-minute
    /// deadline for the entire batch. Expiry returns a timeout error.
    pub async fn cleanup_stale_pf1_interfaces(
        &self,
        configs: &[&InitDpfResourcesConfig],
        bf4_configured: bool,
    ) -> Result<(), DpfError> {
        let mut names = Vec::new();
        for config in configs {
            if !matches!(
                config.deployment_type,
                DpuDeploymentType::Bf3 | DpuDeploymentType::Bf3Gb200
            ) {
                continue;
            }
            // Explicit VMaaS PF1 selections remain authoritative even on BF3.
            if config.intercept_bridging.as_ref().is_some_and(|topology| {
                topology
                    .interfaces()
                    .iter()
                    .any(|interface| interface.identity.pf_id == 1)
            }) || resolve_initialization_inventory(config, Some(&self.namespace))?
                .interfaces
                .iter()
                .any(|interface| interface.name == "pf1hpf")
            {
                // An explicit request protects the shared interface for every unscoped deployment.
                if !config.deployment_scoped_service_interfaces {
                    return Ok(());
                }
                continue;
            }

            let name = if config.deployment_scoped_service_interfaces {
                service_cr_name(
                    "pf1hpf",
                    service_interface_cr_suffix(config.deployment_type),
                )
            } else {
                // BF4 still needs the shared, unscoped PF1 interface.
                if bf4_configured {
                    continue;
                }
                "pf1hpf".to_string()
            };
            names.push(name);
        }
        names.sort();
        names.dedup();
        if names.is_empty() {
            return Ok(());
        }
        let cleanup = async {
            let deletes = names.iter().map(|name| async move {
                if crate::repository::DpuServiceInterfaceRepository::get(
                    &*self.repo,
                    name,
                    &self.namespace,
                )
                .await?
                .is_none()
                {
                    return Ok(());
                }
                tracing::info!(
                    namespace = %self.namespace,
                    service_interface = %name,
                    "Deleting obsolete PF1 interface and waiting for DPF cleanup"
                );
                crate::repository::DpuServiceInterfaceRepository::delete(
                    &*self.repo,
                    name,
                    &self.namespace,
                )
                .await
            });
            futures::future::try_join_all(deletes).await?;
            wait_for_service_interface_deletions(&*self.repo, &names, &self.namespace).await
        };
        tokio::time::timeout(STALE_PF1_INTERFACE_CLEANUP_TIMEOUT, cleanup)
            .await
            .map_err(|_| {
                DpfError::timeout(
                    "stale PF1 interface cleanup",
                    format!(
                        "PF1 interfaces {names:?} in namespace {} were not cleaned up within two minutes",
                        self.namespace,
                    ),
                )
            })?
    }
}

impl<R: DpuDeploymentRepository, L> DpfSdk<R, L> {
    /// Update the BFB reference in a DPUDeployment.
    ///
    /// Patches the deployment to point to the given BFB name.
    /// The BFB CR must already exist.
    pub async fn update_deployment_bfb(
        &self,
        deployment_name: &str,
        bfb_name: &str,
    ) -> Result<(), DpfError> {
        let patch = json!({
            "spec": {
                "dpus": {
                    "bfb": bfb_name
                }
            }
        });
        DpuDeploymentRepository::patch(&*self.repo, deployment_name, &self.namespace, patch).await
    }
}

/// Builds a checked DPUServiceInterface from DetachedDpuServiceInterfaceDefinition and rejects
/// missing required fields before repository calls.
fn detached_dpu_service_interface_to_resource(
    interface: &DetachedDpuServiceInterfaceDefinition,
) -> Result<DPUServiceInterface, DpfError> {
    let interface_spec = match &interface.interface {
        DetachedDpuServiceInterface::Service {
            service_id,
            interface_name,
            network,
        } => json!({
            "interfaceType": "service",
            "service": {
                "serviceID": service_id,
                "interfaceName": interface_name,
                "network": network,
            },
        }),
        DetachedDpuServiceInterface::Patch { peer_bridge } => json!({
            "interfaceType": "patch",
            "patch": {"peerBridge": peer_bridge},
        }),
    };
    Ok(serde_json::from_value(json!({
        "apiVersion": "svc.dpu.nvidia.com/v1alpha1",
        "kind": "DPUServiceInterface",
        "metadata": {
            "name": interface.name,
            "namespace": interface.namespace,
            "labels": interface.labels,
        },
        "spec": {
            "template": {
                "metadata": {"labels": interface.template_labels},
                "spec": {
                    "nodeSelector": {"matchLabels": interface.node_selector_labels},
                    "template": {
                        "metadata": {"labels": interface.template_labels},
                        "spec": interface_spec,
                    },
                },
            },
        },
    }))?)
}

/// Builds the checked DPUServiceChain CR for one detached registration parent.
/// Converts interface label selectors into chain ports so generated children cannot
/// connect to unrelated interfaces.
fn detached_dpu_service_chain_to_resource(
    chain: &DetachedDpuServiceChainDefinition,
) -> Result<DPUServiceChain, DpfError> {
    // Require identity independently of NotIn, which also matches Nodes without this label.
    let mut expressions = vec![json!({"key": DPU_MACHINE_ID_LABEL, "operator": "Exists"})];
    let excluded_dpu_ids = chain
        .excluded_dpu_ids
        .iter()
        .map(ToString::to_string)
        .collect::<BTreeSet<_>>();
    if !excluded_dpu_ids.is_empty() {
        expressions.push(
            json!({"key": DPU_MACHINE_ID_LABEL, "operator": "NotIn", "values": excluded_dpu_ids}),
        );
    }
    let annotations = chain.selector_version.map(|version| {
        BTreeMap::from([(
            SERVICE_VPC_CHAIN_SELECTOR_VERSION_ANNOTATION,
            version.to_string(),
        )])
    });
    let ports = chain
        .interface_selectors
        .iter()
        .map(|selector| json!({"serviceInterface": {"matchLabels": selector}}))
        .collect::<Vec<_>>();
    Ok(serde_json::from_value(json!({
        "apiVersion": "svc.dpu.nvidia.com/v1alpha1",
        "kind": "DPUServiceChain",
        "metadata": {
            "name": chain.name,
            "namespace": chain.namespace,
            "labels": chain.labels,
        },
        "spec": {
            "template": {
                "metadata": {"labels": chain.template_labels, "annotations": annotations},
                "spec": {
                    "nodeSelector": {"matchLabels": chain.node_selector_labels, "matchExpressions": expressions},
                    "template": {
                        "metadata": {"labels": chain.template_labels, "annotations": annotations},
                        "spec": {
                            "switches": [{
                                "ports": ports,
                                "serviceMTU": chain.service_mtu,
                            }],
                        },
                    },
                },
            },
        },
    }))?)
}

/// Returns the canonical DPUServiceInterface spec used to validate immutable attachment
/// fields and detect mutable drift.
/// Builds through the creation converter so validation and repair match the CR sent to Kubernetes.
pub fn detached_dpu_service_interface_spec(
    interface: &DetachedDpuServiceInterfaceDefinition,
) -> Result<serde_json::Value, DpfError> {
    Ok(serde_json::to_value(
        detached_dpu_service_interface_to_resource(interface)?.spec,
    )?)
}

/// Returns the canonical DPUServiceChain spec used to detect selector, port, and MTU drift.
/// Builds through the creation converter so repair matches the CR sent to Kubernetes.
fn detached_dpu_service_chain_spec(
    chain: &DetachedDpuServiceChainDefinition,
) -> Result<serde_json::Value, DpfError> {
    Ok(serde_json::to_value(
        detached_dpu_service_chain_to_resource(chain)?.spec,
    )?)
}

/// Builds a chain spec with the supplied registration UID in both templates so remote sets and
/// chains can be correlated with their management DPUServiceChain.
/// Callers must supply the UID from their DPUServiceChain observation. Empty UIDs are rejected.
pub fn registered_dpu_service_chain_spec(
    chain: &DetachedDpuServiceChainDefinition,
    registration_uid: &str,
) -> Result<serde_json::Value, DpfError> {
    if registration_uid.is_empty() {
        return Err(DpfError::InvalidState(
            "DPUServiceChain registration UID is empty".to_owned(),
        ));
    }
    let mut registered = chain.clone();
    registered.template_labels.insert(
        SERVICE_VPC_CHAIN_REGISTRATION_UID_LABEL.to_owned(),
        registration_uid.to_owned(),
    );
    detached_dpu_service_chain_spec(&registered)
}

/// Converts a checked DPUServiceInterface into a DetachedDpfResourceObservation while
/// retaining fields needed to validate ownership and drift or fence patches and deletions.
fn detached_dpu_service_interface_from_resource(
    interface: DPUServiceInterface,
) -> Result<DetachedDpfResourceObservation, DpfError> {
    Ok(DetachedDpfResourceObservation {
        name: interface.metadata.name,
        namespace: interface.metadata.namespace,
        labels: interface.metadata.labels.unwrap_or_default(),
        spec: serde_json::to_value(interface.spec)?,
        uid: interface.metadata.uid,
        resource_version: interface.metadata.resource_version,
        is_deleting: interface.metadata.deletion_timestamp.is_some(),
    })
}

/// Converts a checked DPUServiceChain into a DetachedDpfResourceObservation while retaining
/// fields needed to validate ownership and drift or fence patches and deletions.
fn detached_dpu_service_chain_from_resource(
    chain: DPUServiceChain,
) -> Result<DetachedDpfResourceObservation, DpfError> {
    Ok(DetachedDpfResourceObservation {
        name: chain.metadata.name,
        namespace: chain.metadata.namespace,
        labels: chain.metadata.labels.unwrap_or_default(),
        spec: serde_json::to_value(chain.spec)?,
        uid: chain.metadata.uid,
        resource_version: chain.metadata.resource_version,
        is_deleting: chain.metadata.deletion_timestamp.is_some(),
    })
}

impl<R: DpuServiceInterfaceRepository, L> DpfSdk<R, L> {
    /// Lists dynamic service interfaces, optionally restricted by a Kubernetes label selector.
    pub async fn list_detached_dpu_service_interfaces(
        &self,
        label_selector: Option<&str>,
    ) -> Result<Vec<DetachedDpfResourceObservation>, DpfError> {
        DpuServiceInterfaceRepository::list(&*self.repo, &self.namespace, label_selector)
            .await?
            .into_iter()
            .map(detached_dpu_service_interface_from_resource)
            .collect()
    }

    /// Gets one dynamic service interface by its deterministic Kubernetes name.
    pub async fn get_detached_dpu_service_interface(
        &self,
        name: &str,
    ) -> Result<Option<DetachedDpfResourceObservation>, DpfError> {
        DpuServiceInterfaceRepository::get(&*self.repo, name, &self.namespace)
            .await?
            .map(detached_dpu_service_interface_from_resource)
            .transpose()
    }

    /// Creates one detached service interface without force-applying an existing deterministic
    /// name.
    pub async fn create_detached_dpu_service_interface(
        &self,
        definition: &DetachedDpuServiceInterfaceDefinition,
    ) -> Result<DetachedDpfResourceObservation, DpfError> {
        let mut resource = detached_dpu_service_interface_to_resource(definition)?;
        resource.metadata.namespace = Some(self.namespace.clone());
        let created = DpuServiceInterfaceRepository::create(&*self.repo, &resource).await?;
        detached_dpu_service_interface_from_resource(created)
    }

    /// Applies a revision-fenced JSON Patch and returns the resulting service-interface
    /// observation.
    pub async fn patch_detached_dpu_service_interface(
        &self,
        name: &str,
        patch: serde_json::Value,
    ) -> Result<DetachedDpfResourceObservation, DpfError> {
        let patched =
            DpuServiceInterfaceRepository::patch(&*self.repo, name, &self.namespace, patch).await?;
        detached_dpu_service_interface_from_resource(patched)
    }

    /// Deletes the exact detached service interface previously observed.
    pub async fn delete_detached_dpu_service_interface(
        &self,
        name: &str,
        preconditions: &DpfDeletePreconditions,
    ) -> Result<(), DpfError> {
        DpuServiceInterfaceRepository::delete_if_current(
            &*self.repo,
            name,
            &self.namespace,
            preconditions,
        )
        .await
    }
}

// Match the ten-second management request budget used for operator-version and identity reads.
// Each call includes client capacity waits; retries belong to later controller iterations.
const DPF_MANAGEMENT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounds one DPF management request so partial registration work can resume on a later iteration.
async fn bounded_management_request<T>(
    operation: &'static str,
    request: impl std::future::Future<Output = Result<T, DpfError>>,
) -> Result<T, DpfError> {
    tokio::time::timeout(DPF_MANAGEMENT_REQUEST_TIMEOUT, request)
        .await
        .map_err(|_| DpfError::timeout(operation, "ten-second attempt deadline exceeded"))?
}

impl<R: DpuServiceChainRepository, L> DpfSdk<R, L> {
    /// Lists dynamic service chains, optionally restricted by a Kubernetes label selector.
    pub async fn list_detached_dpu_service_chains(
        &self,
        label_selector: Option<&str>,
    ) -> Result<Vec<DetachedDpfResourceObservation>, DpfError> {
        DpuServiceChainRepository::list(&*self.repo, &self.namespace, label_selector)
            .await?
            .into_iter()
            .map(detached_dpu_service_chain_from_resource)
            .collect()
    }

    /// Gets one dynamic service chain by its deterministic Kubernetes name.
    pub async fn get_detached_dpu_service_chain(
        &self,
        name: &str,
    ) -> Result<Option<DetachedDpfResourceObservation>, DpfError> {
        DpuServiceChainRepository::get(&*self.repo, name, &self.namespace)
            .await?
            .map(detached_dpu_service_chain_from_resource)
            .transpose()
    }

    /// Creates a detached chain and stamps its assigned UID into both templates before returning.
    /// Existing names are never force-applied. Each POST or PATCH has a ten-second attempt deadline.
    /// An HTTP 400 or 422 PATCH rejection can add one bounded GET. Partial creation remains repairable.
    pub async fn create_detached_dpu_service_chain(
        &self,
        definition: &DetachedDpuServiceChainDefinition,
    ) -> Result<DetachedDpfResourceObservation, DpfError> {
        let mut resource = detached_dpu_service_chain_to_resource(definition)?;
        resource.metadata.namespace = Some(self.namespace.clone());
        // Publish the chain first because Kubernetes assigns the UID used by both templates.
        let created = bounded_management_request(
            "create DPUServiceChain",
            DpuServiceChainRepository::create(&*self.repo, &resource),
        )
        .await?;
        let observed = detached_dpu_service_chain_from_resource(created)?;

        // Check the create response before mutating its templates so an unexpected identity is not adopted.
        if observed.name.as_deref() != Some(definition.name.as_str())
            || observed.namespace.as_deref() != Some(self.namespace.as_str())
            || observed.is_deleting
            || !definition
                .labels
                .iter()
                .all(|(key, value)| observed.labels.get(key) == Some(value))
        {
            return Err(DpfError::InvalidState(
                "created DPUServiceChain identity does not match its definition".to_owned(),
            ));
        }
        let preconditions = observed.delete_preconditions()?;

        // Return only after the current UID has been published through the fenced spec update.
        self.patch_detached_dpu_service_chain(definition, &preconditions)
            .await
    }

    /// Replaces a DPUServiceChain spec in the SDK namespace using both observed write preconditions.
    ///
    /// Callers must verify the observed name, namespace, and registration labels and reject deleting
    /// chains before supplying the UID and resource version. Empty preconditions are rejected.
    /// Stamps the observed UID into both templates. Each PATCH or verification GET has a ten-second
    /// deadline without automatic retries. After an HTTP 400 or 422 PATCH rejection, returns
    /// PatchConflict if a verification GET finds absence or changed UID or resource version.
    /// A matching observation preserves the original validation error. Other errors, including failed
    /// verification reads, propagate.
    pub async fn patch_detached_dpu_service_chain(
        &self,
        definition: &DetachedDpuServiceChainDefinition,
        preconditions: &DpfResourcePreconditions,
    ) -> Result<DetachedDpfResourceObservation, DpfError> {
        if preconditions.resource_version.is_empty() {
            return Err(DpfError::InvalidState(
                "DPUServiceChain resource version is empty".to_owned(),
            ));
        }
        let name = &definition.name;
        let spec = registered_dpu_service_chain_spec(definition, &preconditions.uid)?;
        let patch = json!([
            {"op": "test", "path": "/metadata/uid", "value": preconditions.uid},
            {"op": "replace", "path": "/metadata/resourceVersion", "value": preconditions.resource_version},
            {"op": "replace", "path": "/spec", "value": spec},
        ]);
        let result = bounded_management_request(
            "patch DPUServiceChain",
            DpuServiceChainRepository::patch(&*self.repo, name, &self.namespace, patch),
        )
        .await;
        match result {
            Ok(patched) => detached_dpu_service_chain_from_resource(patched),
            // Recheck identity before treating a validation rejection as terminal for this registration.
            Err(error) if matches!(&error, DpfError::KubeError(kube::Error::Api(status)) if matches!(status.code, 400 | 422)) =>
            {
                let current = bounded_management_request(
                    "verify DPUServiceChain patch identity",
                    DpuServiceChainRepository::get(&*self.repo, name, &self.namespace),
                )
                .await?;
                if current.as_ref().is_none_or(|chain| {
                    chain.metadata.uid.as_deref() != Some(preconditions.uid.as_str())
                        || chain.metadata.resource_version.as_deref()
                            != Some(preconditions.resource_version.as_str())
                }) {
                    return Err(DpfError::PatchConflict {
                        kind: "DPUServiceChain",
                        name: name.clone(),
                    });
                }
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    /// Deletes the exact detached service chain previously observed.
    pub async fn delete_detached_dpu_service_chain(
        &self,
        name: &str,
        preconditions: &DpfDeletePreconditions,
    ) -> Result<(), DpfError> {
        DpuServiceChainRepository::delete_if_current(
            &*self.repo,
            name,
            &self.namespace,
            preconditions,
        )
        .await
    }
}

impl<R: DpuServiceRepository, L> DpfSdk<R, L> {
    /// Get any observed DPUService from the supplied namespace.
    pub async fn get_dpu_service(
        &self,
        service_name: &str,
        namespace: &str,
    ) -> Result<Option<DpuServiceObservation>, DpfError> {
        DpuServiceRepository::get(&*self.repo, service_name, namespace)
            .await?
            .map(dpu_service_from_resource)
            .transpose()
    }

    /// Create a direct, detached DPUService in the definition's namespace.
    ///
    /// The caller decides how to handle an `AlreadyExists` response, because
    /// the object must be checked for its particular ownership contract.
    pub async fn create_dpu_service(
        &self,
        service: &DetachedDpuServiceDefinition,
    ) -> Result<DpuServiceObservation, DpfError> {
        // Kubernetes namespace admission rejects creation when the target namespace is absent.
        let resource = dpu_service_to_resource(service);
        let created = DpuServiceRepository::create(&*self.repo, &resource).await?;
        dpu_service_from_resource(created)
    }

    /// Apply an RFC 6902 JSON Patch in the target namespace.
    pub async fn patch_dpu_service(
        &self,
        service_name: &str,
        namespace: &str,
        patch: serde_json::Value,
    ) -> Result<DpuServiceObservation, DpfError> {
        let patched =
            DpuServiceRepository::patch(&*self.repo, service_name, namespace, patch).await?;
        dpu_service_from_resource(patched)
    }

    /// Deletes the exact detached DPUService previously observed in the supplied namespace.
    /// Kubernetes preconditions prevent a same-name replacement from being removed after a race.
    pub async fn delete_dpu_service(
        &self,
        service_name: &str,
        namespace: &str,
        preconditions: &DpfDeletePreconditions,
    ) -> Result<(), DpfError> {
        DpuServiceRepository::delete_if_current(&*self.repo, service_name, namespace, preconditions)
            .await
    }
}

/// Converts DetachedDpuServiceDefinition into a checked DPUService while keeping generated CR types
/// behind DpfOperations.
fn dpu_service_to_resource(service: &DetachedDpuServiceDefinition) -> DPUService {
    DPUService {
        metadata: ObjectMeta {
            name: Some(service.name.clone()),
            namespace: Some(service.namespace.clone()),
            labels: (!service.labels.is_empty()).then(|| service.labels.clone()),
            ..Default::default()
        },
        spec: DpuServiceSpec {
            config_ports: None,
            deploy_in_cluster: service.deploy_in_cluster,
            dpu_cluster_selector: None,
            helm_chart: DpuServiceHelmChart {
                source: DpuServiceHelmChartSource {
                    chart: Some(service.helm_chart.chart.clone()),
                    path: None,
                    release_name: Some(service.helm_chart.release_name.clone()),
                    repo_url: service.helm_chart.repo_url.clone(),
                    version: service.helm_chart.version.clone(),
                },
                values: service.helm_chart.values.clone(),
            },
            interfaces: service.interfaces.clone(),
            paused: None,
            security: Some(DpuServiceSecurity {
                privileged: Some(service.security.privileged),
                spiffe: service
                    .security
                    .spiffe
                    .then_some(DpuServiceSecuritySpiffe {}),
            }),
            service_daemon_set: service.service_daemon_set.as_ref().map(|daemon_set| {
                DpuServiceServiceDaemonSet {
                    annotations: daemon_set.annotations.clone(),
                    labels: daemon_set.labels.clone(),
                    node_selector: daemon_set
                        .node_selector_labels
                        .as_ref()
                        .map(detached_node_selector),
                    resources: daemon_set.resources.clone(),
                    update_strategy: daemon_set.update_strategy.as_ref().map(|strategy| {
                        DpuServiceServiceDaemonSetUpdateStrategy {
                            r#type: strategy.strategy_type.clone(),
                            rolling_update: strategy.rolling_update.as_ref().map(|rolling| {
                                DpuServiceServiceDaemonSetUpdateStrategyRollingUpdate {
                                    max_surge: rolling.max_surge.clone(),
                                    max_unavailable: rolling.max_unavailable.clone(),
                                }
                            }),
                        }
                    }),
                }
            }),
            service_id: service.service_id.clone(),
        },
        status: None,
    }
}

/// Converts a generated DPF DPUService into DpuServiceObservation so controllers never depend on
/// generated CR types.
fn dpu_service_from_resource(service: DPUService) -> Result<DpuServiceObservation, DpfError> {
    let service_daemon_set = service
        .spec
        .service_daemon_set
        .map(|daemon_set| {
            Ok::<_, serde_json::Error>(DpuServiceDaemonSetObservation {
                node_selector: daemon_set
                    .node_selector
                    .as_ref()
                    .map(serde_json::to_value)
                    .transpose()?,
                annotations: daemon_set.annotations,
                labels: daemon_set.labels,
                resources: daemon_set.resources,
                update_strategy: daemon_set
                    .update_strategy
                    .as_ref()
                    .map(serde_json::to_value)
                    .transpose()?,
            })
        })
        .transpose()?;

    Ok(DpuServiceObservation {
        name: service.metadata.name,
        namespace: service.metadata.namespace,
        labels: service.metadata.labels.unwrap_or_default(),
        helm_chart: DpuServiceHelmChartObservation {
            repo_url: service.spec.helm_chart.source.repo_url,
            chart: service.spec.helm_chart.source.chart,
            version: service.spec.helm_chart.source.version,
            release_name: service.spec.helm_chart.source.release_name,
            values: service.spec.helm_chart.values,
        },
        deploy_in_cluster: service.spec.deploy_in_cluster,
        dpu_cluster_selector_present: service.spec.dpu_cluster_selector.is_some(),
        interfaces: service.spec.interfaces,
        paused: service.spec.paused,
        security: service
            .spec
            .security
            .map(|security| DpuServiceSecurityObservation {
                privileged: security.privileged,
                spiffe: security.spiffe.is_some(),
            }),
        service_daemon_set,
        service_id: service.spec.service_id,
        config_ports_present: service.spec.config_ports.is_some(),
        uid: service.metadata.uid,
        resource_version: service.metadata.resource_version,
        is_deleting: service.metadata.deletion_timestamp.is_some(),
    })
}

fn detached_node_selector(
    labels: &BTreeMap<String, String>,
) -> DpuServiceServiceDaemonSetNodeSelector {
    DpuServiceServiceDaemonSetNodeSelector {
        node_selector_terms: vec![DpuServiceServiceDaemonSetNodeSelectorNodeSelectorTerms {
            match_expressions: Some(
                labels
                    .iter()
                    .map(|(key, value)| {
                        DpuServiceServiceDaemonSetNodeSelectorNodeSelectorTermsMatchExpressions {
                            key: key.clone(),
                            operator: "In".to_owned(),
                            values: Some(vec![value.clone()]),
                        }
                    })
                    .collect(),
            ),
            match_fields: None,
        }],
    }
}

impl<R: DpuDeviceRepository, L: ResourceLabeler> DpfSdk<R, L> {
    /// Merge changes into a DPUDevice's DPU-cluster node labels.
    ///
    /// `dpu_device_name` is the raw device ID (without the `device-` CR
    /// prefix); the SDK applies the prefix internally. `Some(value)` adds or
    /// replaces a label, while `None` removes it. Existing node labels and
    /// cluster fields not named by `changes` are preserved. The DPU machine identity label is
    /// reserved. Attempts to set or remove it fail.
    pub async fn merge_dpu_device_node_labels(
        &self,
        dpu_device_name: &str,
        changes: BTreeMap<String, Option<String>>,
    ) -> Result<(), DpfError> {
        // Keep placement updates from reassigning the identity used by chain exclusions.
        if changes.contains_key(DPU_MACHINE_ID_LABEL) {
            return Err(DpfError::InvalidState(
                "DPU identity cannot be changed through placement label updates".to_owned(),
            ));
        }
        let cr_name = dpu_device_cr_name(dpu_device_name);
        let patch = json!({
            "spec": {
                "cluster": {
                    "nodeLabels": changes,
                },
            },
        });
        DpuDeviceRepository::patch(&*self.repo, &cr_name, &self.namespace, patch).await
    }

    /// Returns the DPU-cluster node labels on one DPUDevice CR.
    pub async fn get_dpu_device_node_labels(
        &self,
        dpu_device_name: &str,
    ) -> Result<BTreeMap<String, String>, DpfError> {
        let cr_name = dpu_device_cr_name(dpu_device_name);
        let device = DpuDeviceRepository::get(&*self.repo, &cr_name, &self.namespace)
            .await?
            .ok_or_else(|| DpfError::not_found("DPUDevice", &cr_name))?;
        Ok(device
            .spec
            .cluster
            .and_then(|cluster| cluster.node_labels)
            .unwrap_or_default())
    }

    /// Register a new DPU device.
    ///
    /// `astra_provisioning_inputs` pairs the expected-machine entry (host name and
    /// CX9 interfaces) with the site-configured rail/software-plane route prefixes.
    /// The expected-machine entry contains credentials and must not be logged or serialized.
    ///
    /// This operation is idempotent - if the device already exists, it will be
    /// skipped. This handles state machine retries gracefully.
    ///
    /// New devices declare their DPU machine ID in `spec.cluster.nodeLabels` for chain selectors.
    /// Existing-device retries do not backfill this identity. Callers must use
    /// [`Self::ensure_dpu_device_node_identity`] when backfill is needed and separately verify the
    /// remote Node.
    pub async fn register_dpu_device(
        &self,
        info: DpuDeviceInfo,
        astra_provisioning_inputs: Option<(&ExpectedMachine, AstraRoutePrefixes)>,
    ) -> Result<(), DpfError> {
        self.register_dpu_device_internal(info, astra_provisioning_inputs, None)
            .await
    }

    /// Create a DPUDevice with its per-device credential reference already set.
    ///
    /// The Secret must have been created in this SDK's namespace first. Existing devices are
    /// never switched to a different credential by registration; a mismatched reference is an error.
    /// New-device Node identity and existing-device backfill follow [`Self::register_dpu_device`].
    pub async fn register_dpu_device_with_credential(
        &self,
        info: DpuDeviceInfo,
        astra_provisioning_inputs: Option<(&ExpectedMachine, AstraRoutePrefixes)>,
        secret_name: &str,
    ) -> Result<(), DpfError> {
        bmc_credentials::validate_per_device_secret_name(secret_name)?;
        self.register_dpu_device_internal(
            info,
            astra_provisioning_inputs,
            Some(secret_name.to_string()),
        )
        .await
    }

    async fn register_dpu_device_internal(
        &self,
        info: DpuDeviceInfo,
        astra_provisioning_inputs: Option<(&ExpectedMachine, AstraRoutePrefixes)>,
        credential_secret_name: Option<String>,
    ) -> Result<(), DpfError> {
        let cr_name = dpu_device_cr_name(&info.device_id);
        let expected_machine = astra_provisioning_inputs.map(|(machine, _)| machine);
        let astra_underlay_inputs = astra_provisioning_inputs.map(|(machine, prefixes)| {
            let nics = machine
                .data
                .interfaces
                .iter()
                .filter(|nic| nic.nic_type.as_deref() == Some("CX9"))
                .collect::<Vec<_>>();
            (nics, prefixes)
        });

        // Values are supplied only on creation. In particular, do not require
        // complete Astra NIC declarations when this is an idempotent retry for
        // an existing DPUDevice.
        if let Some(existing) =
            DpuDeviceRepository::get(&*self.repo, &cr_name, &self.namespace).await?
        {
            bmc_credentials::check_registration_credential(
                &existing,
                credential_secret_name.as_deref(),
            )?;
            if existing.metadata.deletion_timestamp.is_some() {
                return Err(DpfError::InvalidState(format!(
                    "DPUDevice {cr_name} is being deleted (has deletionTimestamp); \
                     cannot re-register until the old resource is fully removed"
                )));
            }
            if existing.spec.values.is_none()
                && let Some((astra_nics, route_prefixes)) = astra_underlay_inputs.as_ref()
            {
                let values = astra_underlay_configuration(&cr_name, astra_nics, *route_prefixes)?;
                DpuDeviceRepository::patch(
                    &*self.repo,
                    &cr_name,
                    &self.namespace,
                    json!({ "spec": { "values": values } }),
                )
                .await?;
                tracing::info!(device_name = %cr_name, "Backfilled Astra DPU device values");
                return Ok(());
            }
            tracing::debug!(device_name = %cr_name, "DPU device already exists");
            return Ok(());
        }

        if credential_secret_name.is_none()
            && !self.shared_bmc_password_ready.load(Ordering::Acquire)
        {
            return Err(DpfError::BmcPasswordSourceUnavailable(
                "cannot register a DPUDevice until the shared BMC credential has been accepted and published"
                    .to_string(),
            ));
        }

        // Build Astra values from the declared MAC addresses and fixed underlay IPs.
        let mut values = match astra_underlay_inputs {
            Some((astra_nics, route_prefixes)) => Some(astra_underlay_configuration(
                &cr_name,
                &astra_nics,
                route_prefixes,
            )?),
            None => None,
        };
        let server_name = expected_machine.and_then(|machine| machine.data.server_name.as_deref());
        if values.is_some() || server_name.is_some() {
            values.get_or_insert_with(BTreeMap::new).insert(
                "server_name".to_string(),
                json!(server_name.unwrap_or_default()),
            );
        }

        tracing::info!(device_name = %cr_name, "Registering DPU device");

        let serial_number = info.serial_number.clone();
        let device = DPUDevice {
            metadata: ObjectMeta {
                name: Some(cr_name.clone()),
                namespace: Some(self.namespace.clone()),
                labels: {
                    let labels = self.labeler.device_labels(&info);
                    if labels.is_empty() {
                        None
                    } else {
                        Some(labels)
                    }
                },
                ..Default::default()
            },
            spec: DpuDeviceSpec {
                bmc_ip: Some(info.dpu_bmc_ip.to_string()),
                bmc_port: Some(443),
                number_of_p_fs: Some(1),
                opn: None,
                pf0_name: None,
                psid: None,
                serial_number: info.serial_number,
                bmc_credential_secret_name: credential_secret_name.clone(),
                // DPF propagates spec.cluster.nodeLabels to the remote Node; metadata labels alone
                // cannot satisfy the chain selector's DPU identity requirement.
                cluster: Some(DpuDeviceCluster {
                    node_annotations: None,
                    node_labels: Some(BTreeMap::from([(
                        DPU_MACHINE_ID_LABEL.to_owned(),
                        info.dpu_machine_id.clone(),
                    )])),
                }),
                nic_device_count: None,
                values,
                // NICo owns BMC initialization and decommissioning. Resetting
                // again here can discard NICo-managed network and credential
                // state and trip the BMC authentication lockout protection.
                bmc_factory_reset_policy: Some(DpuDeviceBmcFactoryResetPolicy::Never),
            },
            status: None,
        };

        match DpuDeviceRepository::create(&*self.repo, &device).await {
            Ok(_) => {
                tracing::info!(device_name = %cr_name, "Created DPU device");
                Ok(())
            }
            Err(DpfError::KubeError(kube::Error::Api(ref err)))
                if err.is_already_exists() || err.is_conflict() =>
            {
                let existing =
                    DpuDeviceRepository::get(&*self.repo, &cr_name, &self.namespace).await?;
                if let Some(existing) = &existing {
                    bmc_credentials::check_registration_credential(
                        existing,
                        credential_secret_name.as_deref(),
                    )?;
                } else if credential_secret_name.is_some() {
                    return Err(DpfError::not_found("DPUDevice", &cr_name));
                }
                if existing
                    .as_ref()
                    .is_some_and(|d| d.metadata.deletion_timestamp.is_some())
                {
                    return Err(DpfError::InvalidState(format!(
                        "DPUDevice {cr_name} is being deleted (has deletionTimestamp); \
                         cannot re-register until the old resource is fully removed"
                    )));
                }
                tracing::debug!(device_name = %cr_name, "DPU device already exists (concurrent create)");
                Ok(())
            }
            // The admission webhook rejects a duplicate `spec.serialNumber` across
            // *any* DPUDevice name, not just `cr_name`. That only happens when some
            // other DPUDevice already claims this serial under a different name
            // (e.g. created outside NICo's own registration path), which the
            // `is_already_exists`/`is_conflict` arm above cannot catch since the
            // name it checks for is free. Surface which CR is colliding instead of
            // the opaque webhook error, so this is diagnosable without a live DB/CR
            // dump. Match on the duplicate *reason* too: other `spec.serialNumber`
            // causes (e.g. FieldValueInvalid for an empty serial) are not
            // collisions and must keep their original error.
            Err(DpfError::KubeError(kube::Error::Api(ref err)))
                if err.is_invalid()
                    && err.details.as_ref().is_some_and(|details| {
                        details.causes.iter().any(|cause| {
                            cause.field == "spec.serialNumber"
                                && cause.reason == "FieldValueDuplicate"
                        })
                    }) =>
            {
                // The lookup only enriches the diagnosis; if it fails (or
                // misses the ten-second management deadline), keep the
                // original admission rejection rather than replacing it with a
                // lookup error that hides why registration failed.
                let colliding_name = match bounded_management_request(
                    "list DPUDevices",
                    DpuDeviceRepository::list(&*self.repo, &self.namespace),
                )
                .await
                {
                    Ok(devices) => devices
                        .into_iter()
                        .find(|d| d.spec.serial_number == serial_number)
                        .and_then(|d| d.metadata.name),
                    Err(list_err) => {
                        tracing::warn!(
                            error = %list_err,
                            device_name = %cr_name,
                            "duplicate-serial diagnosis failed to list DPUDevices; \
                             returning the admission webhook error"
                        );
                        return Err(DpfError::KubeError(kube::Error::Api(err.clone())));
                    }
                };
                Err(DpfError::InvalidState(format!(
                    "DPUDevice {cr_name} could not be created: serial number \
                     {serial_number} is already claimed by DPUDevice {}; remove or \
                     reconcile that resource before retrying",
                    colliding_name.as_deref().unwrap_or("<not found via list>"),
                )))
            }
            Err(e) => Err(e),
        }
    }

    /// Delete a DPU device. `dpu_device_name` is the raw device ID (without
    /// the `device-` CR prefix); the SDK applies the prefix internally.
    pub async fn delete_dpu_device(&self, dpu_device_name: &str) -> Result<(), DpfError> {
        let cr_name = dpu_device_cr_name(dpu_device_name);
        DpuDeviceRepository::delete(&*self.repo, &cr_name, &self.namespace).await
    }
}

/// Build one array entry per declared Astra interface, including ports without an IP.
fn astra_underlay_configuration(
    device_name: &str,
    astra_nics: &[&ExpectedInterface],
    route_prefixes: AstraRoutePrefixes,
) -> Result<BTreeMap<String, serde_json::Value>, DpfError> {
    let mut seen_ips = BTreeMap::new();
    let mut seen_macs = BTreeSet::new();
    let mut dpu_device_underlay_rows = Vec::with_capacity(astra_nics.len());
    for (index, nic) in astra_nics.iter().enumerate() {
        nic.validate_identity().map_err(|message| {
            DpfError::ConfigError(format!("Astra underlay NIC {index}: {message}"))
        })?;
        if let Some(mac) = nic.mac_address
            && !seen_macs.insert(mac)
        {
            return Err(DpfError::ConfigError(
                "Astra underlay MACs must be unique".to_string(),
            ));
        }

        // The four Cerebro lanes in a group share their bridge's IP and routes.
        let cerebro_group = nic
            .physical_ifname
            .as_deref()
            .and_then(|name| name.rsplit_once("-L"))
            .filter(|(group, lane)| !group.is_empty() && matches!(*lane, "1" | "2" | "3" | "4"))
            .map(|(group, _)| group);
        let (ip, gateway, rail_route, sw_plane_route) = match nic.fixed_ip {
            Some(IpAddr::V4(ip)) => {
                if let Some(previous_group) = seen_ips.insert(ip, cerebro_group)
                    && (cerebro_group.is_none() || previous_group != cerebro_group)
                {
                    return Err(DpfError::ConfigError(
                        "Astra underlay IPs must be unique across bridge groups".to_string(),
                    ));
                }
                let rail_network =
                    underlay_route_network(ip, route_prefixes.rail_route_prefix_len)?;
                let sw_plane_network =
                    underlay_route_network(ip, route_prefixes.software_plane_route_prefix_len)?;
                (
                    format!("{ip}/31"),
                    Ipv4Addr::from(u32::from(ip) ^ 1).to_string(),
                    format!("{rail_network}/{}", route_prefixes.rail_route_prefix_len),
                    format!(
                        "{sw_plane_network}/{}",
                        route_prefixes.software_plane_route_prefix_len
                    ),
                )
            }
            Some(IpAddr::V6(ip)) => {
                return Err(DpfError::ConfigError(format!(
                    "Astra underlay NIC {index} has unsupported IPv6 address {ip}; expected IPv4"
                )));
            }
            None => (String::new(), String::new(), String::new(), String::new()),
        };
        dpu_device_underlay_rows.push(json!({
            "cerebro_ifname": nic.physical_ifname.as_deref().unwrap_or_default(),
            "mac_address": nic.mac_address.map(|mac| mac.to_string()).unwrap_or_default(),
            "ip": ip,
            "rail_route": rail_route,
            "sw_plane_route": sw_plane_route,
            "logical_ifname": nic.logical_ifname.as_deref().unwrap_or_default(),
            "gateway": gateway,
        }));
    }
    tracing::info!(
        device_name,
        underlay_interface_count = dpu_device_underlay_rows.len(),
        rail_route_prefix_len = route_prefixes.rail_route_prefix_len,
        software_plane_route_prefix_len = route_prefixes.software_plane_route_prefix_len,
        "Set up Astra DPUDevice underlay values"
    );
    Ok(BTreeMap::from([(
        "dpu_device_underlay_rows".to_string(),
        json!(dpu_device_underlay_rows),
    )]))
}

/// Calculate an IPv4 route network. SDK callers pass raw prefix lengths, so validate before shifting.
fn underlay_route_network(ip: Ipv4Addr, prefix_len: u8) -> Result<Ipv4Addr, DpfError> {
    if u32::from(prefix_len) >= Ipv4Addr::BITS {
        return Err(DpfError::ConfigError(format!(
            "Astra underlay route prefix length must be less than {}, got {prefix_len}",
            Ipv4Addr::BITS
        )));
    }
    let host_bits = Ipv4Addr::BITS - u32::from(prefix_len);
    // A /0 route has an all-zero mask.
    Ok(Ipv4Addr::from(
        u32::from(ip) & u32::MAX.checked_shl(host_bits).unwrap_or(0),
    ))
}

impl<R: DpuNodeRepository, L: ResourceLabeler> DpfSdk<R, L> {
    /// Register a new DPU node (host with DPUs).
    ///
    /// This operation is idempotent - if the node already exists, it will be
    /// updated with the new configuration. This is important for multi-DPU setups
    /// where multiple concurrent state machine invocations may call this method.
    pub async fn register_dpu_node(&self, info: DpuNodeInfo) -> Result<(), DpfError> {
        let node_name = dpu_node_cr_name(&info.node_id);

        let node = DPUNode {
            metadata: ObjectMeta {
                name: Some(node_name.clone()),
                namespace: Some(self.namespace.clone()),
                labels: {
                    let mut labels = self
                        .labeler
                        .node_labels_for_deployment_type(info.deployment_type)?;
                    labels.extend(self.labeler.node_context_labels(&info));
                    if labels.is_empty() {
                        None
                    } else {
                        Some(labels)
                    }
                },
                ..Default::default()
            },
            spec: DpuNodeSpec {
                dpus: Some(
                    info.device_ids
                        .into_iter()
                        .map(|id| DpuNodeDpus {
                            name: dpu_device_cr_name(&id),
                        })
                        .collect(),
                ),
                node_dms_address: None,
                node_reboot_method: Some(DpuNodeNodeRebootMethod {
                    external: Some(DpuNodeNodeRebootMethodExternal {}),
                    g_noi: None,
                    host_agent: None,
                    script: None,
                    none: None,
                }),
            },
            status: None,
        };

        match DpuNodeRepository::create(&*self.repo, &node).await {
            Ok(_) => {
                tracing::info!(node = %node_name, "Created DPU node");
                Ok(())
            }
            Err(DpfError::KubeError(kube::Error::Api(ref err)))
                if err.is_already_exists() || err.is_conflict() =>
            {
                let existing =
                    DpuNodeRepository::get(&*self.repo, &node_name, &self.namespace).await?;
                if existing
                    .as_ref()
                    .is_some_and(|n| n.metadata.deletion_timestamp.is_some())
                {
                    return Err(DpfError::InvalidState(format!(
                        "DPUNode {node_name} is being deleted (has deletionTimestamp); \
                         cannot re-register until the old resource is fully removed"
                    )));
                }
                tracing::debug!(node = %node_name, "DPU node already exists (concurrent create)");
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// `verify_node_labels` checks the node's labels against
    /// `node_labels_for_deployment_type` for the requested deployment.
    ///
    /// Returns `false` if a required label is missing or differs. Additional
    /// labels are ignored. Returns `true` when the node does not exist;
    /// `DPUDevice` resources are not checked. Repository and labeler errors
    /// are returned.
    pub async fn verify_node_labels(
        &self,
        node_name: &str,
        deployment_type: DpuDeploymentType,
    ) -> Result<bool, DpfError> {
        let node = DpuNodeRepository::get(&*self.repo, node_name, &self.namespace).await?;

        let Some(node) = node else {
            return Ok(true);
        };

        let required_labels = self
            .labeler
            .node_labels_for_deployment_type(deployment_type)?;
        let node_labels = node.metadata.labels.as_ref();

        for (key, required_value) in &required_labels {
            let actual_value = node_labels.and_then(|labels| labels.get(key));
            if actual_value != Some(required_value) {
                tracing::debug!(
                    node = %node_name,
                    ?deployment_type,
                    label = %key,
                    expected = %required_value,
                    actual = ?actual_value,
                    "DPUNode label does not match deployment selector"
                );
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Moves one DPUNode from its source DPUDeployment selector to its target
    /// selector.
    ///
    /// Labels shared by both deployments and labels outside either selector
    /// are preserved. The transfer uses the DPUNode's `resourceVersion`, so a
    /// concurrent update returns a Kubernetes conflict instead of being
    /// overwritten. Repeating a completed transfer does nothing. A DPUNode that
    /// matches neither selector is rejected rather than assigned to the target
    /// deployment.
    pub async fn transfer_dpu_node_deployment_labels(
        &self,
        node_name: &str,
        source_deployment_type: DpuDeploymentType,
        target_deployment_type: DpuDeploymentType,
    ) -> Result<(), DpfError> {
        let node = DpuNodeRepository::get(&*self.repo, node_name, &self.namespace)
            .await?
            .ok_or_else(|| DpfError::not_found("DPUNode", node_name))?;
        let source_labels = self
            .labeler
            .node_labels_for_deployment_type(source_deployment_type)?;
        let target_labels = self
            .labeler
            .node_labels_for_deployment_type(target_deployment_type)?;
        if source_labels.is_empty() || target_labels.is_empty() || source_labels == target_labels {
            return Err(DpfError::ConfigError(format!(
                "deployment label transfer requires distinct, nonempty selectors for \
                 {source_deployment_type:?} and {target_deployment_type:?}"
            )));
        }
        let current_labels = node.metadata.labels.unwrap_or_default();
        let matches_selector = |selector: &BTreeMap<String, String>| {
            selector
                .iter()
                .all(|(key, value)| current_labels.get(key) == Some(value))
        };
        let matches_source = matches_selector(&source_labels);
        let matches_target = matches_selector(&target_labels);
        if !matches_source && !matches_target {
            return Err(DpfError::InvalidState(format!(
                "DPUNode {node_name} labels match neither the {source_deployment_type:?} nor the \
                 {target_deployment_type:?} deployment selector"
            )));
        }

        let has_source_only_label = source_labels
            .keys()
            .any(|key| !target_labels.contains_key(key) && current_labels.contains_key(key));
        let target_selector_differs = target_labels
            .iter()
            .any(|(key, value)| current_labels.get(key) != Some(value));
        if !has_source_only_label && !target_selector_differs {
            return Ok(());
        }

        let resource_version = node.metadata.resource_version.ok_or_else(|| {
            DpfError::InvalidState(format!(
                "DPUNode {node_name} has no resourceVersion for deployment label transfer"
            ))
        })?;
        let mut label_changes: serde_json::Map<String, serde_json::Value> = source_labels
            .keys()
            .filter(|key| !target_labels.contains_key(*key))
            .map(|key| (key.clone(), serde_json::Value::Null))
            .collect();
        label_changes.extend(
            target_labels
                .into_iter()
                .map(|(key, value)| (key, serde_json::Value::String(value))),
        );

        // The transfer must not leave the DPUNode matching both deployment
        // selectors. One merge patch makes the removal and addition atomic,
        // while `resourceVersion` prevents this read from overwriting a
        // concurrent DPUNode update.
        let patch = json!({
            "metadata": {
                "resourceVersion": resource_version,
                "labels": label_changes,
            }
        });
        DpuNodeRepository::patch(&*self.repo, node_name, &self.namespace, patch).await
    }

    /// Adds or replaces labels on an existing DPUNode; other labels are preserved.
    /// A missing DPUNode returns a not-found error.
    pub async fn merge_dpu_node_labels(
        &self,
        node_name: &str,
        labels: BTreeMap<String, String>,
    ) -> Result<(), DpfError> {
        let patch = json!({ "metadata": { "labels": labels } });
        DpuNodeRepository::patch(&*self.repo, node_name, &self.namespace, patch).await
    }

    /// Check if reboot is required for a DPU node.
    pub async fn is_reboot_required(&self, node_name: &str) -> Result<bool, DpfError> {
        let node = DpuNodeRepository::get(&*self.repo, node_name, &self.namespace).await?;

        let Some(node) = node else {
            return Err(DpfError::not_found("DPUNode", node_name));
        };

        let Some(annotations) = node.metadata.annotations else {
            return Ok(false);
        };

        Ok(annotations.contains_key(RESTART_ANNOTATION))
    }

    /// Clear the reboot required annotation.
    pub async fn reboot_complete(&self, node_name: &str) -> Result<(), DpfError> {
        let patch = json!({
            "metadata": {
                "annotations": {
                    RESTART_ANNOTATION: null
                }
            }
        });
        DpuNodeRepository::patch(&*self.repo, node_name, &self.namespace, patch).await
    }

    /// Delete a DPU node and associated resources.
    pub async fn delete_dpu_node(&self, node_name: &str) -> Result<(), DpfError> {
        let patch = self.node_label_removal_patch();
        if let Err(e) =
            DpuNodeRepository::patch(&*self.repo, node_name, &self.namespace, patch).await
        {
            tracing::warn!(node_name, error = %e, "Failed to remove label from DPU node");
        }

        DpuNodeRepository::delete(&*self.repo, node_name, &self.namespace).await
    }
}

impl DpuPhaseObservation {
    fn from_dpu(dpu: DPU, cr_name: &str) -> Result<Self, DpfError> {
        // Kubernetes keeps the CR while DPF's finalizer cleans up, so
        // `status.phase` can still be `Ready` or `Error` after deletion starts.
        // Report `Deleting` so callers wait for removal instead of acting on
        // that stale status.
        if dpu.metadata.deletion_timestamp.is_some() {
            return Ok(Self {
                phase: DpuPhase::Deleting,
                latest_condition: None,
                failure: None,
            });
        }
        let Some(status) = dpu.status else {
            return Err(DpfError::InvalidState(format!(
                "DPU {cr_name} has no status"
            )));
        };
        let phase = status
            .phase
            .clone()
            .ok_or_else(|| DpfError::InvalidState(format!("DPU {cr_name} has no status phase")))?;
        let phase = DpuPhase::from(phase);
        let latest_condition = latest_condition(&status);
        let failure = (phase == DpuPhase::Error).then(|| DpuFailureObservation {
            name: dpu.metadata.name,
            namespace: dpu.metadata.namespace,
            uid: dpu.metadata.uid,
            resource_version: dpu.metadata.resource_version,
            generation: dpu.metadata.generation,
            deployment: dpu
                .metadata
                .labels
                .and_then(|mut labels| labels.remove(DPU_OWNED_BY_DEPLOYMENT_LABEL)),
            dpu_node_name: dpu.spec.dpu_node_name,
            dpu_device_name: dpu.spec.dpu_device_name,
            dpu_flavor: dpu.spec.dpu_flavor,
            bfb: dpu.spec.bfb,
            blue_field_software: dpu.spec.blue_field_software,
            status,
        });
        Ok(Self {
            phase,
            latest_condition,
            failure,
        })
    }
}

impl<R: DpuRepository, L> DpfSdk<R, L> {
    /// Read only the phase from [`Self::get_dpu_phase_observation`].
    pub async fn get_dpu_phase(
        &self,
        dpu_device_name: &str,
        node_name: &str,
    ) -> Result<DpuPhase, DpfError> {
        self.get_dpu_phase_observation(dpu_device_name, node_name)
            .await
            .map(|observation| observation.phase)
    }

    /// `get_dpu_phase_observation` reads a DPU phase and terminal failure
    /// details from the same CR in the SDK namespace.
    ///
    /// `device_id` is the device identifier without the `device-` prefix.
    /// `node_name` accepts a node ID or DPUNode CR name; one leading `node-`
    /// prefix is stripped before constructing the DPU CR name. For example,
    /// `("001", "node-host-001")` reads `node-host-001-device-001`.
    ///
    /// A deletion timestamp returns `Deleting` without failure details, even
    /// when status is absent or still reports `Error`. Otherwise, only `Error`
    /// includes failure details. A missing CR returns `NotFound`, and
    /// a CR without a deletion timestamp requires both status and its phase,
    /// otherwise it returns `InvalidState`.
    /// Resource read errors are propagated; deployment ownership is not checked.
    pub async fn get_dpu_phase_observation(
        &self,
        device_id: &str,
        node_name: &str,
    ) -> Result<DpuPhaseObservation, DpfError> {
        let dpf_id = node_id_from_dpu_node_cr_name(node_name);
        let cr_name = dpu_cr_name(device_id, dpf_id);
        let dpu = DpuRepository::get(&*self.repo, &cr_name, &self.namespace).await?;

        let Some(dpu) = dpu else {
            return Err(DpfError::not_found("DPU", cr_name));
        };

        DpuPhaseObservation::from_dpu(dpu, &cr_name)
    }

    /// Reprovision a DPU by deleting the DPU CR.
    ///
    /// In the DPUDeployment (M4) model the operator creates DPU from DPUDevice; deleting the DPU
    /// CR causes the operator to remove it and create a new DPU (same name) that waits on node
    /// effect. The DPUDevice CR is left in place. A missing DPU CR means deletion is already
    /// complete. Treating that as success keeps retries safe when an earlier attempt deleted the
    /// DPU but did not persist its next state, and when a DPUSet deletes it during label transfer.
    pub async fn reprovision_dpu(
        &self,
        dpu_device_name: &str,
        node_name: &str,
    ) -> Result<(), DpfError> {
        let dpf_id = node_id_from_dpu_node_cr_name(node_name);
        let cr_name = dpu_cr_name(dpu_device_name, dpf_id);
        match DpuRepository::delete(&*self.repo, &cr_name, &self.namespace).await {
            Ok(()) => Ok(()),
            Err(error) if error.is_not_found() => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl<R: DpuRepository + DpuDeploymentRepository, L: ResourceLabeler> DpfSdk<R, L> {
    /// Read only the phases from
    /// [`Self::get_dpu_phase_observations_for_deployment_type`].
    pub async fn get_dpu_phases_for_deployment_type(
        &self,
        dpu_device_names: &[String],
        node_name: &str,
        deployment_type: DpuDeploymentType,
    ) -> Result<Option<BTreeMap<String, DpuPhase>>, DpfError> {
        let observations = self
            .get_dpu_phase_observations_for_deployment_type(
                dpu_device_names,
                node_name,
                deployment_type,
            )
            .await?;
        Ok(observations.map(|observations| {
            observations
                .into_iter()
                .map(|(name, observation)| (name, observation.phase))
                .collect()
        }))
    }

    /// `get_dpu_phase_observations_for_deployment_type` reads phases and terminal
    /// failure details only when one deployment owns every requested DPU.
    ///
    /// `device_ids` contains distinct device identifiers without the `device-`
    /// prefix. `node_name` accepts a node ID or DPUNode CR name; one leading
    /// `node-` prefix is stripped before constructing DPU CR names. Returned
    /// map keys are the input device IDs, ordered lexicographically.
    ///
    /// Each DPU is read by name in the SDK namespace. Its phase and diagnostics
    /// come from that same read.
    /// A DPU that is not `Ready` may not report its installed BFB yet, so
    /// ownership is sufficient until that phase. A `Ready` DPU must also match
    /// the flavor and provisioning source declared by the deployment.
    ///
    /// `None` means the deployment has not reported `DPUSetsReconciled=True`
    /// for its current generation, or a requested DPU is missing, is being
    /// deleted, belongs to another deployment, or has no status or phase. Duplicate
    /// device IDs also return `None`. No partial map is returned, including
    /// when an observed DPU reports `Error`. Empty input returns an empty map
    /// after deployment checks, without reading any DPUs.
    ///
    /// Returns `DpfError::InvalidState` if the deployment uses a
    /// `DPUFlavorTemplate` or a `Ready` DPU's configuration differs or cannot
    /// be compared. Errors from deployment lookup and resource reads are
    /// propagated.
    pub async fn get_dpu_phase_observations_for_deployment_type(
        &self,
        device_ids: &[String],
        node_name: &str,
        deployment_type: DpuDeploymentType,
    ) -> Result<Option<BTreeMap<String, DpuPhaseObservation>>, DpfError> {
        let (deployment_name, deployment) = self.deployment_for_type(deployment_type).await?;
        if !dpu_deployment_is_ready(&deployment) {
            return Ok(None);
        }
        if deployment.spec.dpus.flavor.is_none() {
            return Err(DpfError::InvalidState(format!(
                "DPUDeployment {deployment_name} uses a DPUFlavorTemplate, which cannot be \
                 compared with DPU.spec.dpuFlavor"
            )));
        }

        let expected_owner = dpu_deployment_owner_label_value(&self.namespace, &deployment_name);
        let dpf_id = node_id_from_dpu_node_cr_name(node_name);
        let mut observations = BTreeMap::new();

        for device_id in device_ids {
            if observations.contains_key(device_id) {
                return Ok(None);
            }
            let cr_name = dpu_cr_name(device_id, dpf_id);
            let Some(dpu) = DpuRepository::get(&*self.repo, &cr_name, &self.namespace).await?
            else {
                return Ok(None);
            };
            let has_expected_owner = dpu
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(DPU_OWNED_BY_DEPLOYMENT_LABEL))
                == Some(&expected_owner);
            if !has_expected_owner || dpu.metadata.deletion_timestamp.is_some() {
                return Ok(None);
            }

            let Some(status) = dpu.status.as_ref() else {
                return Ok(None);
            };
            let Some(phase) = status.phase.clone() else {
                return Ok(None);
            };
            let phase = DpuPhase::from(phase);
            if phase == DpuPhase::Ready {
                match dpu_comparison(&self.namespace, &dpu, &deployment) {
                    DpuComparison::Match => {}
                    DpuComparison::Mismatch(mismatch) => {
                        return Err(DpfError::InvalidState(format!(
                            "Ready DPU {} does not match DPUDeployment {deployment_name}; {mismatch}",
                            mismatch.dpu_cr_name,
                        )));
                    }
                    DpuComparison::Inconclusive => {
                        return Err(DpfError::InvalidState(format!(
                            "DPU {cr_name} cannot be compared with DPUDeployment {deployment_name}"
                        )));
                    }
                }
            }
            observations.insert(
                device_id.clone(),
                DpuPhaseObservation::from_dpu(dpu, &cr_name)?,
            );
        }

        Ok(Some(observations))
    }

    /// Delete source deployment DPU CRs without deleting target replacements.
    ///
    /// Each delete carries the observed DPU UID as a Kubernetes precondition.
    /// If a source DPU disappears and a target DPU reuses its deterministic name,
    /// a retry preserves the replacement. A DPU owned by any deployment other
    /// than the declared source or target is rejected.
    pub async fn delete_source_dpus_for_deployment_migration(
        &self,
        dpu_device_names: &[String],
        node_name: &str,
        source_deployment_type: DpuDeploymentType,
        target_deployment_type: DpuDeploymentType,
    ) -> Result<(), DpfError> {
        let (source_deployment_name, _) = self.deployment_for_type(source_deployment_type).await?;
        let (target_deployment_name, _) = self.deployment_for_type(target_deployment_type).await?;
        let source_owner =
            dpu_deployment_owner_label_value(&self.namespace, &source_deployment_name);
        let target_owner =
            dpu_deployment_owner_label_value(&self.namespace, &target_deployment_name);
        let dpf_id = node_id_from_dpu_node_cr_name(node_name);

        for dpu_device_name in dpu_device_names {
            let cr_name = dpu_cr_name(dpu_device_name, dpf_id);
            let Some(dpu) = DpuRepository::get(&*self.repo, &cr_name, &self.namespace).await?
            else {
                continue;
            };
            let owner = dpu
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(DPU_OWNED_BY_DEPLOYMENT_LABEL));
            if owner == Some(&target_owner) {
                continue;
            }
            if owner != Some(&source_owner) {
                return Err(DpfError::InvalidState(format!(
                    "DPU {cr_name} is owned by neither DPUDeployment \
                     {source_deployment_name} nor {target_deployment_name}"
                )));
            }
            let uid = dpu.metadata.uid.as_deref().ok_or_else(|| {
                DpfError::InvalidState(format!(
                    "DPU {cr_name} has no UID for deployment migration deletion"
                ))
            })?;
            match DpuRepository::delete_if_uid(&*self.repo, &cr_name, &self.namespace, uid).await {
                Ok(()) => {}
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }

    /// Find the one live DPUDeployment whose DPUSet selects a deployment type.
    async fn deployment_for_type(
        &self,
        deployment_type: DpuDeploymentType,
    ) -> Result<(String, DPUDeployment), DpfError> {
        let required_labels = self
            .labeler
            .node_labels_for_deployment_type(deployment_type)?;
        if required_labels.is_empty() {
            return Err(DpfError::ConfigError(format!(
                "DPUDeployment selector for {deployment_type:?} is empty"
            )));
        }

        let deployments = DpuDeploymentRepository::list(&*self.repo, &self.namespace).await?;
        let mut matching_deployments = deployments.into_iter().filter(|deployment| {
            deployment.metadata.deletion_timestamp.is_none()
                && dpu_deployment_selects_labels(deployment, &required_labels)
        });
        let deployment = matching_deployments.next().ok_or_else(|| {
            DpfError::InvalidState(format!(
                "no DPUDeployment selects {deployment_type:?} DPU nodes"
            ))
        })?;
        if matching_deployments.next().is_some() {
            return Err(DpfError::InvalidState(format!(
                "multiple DPUDeployments select {deployment_type:?} DPU nodes"
            )));
        }
        let deployment_name = deployment.metadata.name.clone().ok_or_else(|| {
            DpfError::InvalidState(format!(
                "DPUDeployment selecting {deployment_type:?} DPU nodes has no name"
            ))
        })?;

        Ok((deployment_name, deployment))
    }
}

/// Name of the singleton DPFOperatorConfig, as created by helm-prereqs and by the
/// manual install in `docs/manuals/dpf.md`.
const DPF_OPERATOR_CONFIG_NAME: &str = "dpfoperatorconfig";

impl<R: DpuDeploymentRepository + DpuRepository + DpfOperatorConfigRepository, L> DpfSdk<R, L> {
    /// Whether the DPF operator reports `Ready=True` at its current generation.
    ///
    /// Fails closed: absent, unreconciled, or condition-less all read as not
    /// ready, so callers that gate disruptive work skip rather than guess.
    async fn dpf_operator_config_is_ready(&self) -> Result<bool, DpfError> {
        let config = DpfOperatorConfigRepository::get(
            &*self.repo,
            DPF_OPERATOR_CONFIG_NAME,
            &self.namespace,
        )
        .await?;

        let Some(config) = config else {
            tracing::info!(
                name = DPF_OPERATOR_CONFIG_NAME,
                namespace = %self.namespace,
                "DPFOperatorConfig not found; treating DPF as not ready"
            );
            return Ok(false);
        };

        let ready = config
            .status
            .as_ref()
            .and_then(|status| status.conditions.as_ref())
            .and_then(|conditions| conditions.iter().find(|c| c.type_ == "Ready"))
            .is_some_and(|condition| {
                condition.status == "True"
                    && observed_generation_is_current(
                        condition.observed_generation,
                        config.metadata.generation,
                    )
            });

        if !ready {
            tracing::info!(
                name = DPF_OPERATOR_CONFIG_NAME,
                namespace = %self.namespace,
                "DPFOperatorConfig is not Ready; treating DPF as not ready"
            );
        }
        Ok(ready)
    }

    /// Find DPUs whose installed BFB, BlueFieldSoftware, or `spec.dpuFlavor` no
    /// longer matches the values declared on the DPUDeployment that owns them.
    ///
    /// Each DPU is expected to carry the
    /// `svc.dpu.nvidia.com/owned-by-dpudeployment` label (set by the DPF
    /// operator) whose value is `<namespace>_<deployment_name>`. We use that
    /// label to look up the owning DPUDeployment and read `spec.dpus.flavor`
    /// plus whichever provisioning source it declares — `spec.dpus.bfb` (BFB CR
    /// name) or `spec.dpus.blueFieldSoftware` (BlueFieldSoftware CR name) — for
    /// the comparison.
    ///
    /// Reading from the deployment — rather than from carbide config —
    /// keeps the comparison correct when multiple DPUDeployments coexist,
    /// each pinning their DPUs to a different image or flavor.
    ///
    /// The DPF operator stores the downloaded BFB on disk as
    /// `/bfb/<namespace>-<bfb_cr_name>.bfb` and reflects that path in
    /// `DPU.status.bfbFile`, so the expected filename is just
    /// `<namespace>-<spec.dpus.bfb>.bfb`. BlueFieldSoftware has no equivalent
    /// installed-version field in `DPU.status`, so it is compared against
    /// `DPU.spec.blueFieldSoftware`.
    ///
    /// DPUs are skipped (not flagged) when:
    /// - the owned-by label is missing or points to an unknown deployment,
    /// - the owning DPUDeployment is not currently reconciled
    ///   (`DPUSetsReconciled=True` with matching `observedGeneration`), or
    /// - the owning DPUDeployment declares neither or both provisioning
    ///   sources, which the DPU CRD forbids,
    ///
    /// to avoid acting on a partially-reconciled or mislabeled cluster.
    ///
    /// `dpu_label_selector` is forwarded to `DpuRepository::list` — pass the
    /// caller's controlled-device selector to limit the scan to its own DPUs.
    pub async fn find_outdated_dpus_dpf(
        &self,
        dpu_label_selector: Option<&str>,
    ) -> Result<Vec<DpuMismatch>, DpfError> {
        // A DPF upgrade republishes the CRs this scan reads, so mid-upgrade a DPU
        // can look outdated against a deployment that is still settling. Report
        // nothing until the operator says it is Ready, so an upgrade never
        // triggers reprovisioning on its own.
        if !self.dpf_operator_config_is_ready().await? {
            return Ok(vec![]);
        }

        let deployments = DpuDeploymentRepository::list(&*self.repo, &self.namespace).await?;
        let ready_deployments: HashMap<String, &DPUDeployment> = deployments
            .iter()
            .filter(|d| dpu_deployment_is_ready(d))
            .filter_map(|d| {
                let name = d.metadata.name.as_deref()?;
                Some((dpu_deployment_owner_label_value(&self.namespace, name), d))
            })
            .collect();

        if ready_deployments.is_empty() {
            tracing::debug!(
                namespace = %self.namespace,
                deployment_count = deployments.len(),
                "No DPUDeployment has DPUSetsReconciled=True with current observedGeneration; skipping DPF outdated scan"
            );
            return Ok(vec![]);
        }

        let dpus = DpuRepository::list(&*self.repo, &self.namespace, dpu_label_selector).await?;
        let mismatches = dpus
            .into_iter()
            .filter_map(|dpu| {
                let cr_name = dpu.metadata.name.clone()?;
                let owner_label = dpu
                    .metadata
                    .labels
                    .as_ref()
                    .and_then(|l| l.get(DPU_OWNED_BY_DEPLOYMENT_LABEL));
                let Some(owner_label) = owner_label else {
                    tracing::debug!(
                        dpu_name = %cr_name,
                        label = DPU_OWNED_BY_DEPLOYMENT_LABEL,
                        "DPU is missing label; skipping"
                    );
                    return None;
                };
                let Some(deployment) = ready_deployments.get(owner_label.as_str()) else {
                    tracing::debug!(
                        dpu_name = %cr_name,
                        owner = %owner_label,
                        "DPU's owning DPUDeployment is not ready or not found; skipping"
                    );
                    return None;
                };

                dpu_mismatch(&self.namespace, &dpu, deployment)
            })
            .collect();

        Ok(mismatches)
    }
}

/// Compare one DPU against the DPUDeployment that owns it.
///
/// Returns `None` when the DPU already matches the deployment (so a
/// reprovision would be pointless) and `Some` describing the drift when it does
/// not. Also returns `None` when the deployment is malformed, so a bad
/// deployment never triggers a fleet-wide reprovision.
///
/// Split out of [`DpfSdk::find_outdated_dpus_dpf`] so the comparison can be
/// exercised directly, without standing up repository mocks for a namespace
/// scan.
fn dpu_mismatch(namespace: &str, dpu: &DPU, deployment: &DPUDeployment) -> Option<DpuMismatch> {
    match dpu_comparison(namespace, dpu, deployment) {
        DpuComparison::Mismatch(mismatch) => Some(mismatch),
        DpuComparison::Match | DpuComparison::Inconclusive => None,
    }
}

/// The outcome of comparing one DPU against the DPUDeployment that owns it.
///
/// The third case is the point of this type: `Match` and `Inconclusive` are both
/// "no drift to report", but only one of them means the DPU is current. Callers
/// whose safe answer is to skip may treat them alike; callers that act on
/// "current" must not. Keeping them distinct in the return value is what stops a
/// future early return from silently reading as `Match`.
enum DpuComparison {
    /// The DPU matches everything its deployment declares.
    Match,
    /// The DPU differs from its deployment and needs reprovisioning.
    Mismatch(DpuMismatch),
    /// The pair could not be compared, so nothing is known either way.
    Inconclusive,
}

fn dpu_comparison(namespace: &str, dpu: &DPU, deployment: &DPUDeployment) -> DpuComparison {
    let Some(cr_name) = dpu.metadata.name.clone() else {
        return DpuComparison::Inconclusive;
    };
    // DPUFlavorTemplate is rendered into a per-DPU DPUFlavor by DPF, so the
    // template name cannot be compared with DPU.spec.dpuFlavor. Only ordinary
    // DPUFlavor deployments provide a flavor name that is meaningful here.
    let flavor_matches = deployment
        .spec
        .dpus
        .flavor
        .as_ref()
        .is_none_or(|expected_flavor| dpu.spec.dpu_flavor == *expected_flavor);

    // A DPUDeployment provisions from either a BFB or a BlueFieldSoftware CR;
    // the DPU CRD enforces that exactly one is set. BFB staleness is read from
    // `status.bfbFile`, the image actually installed. BlueFieldSoftware has no
    // installed-version field in status, so it is compared against `spec`
    // instead: the DPUSet strategy is OnDelete, so an existing DPU keeps the
    // spec it was created with, and a spec mismatch means it predates the
    // current deployment.
    let (target_source, current_source) = match (
        deployment.spec.dpus.bfb.as_deref(),
        deployment.spec.dpus.blue_field_software.as_deref(),
    ) {
        (Some(expected_bfb_cr_name), None) => {
            let expected_filename = format!("{namespace}-{expected_bfb_cr_name}.bfb");
            let current_basename = dpu
                .status
                .as_ref()
                .and_then(|s| s.bfb_file.as_deref())
                .map(bfb_file_basename);
            (expected_filename, current_basename)
        }
        (None, Some(expected_software)) => (
            expected_software.to_string(),
            dpu.spec.blue_field_software.as_deref(),
        ),
        // Neither or both set violates the DPU CRD's
        // `has(self.bfb) != has(self.blueFieldSoftware)` rule. Skip rather than
        // reprovision every DPU off a malformed deployment.
        _ => {
            tracing::warn!(
                dpu_name = %cr_name,
                "Owning DPUDeployment sets neither or both of bfb and blueFieldSoftware; skipping"
            );
            return DpuComparison::Inconclusive;
        }
    };

    if current_source == Some(target_source.as_str()) && flavor_matches {
        return DpuComparison::Match;
    }
    DpuComparison::Mismatch(DpuMismatch {
        dpu_cr_name: cr_name,
        dpu_labels: dpu.metadata.labels.clone().unwrap_or_default(),
        target_source,
        current_source: current_source.map(str::to_owned),
        target_flavor: deployment.spec.dpus.flavor.clone(),
        current_flavor: dpu.spec.dpu_flavor.clone(),
    })
}

/// Extract the trailing filename from a `DPU.status.bfbFile` path
/// (e.g. `/bfb/dpf-operator-system-bf-bundle-XXX.bfb` → `dpf-operator-system-bf-bundle-XXX.bfb`).
fn bfb_file_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Returns true when `metadata.generation` matches the
/// `DPUSetsReconciled` condition's `observedGeneration` and its status is `True`.
fn dpu_deployment_is_ready(d: &DPUDeployment) -> bool {
    let Some(generation) = d.metadata.generation else {
        return false;
    };
    let Some(status) = d.status.as_ref() else {
        return false;
    };
    let Some(conditions) = status.conditions.as_ref() else {
        return false;
    };
    let Some(cond) = conditions.iter().find(|c| c.type_ == "DPUSetsReconciled") else {
        return false;
    };
    cond.status == "True" && cond.observed_generation == Some(generation)
}

/// Returns true when one DPUSet in a deployment contains every required
/// DPUNode selector label.
fn dpu_deployment_selects_labels(
    deployment: &DPUDeployment,
    required_labels: &BTreeMap<String, String>,
) -> bool {
    deployment
        .spec
        .dpus
        .dpu_sets
        .as_ref()
        .is_some_and(|dpu_sets| {
            dpu_sets.iter().any(|dpu_set| {
                dpu_set
                    .dpu_node_selector
                    .as_ref()
                    .and_then(|selector| selector.match_labels.as_ref())
                    .is_some_and(|labels| {
                        required_labels
                            .iter()
                            .all(|(key, value)| labels.get(key) == Some(value))
                    })
            })
        })
}

/// True when a condition's `observedGeneration` matches the object's. Either
/// being absent means not ready: `metadata.generation` is set on submission, and
/// an absent `observedGeneration` means DPF has not reconciled the object yet.
fn observed_generation_is_current(observed: Option<i64>, generation: Option<i64>) -> bool {
    matches!((observed, generation), (Some(observed), Some(generation)) if observed == generation)
}

impl<R: DpuNodeMaintenanceRepository, L> DpfSdk<R, L> {
    /// Read the maintenance object for a DPUNode CR name. A missing object
    /// or literal `false` annotation is already released. DPF sets an absent
    /// annotation to `true` during reconciliation, so that object needs a release.
    /// Its UID and resource version must be present to authorize a patch.
    ///
    /// # Arguments
    /// * `node_name` - DPUNode CR name in the SDK namespace.
    pub async fn observe_maintenance_hold(
        &self,
        node_name: &str,
    ) -> Result<Option<DpfResourcePreconditions>, DpfError> {
        let name = format!("{node_name}-hold");
        let Some(hold) = bounded_management_request(
            "observe DPUNodeMaintenance hold",
            DpuNodeMaintenanceRepository::get(&*self.repo, &name, &self.namespace),
        )
        .await?
        else {
            return Ok(None);
        };
        if hold
            .metadata
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get(HOLD_ANNOTATION))
            .is_some_and(|value| value == "false")
        {
            return Ok(None);
        }
        let observed = DpfResourcePreconditions {
            uid: hold.metadata.uid.unwrap_or_default(),
            resource_version: hold.metadata.resource_version.unwrap_or_default(),
        };
        Self::validate_hold_revision(node_name, &observed)?;
        Ok(Some(observed))
    }

    /// Release only the maintenance object and revision observed for this
    /// DPUNode CR name. Deletion settles the observed hold. A conflicting
    /// write is returned to the caller for a fresh admission decision.
    ///
    /// # Arguments
    /// * `node_name` - DPUNode CR name used when observing the hold.
    /// * `observed` - UID and resource version returned by that observation.
    pub async fn release_observed_maintenance_hold(
        &self,
        node_name: &str,
        observed: &DpfResourcePreconditions,
    ) -> Result<(), DpfError> {
        Self::validate_hold_revision(node_name, observed)?;
        let name = format!("{node_name}-hold");
        let patch = json!({"metadata": {
            "uid": observed.uid,
            "resourceVersion": observed.resource_version,
            "annotations": {HOLD_ANNOTATION: "false"},
        }});
        match bounded_management_request(
            "release observed DPUNodeMaintenance hold",
            DpuNodeMaintenanceRepository::patch(&*self.repo, &name, &self.namespace, patch),
        )
        .await
        {
            Err(error) if error.is_not_found() => {
                tracing::debug!(maintenance = %name, "DpuNodeMaintenance not found, hold already released");
                Ok(())
            }
            result => result,
        }
    }

    /// A missing UID or resource version cannot fence a write against a
    /// replacement or rearmed hold with the same name.
    fn validate_hold_revision(
        node_name: &str,
        observed: &DpfResourcePreconditions,
    ) -> Result<(), DpfError> {
        if observed.uid.is_empty() || observed.resource_version.is_empty() {
            return Err(DpfError::InvalidState(format!(
                "DPUNodeMaintenance {node_name}-hold requires metadata.uid and metadata.resourceVersion"
            )));
        }
        Ok(())
    }

    /// Release the maintenance hold observed on this DPUNode. A missing or
    /// open hold is already settled. Concurrent changes require another attempt.
    pub async fn release_maintenance_hold(&self, node_name: &str) -> Result<(), DpfError> {
        let Some(observed) = self.observe_maintenance_hold(node_name).await? else {
            return Ok(());
        };
        self.release_observed_maintenance_hold(node_name, &observed)
            .await
    }
}

impl<R: DpuRepository + DpuNodeRepository + DpuDeviceRepository, L: ResourceLabeler> DpfSdk<R, L> {
    /// Force delete a managed host and all its DPU resources.
    ///
    /// In the DPUDeployment (M4) model we remove the DPUNode and DPUDevices so DPF has no record
    /// of the DPU; no status patch to Error. Best-effort: remove controlled label, delete node,
    /// delete all DPU devices.
    ///
    /// `dpu_device_names` contains raw device IDs (without the `device-` CR prefix).
    pub async fn force_delete_host(
        &self,
        node_id: &str,
        dpu_device_names: &[String],
    ) -> Result<(), DpfError> {
        let node_name = &dpu_node_cr_name(node_id);
        let node = DpuNodeRepository::get(&*self.repo, node_name, &self.namespace).await?;

        if let Some(node) = node {
            let dpus = node.spec.dpus.unwrap_or_default();

            let patch = self.node_label_removal_patch();
            if let Err(e) =
                DpuNodeRepository::patch(&*self.repo, node_name, &self.namespace, patch).await
            {
                tracing::warn!(node_name, error = %e, "Failed to remove label from DPU node");
            }

            if let Err(e) = DpuNodeRepository::delete(&*self.repo, node_name, &self.namespace).await
            {
                tracing::warn!(node_name, error = %e, "Failed to delete DPU node");
            }

            // dpus[].name already has the device- prefix (set by register_dpu_node)
            for dpu in &dpus {
                if let Err(e) =
                    DpuDeviceRepository::delete(&*self.repo, &dpu.name, &self.namespace).await
                {
                    tracing::warn!(
                        dpu_device = %dpu.name,
                        error = %e,
                        "Failed to delete DPU device"
                    );
                }
            }
        } else {
            tracing::info!(
                node_name,
                "DPU node not found, trying to delete DPU devices"
            );
        }

        for name in dpu_device_names {
            let cr_name = dpu_device_cr_name(name);
            if let Err(e) =
                DpuDeviceRepository::delete(&*self.repo, &cr_name, &self.namespace).await
            {
                tracing::warn!(
                    dpu_device = %cr_name,
                    error = %e,
                    "Failed to delete DPU device"
                );
            }
        }

        Ok(())
    }

    /// Force delete a single DPU and its device.
    ///
    /// In M4 we delete the DPU CR and DPUDevice; no status patch to Error.
    /// `dpu_device_name` is the raw device ID (without the `device-` CR prefix).
    pub async fn force_delete_dpu(
        &self,
        dpu_device_name: &str,
        node_name: &str,
    ) -> Result<(), DpfError> {
        let dpf_id = node_id_from_dpu_node_cr_name(node_name);
        let cr_name = dpu_cr_name(dpu_device_name, dpf_id);
        if let Err(e) = DpuRepository::delete(&*self.repo, &cr_name, &self.namespace).await {
            tracing::warn!(dpu_name = %cr_name, error = %e, "Failed to delete DPU");
        }
        let device_cr_name = dpu_device_cr_name(dpu_device_name);
        if let Err(e) =
            DpuDeviceRepository::delete(&*self.repo, &device_cr_name, &self.namespace).await
        {
            tracing::warn!(
                dpu_device = %device_cr_name,
                error = %e,
                "Failed to delete DPU device"
            );
        }
        Ok(())
    }

    /// Force delete a DPU node and all its DPU devices.
    pub async fn force_delete_dpu_node(&self, node_name: &str) -> Result<(), DpfError> {
        let node = DpuNodeRepository::get(&*self.repo, node_name, &self.namespace).await?;
        let dpu_ids: Vec<String> = if let Some(ref n) = node {
            n.spec
                .dpus
                .as_ref()
                .map(|d| d.iter().map(|x| x.name.clone()).collect())
                .unwrap_or_default()
        } else {
            return Ok(());
        };
        let patch = self.node_label_removal_patch();
        if let Err(e) =
            DpuNodeRepository::patch(&*self.repo, node_name, &self.namespace, patch).await
        {
            tracing::warn!(node_name, error = %e, "Failed to remove label from DPU node");
        }
        if let Err(e) = DpuNodeRepository::delete(&*self.repo, node_name, &self.namespace).await {
            tracing::warn!(node_name, error = %e, "Failed to delete DPU node");
        }
        for dpu_id in &dpu_ids {
            if let Err(e) = DpuDeviceRepository::delete(&*self.repo, dpu_id, &self.namespace).await
            {
                tracing::warn!(
                    dpu_device = %dpu_id,
                    error = %e,
                    "Failed to delete DPU device"
                );
            }
        }
        Ok(())
    }
}

struct HostSnapshotResources {
    summary: HostDpfSnapshot,
    node: Option<DPUNode>,
    devices: BTreeMap<String, DPUDevice>,
    dpus: Vec<DPU>,
}

impl<R: DpuNodeRepository + DpuDeviceRepository + DpuRepository, L> DpfSdk<R, L> {
    /// Read a curated snapshot of the DPUNode, DPUDevices, and DPUs for a
    /// single host. `node_name` is the full `DPUNode` CR name (e.g.
    /// `node-<bmc-mac>`).
    ///
    /// Returns `dpu_node = None` when the DPUNode CR does not exist.
    /// Missing DPUDevice or DPU CRs (e.g. operator hasn't created the DPU
    /// yet) are silently skipped — the resulting snapshot reflects what's
    /// currently in K8s.
    pub async fn snapshot_host(&self, node_name: &str) -> Result<HostDpfSnapshot, DpfError> {
        Ok(self.read_host_snapshot(node_name).await?.summary)
    }

    async fn read_host_snapshot(&self, node_name: &str) -> Result<HostSnapshotResources, DpfError> {
        let node = DpuNodeRepository::get(&*self.repo, node_name, &self.namespace).await?;

        let device_refs: Vec<String> = node
            .as_ref()
            .and_then(|n| n.spec.dpus.as_ref())
            .map(|dpus| dpus.iter().map(|d| d.name.clone()).collect())
            .unwrap_or_default();

        let dpu_node = node.as_ref().map(|n| DpuNodeSummary {
            name: n.metadata.name.clone().unwrap_or_default(),
            labels: n.metadata.labels.clone().unwrap_or_default(),
            annotations: n.metadata.annotations.clone().unwrap_or_default(),
            dpu_device_refs: device_refs.clone(),
        });

        let dpf_id = node_id_from_dpu_node_cr_name(node_name);

        let mut dpu_devices = Vec::with_capacity(device_refs.len());
        let mut dpus = Vec::with_capacity(device_refs.len());
        let mut device_resources = BTreeMap::new();
        let mut dpu_resources = Vec::with_capacity(device_refs.len());
        for device_ref in &device_refs {
            if let Some(dev) =
                DpuDeviceRepository::get(&*self.repo, device_ref, &self.namespace).await?
            {
                device_resources.insert(device_ref.clone(), dev.clone());
                dpu_devices.push(DpuDeviceSummary {
                    name: dev.metadata.name.clone().unwrap_or_default(),
                    labels: dev.metadata.labels.clone().unwrap_or_default(),
                    bmc_ip: dev.spec.bmc_ip.clone(),
                    bmc_port: dev.spec.bmc_port,
                    serial_number: dev.spec.serial_number,
                });
            }

            // device_ref on DPUNode.spec.dpus has the `device-` prefix the
            // operator uses; strip it to recover the raw device_id needed by
            // dpu_cr_name().
            let raw_device_id = device_ref
                .strip_prefix("device-")
                .unwrap_or(device_ref.as_str());
            let dpu_cr = dpu_cr_name(raw_device_id, dpf_id);
            if let Some(d) = DpuRepository::get(&*self.repo, &dpu_cr, &self.namespace).await? {
                dpu_resources.push(d.clone());
                dpus.push(DpuSummary {
                    name: d.metadata.name.clone().unwrap_or_default(),
                    labels: d.metadata.labels.clone().unwrap_or_default(),
                    spec_bfb: d.spec.bfb.clone().unwrap_or_default(),
                    spec_dpu_flavor: Some(d.spec.dpu_flavor.clone()),
                    spec_dpu_device_name: d.spec.dpu_device_name.clone(),
                    spec_dpu_node_name: d.spec.dpu_node_name.clone(),
                    status_phase: d
                        .status
                        .as_ref()
                        .and_then(|s| s.phase.as_ref())
                        .map(|phase| format!("{phase:?}")),
                    status_bfb_file: d.status.as_ref().and_then(|s| s.bfb_file.clone()),
                    status_conditions: d.status.as_ref().and_then(|s| s.conditions.clone()),
                    status_operational_conditions: d
                        .status
                        .as_ref()
                        .and_then(|s| s.operational_conditions.clone()),
                    status_agent_status: d.status.as_ref().and_then(|s| s.agent_status.clone()),
                });
            }
        }

        Ok(HostSnapshotResources {
            summary: HostDpfSnapshot {
                dpu_node,
                dpu_devices,
                dpus,
            },
            node,
            devices: device_resources,
            dpus: dpu_resources,
        })
    }
}

impl<R: DpuServiceTemplateRepository, L> DpfSdk<R, L> {
    /// List the helm-chart versions currently declared on each live
    /// `DPUServiceTemplate` CR. Useful for comparing what's deployed in
    /// the cluster against the carbide-config service versions.
    pub async fn list_service_template_versions(
        &self,
    ) -> Result<Vec<ServiceTemplateVersion>, DpfError> {
        let templates = DpuServiceTemplateRepository::list(&*self.repo, &self.namespace).await?;
        Ok(templates
            .into_iter()
            .map(|t| {
                let docker_image_tag = t
                    .spec
                    .helm_chart
                    .values
                    .as_ref()
                    .and_then(|v| v.get("image"))
                    .and_then(|img| img.get("tag"))
                    .and_then(|tag| tag.as_str())
                    .unwrap_or_default()
                    .to_string();
                ServiceTemplateVersion {
                    cr_name: t.metadata.name.unwrap_or_default(),
                    deployment_service_name: t.spec.deployment_service_name,
                    helm_repo_url: t.spec.helm_chart.source.repo_url,
                    helm_chart: t.spec.helm_chart.source.chart,
                    helm_version: t.spec.helm_chart.source.version,
                    docker_image_tag,
                }
            })
            .collect())
    }
}

impl<R: DpuRepository + DpuDeploymentRepository + DpuServiceTemplateRepository, L> DpfSdk<R, L> {
    /// Fetch a DPU CR together with the DPUDeployment that owns it, resolved
    /// through the `svc.dpu.nvidia.com/owned-by-dpudeployment` label.
    ///
    /// Returns the deployment's name alongside it, since callers report it in
    /// errors and log lines.
    async fn dpu_with_owning_deployment(
        &self,
        dpu_name: &str,
    ) -> Result<(DPU, String, DPUDeployment), DpfError> {
        let dpu = DpuRepository::get(&*self.repo, dpu_name, &self.namespace)
            .await?
            .ok_or_else(|| DpfError::InvalidState(format!("DPU CR not found: {dpu_name}")))?;

        let owner_label = dpu
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get(DPU_OWNED_BY_DEPLOYMENT_LABEL))
            .ok_or_else(|| {
                DpfError::InvalidState(format!(
                    "DPU {dpu_name} is missing {DPU_OWNED_BY_DEPLOYMENT_LABEL} label"
                ))
            })?;

        let deployment_name = owner_label
            .strip_prefix(&format!("{}_", self.namespace))
            .unwrap_or(owner_label.as_str())
            .to_string();

        let deployment =
            DpuDeploymentRepository::get(&*self.repo, &deployment_name, &self.namespace)
                .await?
                .ok_or_else(|| {
                    DpfError::InvalidState(format!(
                        "DPUDeployment {deployment_name} not found for DPU {dpu_name}"
                    ))
                })?;

        Ok((dpu, deployment_name, deployment))
    }

    /// Whether one DPU's installed BFB, BlueFieldSoftware, or flavor differs
    /// from what its owning DPUDeployment declares.
    ///
    /// This answers "is a reprovision still coming for this DPU", which gates
    /// work that must not land on an OS about to be replaced.
    ///
    /// Note the deliberate asymmetry with [`Self::find_outdated_dpus_dpf`],
    /// which skips a DPU it cannot evaluate so a malformed deployment never
    /// triggers a fleet-wide reprovision. Here an unevaluable DPU reports
    /// `true`: the caller's safe action is to do nothing, so "unknown" must not
    /// be reported as "up to date".
    pub async fn is_dpu_outdated(&self, dpu_name: &str) -> Result<bool, DpfError> {
        let (dpu, deployment_name, deployment) = self.dpu_with_owning_deployment(dpu_name).await?;

        if !dpu_deployment_is_ready(&deployment) {
            tracing::info!(
                dpu_name,
                deployment = %deployment_name,
                "DPU's owning DPUDeployment is not ready; treating the DPU as outdated"
            );
            return Ok(true);
        }

        match dpu_comparison(&self.namespace, &dpu, &deployment) {
            DpuComparison::Match => Ok(false),
            DpuComparison::Mismatch(mismatch) => {
                tracing::info!(
                    dpu_name,
                    deployment = %deployment_name,
                    target_source = %mismatch.target_source,
                    mismatch = %mismatch,
                    "DPU does not match its owning DPUDeployment"
                );
                Ok(true)
            }
            DpuComparison::Inconclusive => {
                tracing::warn!(
                    dpu_name,
                    deployment = %deployment_name,
                    "DPU could not be compared against its owning DPUDeployment; \
                     treating it as outdated"
                );
                Ok(true)
            }
        }
    }

    /// Resolve the installed service versions for a DPU by looking up its owning
    /// DPUDeployment (via the `svc.dpu.nvidia.com/owned-by-dpudeployment` label on the DPU CR)
    /// and reading each service's DPUServiceTemplate.
    ///
    /// Each returned [`DpuServiceVersion`] is derived per field:
    /// - `version`: `helmChart.values.image.tag` when set and non-empty, else
    ///   `helmChart.source.version`.
    /// - `url` + `name`: when `helmChart.values.image.repository` is set, it is
    ///   split at its final `/` into `url` (registry/path) and `name` (image name);
    ///   otherwise `url` is `helmChart.source.repoURL` and `name` is
    ///   `helmChart.source.chart`. If no name can be derived, the DPUDeployment
    ///   service name is used.
    ///
    /// Returns an error when any referenced DPUServiceTemplate is absent so
    /// callers cannot persist a partial inventory snapshot.
    pub async fn get_service_versions_for_dpu(
        &self,
        dpu_name: &str,
    ) -> Result<Vec<DpuServiceVersion>, DpfError> {
        let (_dpu, deployment_name, deployment) = self.dpu_with_owning_deployment(dpu_name).await?;

        let mut versions = Vec::new();
        for (service_name, service) in &deployment.spec.services {
            let Some(template_name) = &service.service_template else {
                continue;
            };
            let template =
                DpuServiceTemplateRepository::get(&*self.repo, template_name, &self.namespace)
                    .await?
                    .ok_or_else(|| {
                        DpfError::InvalidState(format!(
                            "DPUServiceTemplate {template_name} not found for service \
                             {service_name} in DPUDeployment {deployment_name}"
                        ))
                    })?;

            let image_values = template
                .spec
                .helm_chart
                .values
                .as_ref()
                .and_then(|v| v.get("image"));
            let image_tag = image_values
                .and_then(|img| img.get("tag"))
                .and_then(|tag| tag.as_str())
                .filter(|s| !s.is_empty());
            let image_repo = image_values
                .and_then(|img| img.get("repository"))
                .and_then(|r| r.as_str())
                .filter(|s| !s.is_empty());

            // Version is the image tag when set, otherwise the Helm chart version.
            // These are independent of the image repository: a template that only
            // overrides the tag must still report that tag.
            let version = image_tag
                .map(str::to_string)
                .unwrap_or_else(|| template.spec.helm_chart.source.version.clone());

            // url + name: split the image repository at its final '/' when present
            // (registry/path as url, image name as name); otherwise fall back to the
            // Helm source repo URL and chart name.
            let (url, mut name) = if let Some(repo) = image_repo {
                repo.rsplit_once('/')
                    .map(|(prefix, base)| (prefix.to_string(), base.to_string()))
                    .unwrap_or_else(|| (String::new(), repo.to_string()))
            } else {
                (
                    template.spec.helm_chart.source.repo_url.clone(),
                    template
                        .spec
                        .helm_chart
                        .source
                        .chart
                        .clone()
                        .unwrap_or_default(),
                )
            };

            // Never emit a nameless component; the DPUDeployment service name is a
            // stable identifier when neither the image basename nor chart name is set.
            if name.is_empty() {
                name = service_name.clone();
            }

            versions.push(DpuServiceVersion { name, version, url });
        }

        Ok(versions)
    }
}

impl<R: DpuRepository, L: ResourceLabeler> DpfSdk<R, L> {
    /// Create a watcher builder for DPF events.
    ///
    /// The watcher monitors DPU resources and invokes
    /// callbacks when:
    /// - A DPU's phase changes
    /// - A host reboot is required
    /// - A DPU becomes ready
    /// - Maintenance is needed for a node
    ///
    /// The watcher uses repository traits for all IO, making it testable
    /// with mock repositories.
    ///
    /// Call `.start()` on the returned builder to begin watching.
    pub fn watcher(&self) -> DpuWatcherBuilder<'_, R> {
        let mut builder = DpuWatcherBuilder::new(self.repo.clone(), self.namespace.clone());
        if let Some(selector) = self.labeler.dpu_label_selector() {
            builder = builder.with_label_selector(selector);
        }
        builder
    }
}

#[cfg(test)]
mod tests {
    mod chain_deadlines;
    pub(in crate::sdk) mod service_vpc;

    use std::collections::BTreeMap;
    use std::future::Future;
    use std::sync::{Arc, RwLock};

    use async_trait::async_trait;
    use carbide_test_support::Outcome::{Fails, FailsWith, Yields};
    use carbide_test_support::{scenarios, value_scenarios};
    use config_version::ConfigVersion;
    use kube::Resource;
    use kube::core::SelectorExt as _;

    use super::*;
    use crate::crds::dpuflavors_generated::DPUFlavor;
    use crate::crds::dpuflavortemplates_generated::DPUFlavorTemplate;
    use crate::crds::dpus_generated::{DPU, DpuNodeEffect};
    use crate::crds::dpuservices_generated::DPUService;
    use crate::repository::{
        DpuDeviceRepository, DpuFlavorRepository, DpuFlavorTemplateRepository, DpuNodeRepository,
        DpuRepository, DpuServiceChainRepository, DpuServiceInterfaceRepository,
        DpuServiceRepository,
    };
    use crate::types::{
        DetachedDpuServiceSecurity, DetachedHelmChart, DpfInterceptBridge, DpfInterceptBridging,
        DpfInterfaceIdentity, DpfProxyDetails, DpfRegistryMirror, DpuDeviceInfo, DpuNodeInfo,
    };

    #[test]
    fn bluefield_software_deserializes_pldm_maps() {
        let bundle = BTreeMap::from([
            (
                "psid001".to_string(),
                "http://example.com/first.pldm".to_string(),
            ),
            (
                "psid002".to_string(),
                "http://example.com/second.pldm".to_string(),
            ),
        ]);
        let resource: BlueFieldSoftware = serde_json::from_value(json!({
            "apiVersion": "provisioning.dpu.nvidia.com/v1alpha1",
            "kind": "BlueFieldSoftware",
            "metadata": { "name": "software" },
            "spec": {
                "osIso": "http://example.com/os.iso",
                "pldmFwBundle": bundle
            },
            "status": {
                "phase": "Ready",
                "downloadedComponents": {
                    "pldmFwBundle": bundle
                }
            }
        }))
        .expect("BlueFieldSoftware with PSID-keyed maps should deserialize");

        assert_eq!(resource.spec.pldm_fw_bundle.as_ref(), Some(&bundle));
        assert_eq!(
            resource
                .status
                .and_then(|status| status.downloaded_components)
                .and_then(|components| components.pldm_fw_bundle),
            Some(bundle)
        );
    }

    /// Verifies scoped ServiceInterface names distinguish every deployment class.
    #[test]
    fn service_interface_suffixes_cover_all_deployment_types() {
        value_scenarios!(
            run = service_interface_cr_suffix;
            "BF3" {
                // BF3 is suffixed too because scoped mode is an explicit namespace-wide migration.
                DpuDeploymentType::Bf3 => "bf3",
            }

            "GB200 BF3" {
                // The specialized flavor needs its own selector and interface resources.
                DpuDeploymentType::Bf3Gb200 => "bf3gb200",
            }

            "generic BF4" {
                // Generic BF4 must not share interface resources with BF3 or Astra.
                DpuDeploymentType::Bf4Generic => "bf4",
            }

            "BF4 Astra" {
                // Astra's BF4+CX9 inventory remains isolated from generic BF4.
                DpuDeploymentType::Bf4Astra => "astra",
            }
        );
    }

    /// Verifies controller selectors are confined to the explicit deployment-scoping migration.
    #[test]
    fn pf_and_vf_nic_selectors_follow_interface_scope() {
        let interfaces = build_dpu_interfaces_vec();
        let dpu_cluster_node_labels =
            BTreeMap::from([("deployment".to_string(), "bf3".to_string())]);
        let controller_number = |interface: &DPUServiceInterface| {
            let spec = &interface.spec.template.spec.template.spec;
            spec.pf
                .as_ref()
                .and_then(|pf| pf.nic_selector.as_ref())
                .and_then(|selector| selector.controller_number)
                .or_else(|| {
                    spec.vf
                        .as_ref()
                        .and_then(|vf| vf.nic_selector.as_ref())
                        .and_then(|selector| selector.controller_number)
                })
        };

        for interface_name in ["pf0hpf", "pf0vf0"] {
            let definition = interfaces
                .iter()
                .find(|interface| interface.name == interface_name)
                .expect("static PF/VF definition must exist");

            // The public legacy builder must retain its byte-compatible absent selector.
            assert_eq!(
                controller_number(&build_service_interface(definition, TEST_NAMESPACE)),
                None,
            );

            // Scoped resources explicitly select DPU controller 1.
            assert_eq!(
                controller_number(&build_service_interface_with_scope(
                    definition,
                    TEST_NAMESPACE,
                    "bf3",
                    Some(&dpu_cluster_node_labels),
                )),
                Some(1),
            );
        }
    }

    /// Counts effective VFs and per-service endpoints in one interface inventory.
    fn interface_counts(
        interfaces: &[DpuServiceInterfaceTemplateDefinition],
    ) -> (usize, usize, usize, usize, usize) {
        let endpoint_count = |service_name: &str| {
            interfaces
                .iter()
                .filter(|interface| {
                    interface.chained_svc_if.as_ref().is_some_and(|chains| {
                        chains.iter().any(|(service, _)| service == service_name)
                    })
                })
                .count()
        };
        (
            interfaces
                .iter()
                .filter(|interface| {
                    matches!(&interface.iface_type, DpuServiceInterfaceTemplateType::Vf)
                })
                .count(),
            interfaces.len(),
            endpoint_count(DOCA_HBN_SERVICE_NAME),
            endpoint_count(DHCP_SERVER_SERVICE_NAME),
            endpoint_count(FMDS_SERVICE_NAME),
        )
    }

    /// Provides a validated configured topology for effective-inventory tests.
    fn configured_topology() -> DpfInterceptBridging {
        DpfInterceptBridging::new(
            vec![
                DpfInterceptBridge::new(
                    DpfInterfaceIdentity {
                        controller_id: 2,
                        pf_id: 3,
                        vf_id: Some(4),
                    },
                    "br-vf4",
                    "p-vf4",
                ),
                DpfInterceptBridge::new(
                    DpfInterfaceIdentity {
                        controller_id: 2,
                        pf_id: 3,
                        vf_id: None,
                    },
                    "br-pf3",
                    "p-pf3",
                ),
            ],
            16,
        )
        .expect("configured inventory fixture must be valid")
    }

    /// Provides BF3 initialization inputs for flavor persistence and conflict tests.
    fn flavor_test_config() -> InitDpfResourcesConfig {
        InitDpfResourcesConfigBuilder::default()
            .build()
            .expect("default flavor test configuration must be valid")
    }

    /// The default BF3 flavor exposes only host PF0, so its generated resources must not
    /// request a PF1 representor. Generic BF4 retains the static PF1 endpoint.
    #[test]
    fn default_platform_inventory_matches_host_pf_exposure() {
        for (deployment_type, has_pf1) in [
            (DpuDeploymentType::Bf3, false),
            (DpuDeploymentType::Bf3Gb200, false),
            (DpuDeploymentType::Bf4Generic, true),
        ] {
            let interfaces = build_deployment_dpu_interfaces(deployment_type, 16, None);
            assert_eq!(
                interfaces
                    .iter()
                    .any(|interface| interface.name == "pf1hpf"),
                has_pf1
            );
            assert!(interfaces.iter().any(|interface| interface.name == "p1"));

            let deployment = build_deployment(
                &[ServiceDefinition::new(
                    DOCA_HBN_SERVICE_NAME,
                    "repo",
                    "chart",
                    "1",
                )],
                "deployment",
                &DpuProvisioningSource::Bfb("bfb".to_string()),
                "flavor",
                TEST_NAMESPACE,
                &interfaces,
                BTreeMap::new(),
                deployment_type,
            );
            let switches = deployment.spec.service_chains.unwrap().switches;
            assert_eq!(
                switches.iter().any(|switch| {
                    switch.ports.iter().any(|port| {
                        port.service_interface.as_ref().is_some_and(|interface| {
                            interface
                                .match_labels
                                .get("interface")
                                .is_some_and(|name| name == "pf1hpf")
                        })
                    })
                }),
                has_pf1,
            );
            assert_eq!(
                switches.iter().any(|switch| {
                    switch.ports.iter().any(|port| {
                        port.service
                            .as_ref()
                            .is_some_and(|service| service.interface == "pf1hpf_if")
                    })
                }),
                has_pf1,
            );
        }
    }

    /// Verifies the exact topology-free Astra inventory because changing a static interface or
    /// endpoint silently changes ServiceInterfaces, service chains, and calculated SF capacity.
    #[test]
    fn topology_free_astra_inventory_ignores_generic_vf_count() {
        // Use zero to prove the generic VF filter does not shrink Astra's compatibility inventory.
        let interfaces = build_deployment_dpu_interfaces(DpuDeploymentType::Bf4Astra, 0, None);

        // Pin the complete ordered static inventory, including every NICo-owned xplane patch.
        assert_eq!(
            interfaces
                .iter()
                .map(|interface| interface.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "p0",
                "pf0hpf",
                "pf0vf0",
                "pf0vf1",
                "pf0vf2",
                "pf0vf3",
                "pf0vf4",
                "pf0vf5",
                "pf0vf6",
                "pf0vf7",
                "pf0vf8",
                "pf0vf9",
                "pf0vf10",
                "pf0vf11",
                "pf0vf12",
                "pf0vf13",
                "p1",
                "pf1hpf",
                "p-brcx-a56-to-br-sfc",
                "p-br-xplane-a56-to-br-sfc",
                "p-brcx-a53-to-br-sfc",
                "p-br-xplane-a53-to-br-sfc",
                "p-brcx-a43-to-br-sfc",
                "p-br-xplane-a43-to-br-sfc",
                "p-brcx-a46-to-br-sfc",
                "p-br-xplane-a46-to-br-sfc",
                "p-brcx-a6-to-br-sfc",
                "p-br-xplane-a6-to-br-sfc",
                "p-brcx-a3-to-br-sfc",
                "p-br-xplane-a3-to-br-sfc",
                "p-brcx-a13-to-br-sfc",
                "p-br-xplane-a13-to-br-sfc",
                "p-brcx-a16-to-br-sfc",
                "p-br-xplane-a16-to-br-sfc",
            ],
        );
        // Fourteen VFs plus four physical/PF entries and sixteen patches produce 34 interfaces;
        // the 18 HBN, nine DHCP, and one FMDS endpoints independently account for 28 SFs.
        assert_eq!(interface_counts(&interfaces), (14, 34, 18, 9, 1));
    }

    /// Verifies static inventory filtering pins minimum, default, and maximum counts.
    #[test]
    fn effective_static_inventory_follows_provisioned_vf_count() {
        value_scenarios!(
            run = |num_of_vfs| interface_counts(&build_effective_dpu_interfaces(num_of_vfs, None));
            "no provisioned VFs" {
                // Fixed physical and PF entries remain when hardware exposes no VFs.
                0 => (0, 4, 4, 1, 1),
            }

            "default VF population" {
                // Retain pf0vf0 through pf0vf13, including the legacy policy where only VF0–VF7
                // receive DHCP endpoints and VF8–VF13 remain HBN-only.
                16 => (14, 18, 18, 9, 1),
            }

            "maximum VF population" {
                // Hardware VFs above pf0vf13 remain intentionally unclaimed in static mode.
                126 => (14, 18, 18, 9, 1),
            }
        );
    }

    /// Verifies the opt-in chains DHCP on every retained static VF without touching other entries.
    #[test]
    fn dhcp_on_all_static_vfs_chains_every_retained_static_vf() {
        let legacy = build_effective_dpu_interfaces(16, None);
        let extended = with_dhcp_on_all_static_vfs(legacy.clone());

        // VF8 through VF13 gain a DHCP endpoint: 9 legacy DHCP endpoints become 15.
        assert_eq!(interface_counts(&legacy), (14, 18, 18, 9, 1));
        assert_eq!(interface_counts(&extended), (14, 18, 18, 15, 1));
        for vf_id in 0..=13 {
            let name = format!("pf0vf{vf_id}");
            let interface = extended
                .iter()
                .find(|interface| interface.name == name)
                .expect("static VF should be present");
            let chains = interface
                .chained_svc_if
                .as_ref()
                .expect("VF should chain services");
            assert!(chains.contains(&(DOCA_HBN_SERVICE_NAME.to_string(), format!("{name}_if"))));
            assert!(
                chains.contains(&(DHCP_SERVER_SERVICE_NAME.to_string(), format!("d_{name}_if"))),
                "{name} should chain the DHCP server"
            );
        }

        // Physical ports and PFs are unchanged, and applying the opt-in twice adds nothing.
        for (before, after) in legacy.iter().zip(&extended) {
            if !matches!(before.iface_type, DpuServiceInterfaceTemplateType::Vf) {
                assert_eq!(before, after);
            }
        }
        assert_eq!(with_dhcp_on_all_static_vfs(extended.clone()), extended);
    }

    /// Verifies the opt-in respects the provisioned VF count and leaves intercept inventories alone.
    #[test]
    fn dhcp_on_all_static_vfs_follows_inventory_it_is_given() {
        // With eight hardware VFs, only VF0 through VF7 exist and already have DHCP.
        let eight = build_effective_dpu_interfaces(8, None);
        assert_eq!(with_dhcp_on_all_static_vfs(eight.clone()), eight);

        // A configured intercept inventory already chains DHCP on every selected VF.
        let topology = configured_topology();
        let configured = build_effective_dpu_interfaces(16, Some(&topology));
        assert_eq!(with_dhcp_on_all_static_vfs(configured.clone()), configured);
    }

    /// Verifies the extra DHCP endpoints must fit the legacy pool, so a too-small pool fails at
    /// startup instead of leaving DHCP pods without SFs on the DPU.
    #[test]
    fn dhcp_on_all_static_vfs_must_fit_legacy_sf_pool() {
        let interfaces = with_dhcp_on_all_static_vfs(build_deployment_dpu_interfaces(
            DpuDeploymentType::Bf3,
            16,
            None,
        ));
        assert!(calculate_pf_total_sf(&interfaces, None, DEFAULT_PF_TOTAL_SF_RESERVED, 0).is_err());
        assert_eq!(calculate_pf_total_sf(&interfaces, None, 40, 0).unwrap(), 40);
    }

    /// Verifies the VF14/VF15 opt-in claims each missing VF in order with HBN and DHCP, without
    /// touching any other entry.
    #[test]
    fn static_vfs_through_vf15_claims_vf14_and_vf15_in_order() {
        let legacy = with_dhcp_on_all_static_vfs(build_effective_dpu_interfaces(16, None));
        let extended = with_static_vfs_through_vf15(legacy.clone(), 16);

        // Two VFs gain one HBN and one DHCP endpoint each: 18 HBN become 20, 15 DHCP become 17.
        assert_eq!(interface_counts(&legacy), (14, 18, 18, 15, 1));
        assert_eq!(interface_counts(&extended), (16, 20, 20, 17, 1));

        // VF14 and VF15 follow VF13 directly and use the intercept-bridging endpoint names.
        let names: Vec<_> = extended
            .iter()
            .map(|interface| interface.name.as_str())
            .collect();
        let vf13 = names
            .iter()
            .position(|name| *name == "pf0vf13")
            .expect("static VF13 should be present");
        assert_eq!(&names[vf13..vf13 + 3], ["pf0vf13", "pf0vf14", "pf0vf15"]);
        for vf_id in 14..=15 {
            let name = format!("pf0vf{vf_id}");
            let interface = extended
                .iter()
                .find(|interface| interface.name == name)
                .expect("claimed VF should be present");
            assert!(matches!(
                interface.iface_type,
                DpuServiceInterfaceTemplateType::Vf
            ));
            assert_eq!((interface.pf_id, interface.vf_id), (0, i64::from(vf_id)));
            assert_eq!(
                interface.chained_svc_if,
                Some(vec![
                    (DOCA_HBN_SERVICE_NAME.to_string(), format!("{name}_if")),
                    (DHCP_SERVER_SERVICE_NAME.to_string(), format!("d_{name}_if")),
                ])
            );
        }

        // Every pre-existing entry is unchanged, and applying the opt-in twice adds nothing.
        let without_claimed: Vec<_> = extended
            .iter()
            .filter(|interface| interface.name != "pf0vf14" && interface.name != "pf0vf15")
            .cloned()
            .collect();
        assert_eq!(without_claimed, legacy);
        assert_eq!(with_static_vfs_through_vf15(extended.clone(), 16), extended);
    }

    /// Verifies the VF14/VF15 opt-in follows the provisioned VF count, stops at VF15, and leaves
    /// inventories without the static layout alone.
    #[test]
    fn static_vfs_through_vf15_follows_inventory_it_is_given() {
        value_scenarios!(
            run = |num_of_vfs| interface_counts(&with_static_vfs_through_vf15(
                build_effective_dpu_interfaces(num_of_vfs, None),
                num_of_vfs,
            ));
            "hardware without VF14" {
                // VF14 does not exist, so nothing is claimed.
                8 => (8, 12, 12, 9, 1),
                14 => (14, 18, 18, 9, 1),
            }

            "hardware with VF14 only" {
                15 => (15, 19, 19, 10, 1),
            }

            "default and maximum VF population" {
                // VF15 is the highest claimed VF, matching the intercept-bridging bound.
                16 => (16, 20, 20, 11, 1),
                126 => (16, 20, 20, 11, 1),
            }
        );

        // A configured intercept inventory has no static VF entries and stays unchanged.
        let topology = configured_topology();
        let configured = build_effective_dpu_interfaces(16, Some(&topology));
        assert_eq!(
            with_static_vfs_through_vf15(configured.clone(), 16),
            configured
        );
    }

    /// Verifies VF14 and VF15 stay below HBN's interface limit and must fit the legacy pool, so a
    /// too-small pool fails at startup instead of leaving services without SFs on the DPU.
    #[test]
    fn static_vfs_through_vf15_fits_hbn_limit_and_must_fit_legacy_sf_pool() {
        for (deployment_type, hbn, endpoints) in [
            (DpuDeploymentType::Bf3, 19, 37),
            (DpuDeploymentType::Bf4Generic, 20, 38),
        ] {
            let interfaces = with_static_vfs_through_vf15(
                with_dhcp_on_all_static_vfs(build_deployment_dpu_interfaces(
                    deployment_type,
                    16,
                    None,
                )),
                16,
            );
            let (_, _, hbn_count, dhcp_count, fmds_count) = interface_counts(&interfaces);
            assert_eq!(hbn_count, hbn, "{deployment_type:?}");
            assert!(
                hbn_count <= MAX_HBN_SERVICE_INTERFACES,
                "{deployment_type:?}"
            );
            assert_eq!(
                hbn_count + dhcp_count + fmds_count,
                endpoints,
                "{deployment_type:?}"
            );

            let endpoints = u32::try_from(endpoints).unwrap();
            assert!(
                calculate_pf_total_sf(&interfaces, None, endpoints - 1, 0).is_err(),
                "{deployment_type:?}"
            );
            assert_eq!(
                calculate_pf_total_sf(&interfaces, None, endpoints, 0).unwrap(),
                endpoints,
                "{deployment_type:?}"
            );
            assert_eq!(calculate_pf_total_sf(&interfaces, None, 48, 0).unwrap(), 48);
        }
    }

    /// Verifies configured intercept bridging is the complete PF/VF inventory and service policy.
    #[test]
    fn effective_configured_inventory_replaces_static_pf_and_vf_entries() {
        // Build one configured PF and one configured VF outside the historical static identities.
        let topology = configured_topology();
        let interfaces = build_effective_dpu_interfaces(16, Some(&topology));

        // Only p0, p1, and the two configured Patch interfaces remain.
        assert_eq!(interface_counts(&interfaces), (0, 4, 4, 2, 1));
        assert_eq!(
            interfaces
                .iter()
                .map(|interface| interface.name.as_str())
                .collect::<Vec<_>>(),
            ["p0", "p1", "c2pf3", "c2pf3vf4"]
        );
        assert!(interfaces[2..].iter().all(|interface| matches!(
            &interface.iface_type,
            DpuServiceInterfaceTemplateType::Patch(_)
        )));

        // Each generated DPUDeployment service-chain switch must select the same logical label as
        // its ServiceInterface; otherwise the chain cannot bind to that interface.
        let services = [
            DOCA_HBN_SERVICE_NAME,
            DHCP_SERVER_SERVICE_NAME,
            FMDS_SERVICE_NAME,
        ]
        .into_iter()
        .map(|name| ServiceDefinition::new(name, "repo", "chart", "1"))
        .collect::<Vec<_>>();
        let deployment = build_deployment(
            &services,
            "deployment",
            &DpuProvisioningSource::Bfb("bfb".to_string()),
            "flavor",
            TEST_NAMESPACE,
            &interfaces,
            BTreeMap::new(),
            DpuDeploymentType::Bf3,
        );
        let switches = deployment.spec.service_chains.unwrap().switches;
        assert_eq!(switches.len(), interfaces.len());
        assert_eq!(
            switches
                .iter()
                .map(|switch| {
                    switch.ports[0]
                        .service_interface
                        .as_ref()
                        .unwrap()
                        .match_labels["interface"]
                        .as_str()
                })
                .collect::<Vec<_>>(),
            ["p0", "p1", "c2pf3", "c2pf3vf4"]
        );
    }

    /// Verifies configured inventories add their exact service endpoint population to the reserved
    /// SF capacity while inventory-free deployments retain their legacy total.
    #[test]
    fn pf_total_sf_follows_effective_inventory_and_compatibility_mode() {
        // Build both meaningful inventory modes from the same production projection path.
        let static_interfaces = build_effective_dpu_interfaces(16, None);
        let configured_topology = DpfInterceptBridging::new(
            std::iter::once(DpfInterceptBridge::new(
                DpfInterfaceIdentity {
                    controller_id: 2,
                    pf_id: 3,
                    vf_id: None,
                },
                "br-pf3",
                "p-pf3",
            ))
            .chain((0..=15).map(|vf_id| {
                DpfInterceptBridge::new(
                    DpfInterfaceIdentity {
                        controller_id: 2,
                        pf_id: 3,
                        vf_id: Some(vf_id),
                    },
                    format!("br-vf{vf_id}"),
                    format!("p-vf{vf_id}"),
                )
            }))
            .collect(),
            16,
        )
        .expect("one PF and sixteen VFs must be a valid configured topology");
        let configured_interfaces = build_effective_dpu_interfaces(16, Some(&configured_topology));

        // The configured cases count every HBN, DHCP, and FMDS endpoint, including fixed uplinks.
        value_scenarios!(
            run = |(interfaces, intercept_bridging, additional_managed_sf)| {
                calculate_pf_total_sf(
                    interfaces,
                    intercept_bridging,
                    DEFAULT_PF_TOTAL_SF_RESERVED,
                    additional_managed_sf,
                )
                .unwrap()
            };
            "legacy static inventory" {
                // Static endpoints are intentionally not added because doing so would reprovision existing DPUs.
                (&static_interfaces, None, 0) => 30,
            }

            "legacy static inventory does not change for an additional managed SF" {
                (&static_interfaces, None, 1) => 30,
            }

            "configured PF and sixteen VF inventory" {
                // Two fixed HBN, three PF, and two endpoints per VF consume 37 managed SFs.
                (&configured_interfaces, Some(&configured_topology), 0) => 67,
            }

            "configured inventory with an additional managed SF" {
                (&configured_interfaces, Some(&configured_topology), 1) => 68,
            }
        );

        // The maximum supported topology remains below HBN's 32-interface boundary.
        assert_eq!(interface_counts(&configured_interfaces), (0, 19, 19, 17, 1));
    }

    /// Verifies complete slots and endpoint reservations obey independent HBN, SF and platform limits.
    /// Sharing a slot cannot hide endpoint SF demand. GB200 must reject excessive managed
    /// commitment while preserving disabled-service reserve compatibility.
    /// Astra counts chained SFs, fixed slot DHCP SFs, and additional direct local SF consumers once.
    /// Namespace qualification must preserve local SF demand without misclassifying other NAD references.
    #[test]
    fn service_vpc_capacity_validates_complete_inventory() {
        // Keep one complete builder fixture for capacity rows and custom direct-SF consumers.
        let capacity_config = |(
            deployment_type,
            slot_count,
            active_limit,
            extra,
            pool,
            ceiling,
            intercept,
        ): (DpuDeploymentType, u32, u32, u32, u32, u32, bool)| {
            // Use production inventory; only the limits and topology mode vary by case.
            let slots = crate::ServiceVpcSlots::new(slot_count).expect("bounded test slot count");
            let topology = intercept.then(configured_topology);
            let interfaces = build_deployment_dpu_interfaces(
                deployment_type,
                crate::DEFAULT_DPU_NUM_OF_VFS,
                topology.as_ref(),
            );
            // Ordinary DHCP/FMDS consumers use SF NADs but are already reserved by their chains.
            let chained_service = |name: &str, network: &str| {
                let mut service = ServiceDefinition {
                    interfaces: interfaces
                        .iter()
                        .flat_map(|interface| interface.chained_svc_if.iter().flatten())
                        .filter(|(service, _)| service == name)
                        .map(|(_, name)| crate::ServiceInterface {
                            name: name.clone(),
                            network: network.to_string(),
                        })
                        .collect(),
                    ..ServiceDefinition::new(name, "repo", "chart", "1")
                };
                // HBN's shared network is external; DHCP and FMDS own their SF NADs on br-sfc.
                if name != DOCA_HBN_SERVICE_NAME {
                    service.service_nads.push(ServiceNAD {
                        name: network.to_string(),
                        bridge: Some("br-sfc".to_string()),
                        resource_type: ServiceNADResourceType::Sf,
                        ipam: Some(false),
                        mtu: Some(crate::SERVICE_VPC_MTU),
                    });
                }
                service
            };
            let mut hbn = chained_service(
                DOCA_HBN_SERVICE_NAME,
                crate::types::DOCA_HBN_SERVICE_NETWORK,
            );
            slots.append_hbn_interfaces(&mut hbn.interfaces);
            let mut dhcp = chained_service(DHCP_SERVER_SERVICE_NAME, "mybrsfc-dhcp");
            slots.append_dhcp_interfaces(&mut dhcp);
            let fmds = chained_service(FMDS_SERVICE_NAME, "mybrsfc-fmds");
            let mut builder = InitDpfResourcesConfigBuilder::default()
                .deployment_type(deployment_type)
                .deployment_scoped_service_interfaces(true)
                .services(vec![hbn, dhcp, fmds])
                .interfaces(interfaces)
                .service_vpc_slots(slots)
                .max_active_service_vpc_interfaces_per_dpu(active_limit)
                .additional_managed_sf(extra)
                .pf_total_sf_reserved(pool)
                .max_sf_per_pf(ceiling);
            if let Some(topology) = topology {
                builder = builder.intercept_bridging(topology);
            }

            builder
        };
        scenarios!(
            run = |input| {
                // The validated total is also the total supplied to flavor generation.
                capacity_config(input).build().and_then(|config| {
                    resolve_initialization_inventory(&config, None).map(|resolved| resolved.pf_total_sf)
                }).map_err(|error| error.to_string())
            };
            // Yields is the final PF_TOTAL_SF, after validation.
            // Managed demand is base SFs + 2 * slot_count + active_limit + extra.
            // BF3 and generic BF4 use bases of 27 and 28 SFs, or 7 with this intercept topology.
            // Each slot adds one HBN SF and one DHCP SF; active_limit reserves endpoint SFs.
            // BF3 and generic BF4 return pool without intercept bridging (demand must fit inside it),
            // or demand + pool with intercept bridging (pool is additional spare capacity).
            // Example: BF3 with intercept, five slots, five endpoint reservations, two extra
            // SFs, and pool 30 yields 7 + (2 * 5) + 5 + 2 + 30 = 54.
            // GB200 always yields 128 after its fixed-profile capacity checks pass.
            // Astra ignores pool and uses a 40-SF topology-free base or 19-SF intercept base.
            "service capacity" {
                // Disabled counts preserve the 30-SF flavor without recounting ordinary DHCP/FMDS SFs.
                (DpuDeploymentType::Bf3, 0, 0, 0, 30, 126, false) => Yields(30),
                // Disabled slots preserve BF3 overrides above the new operator ceiling.
                (DpuDeploymentType::Bf3, 0, 0, 0, 129, 126, false) => Yields(129),
                // Generic BF4 keeps the same legacy override behavior with no service slots.
                (DpuDeploymentType::Bf4Generic, 0, 0, 0, 129, 126, false) => Yields(129),
                // BF3 omits hidden PF1 and reserves ten fixed slot SFs before endpoint admission.
                (DpuDeploymentType::Bf3, 5, 0, 0, 37, 126, false) => Yields(37),
                // Endpoint reservations add five SFs beyond the ten fixed slot SFs.
                (DpuDeploymentType::Bf3, 5, 5, 0, 42, 126, false) => Yields(42),
                // Generic BF4 retains PF1, requiring one more SF for the same service limits.
                (DpuDeploymentType::Bf4Generic, 5, 5, 0, 43, 126, false) => Yields(43),
                // Available slots do not compensate for one missing endpoint SF.
                (DpuDeploymentType::Bf3, 5, 5, 0, 41, 126, false) => Fails,
                // The configured PF/VF topology has seven base SFs; reserve stays additional.
                (DpuDeploymentType::Bf3, 5, 5, 2, 30, 126, true) => Yields(54),
                // Two endpoints sharing one slot remain independent SF commitments (7 + 2 + 2 + 30).
                (DpuDeploymentType::Bf3, 1, 2, 0, 30, 126, true) => Yields(41),
                // Fourteen slots fill HBN's remaining interface capacity exactly.
                (DpuDeploymentType::Bf4Generic, 14, 0, 0, 56, 126, false) => Yields(56),
                // A larger SF pool cannot extend the pinned 32-interface HBN limit.
                (DpuDeploymentType::Bf4Generic, 15, 0, 0, 58, 126, false) => Fails,
                // Endpoint reservations require at least one VPC slot.
                (DpuDeploymentType::Bf3, 0, 1, 0, 30, 126, false) => Fails,
                // Independent headroom cannot wrap when endpoint reservations are added.
                (DpuDeploymentType::Bf3, 1, 1, u32::MAX, 126, 126, false) => Fails,
                // A direct DHCP SF cannot wrap after the headroom-plus-endpoint addition succeeds.
                (DpuDeploymentType::Bf3, 1, 0, u32::MAX, 126, 126, false) => Fails,
                // Generic BF4 can reach its operator-declared SF/BAR envelope exactly.
                (DpuDeploymentType::Bf4Generic, 1, 1, 0, 126, 126, false) => Yields(126),
                // The same inventory must reject a pool above the declared BF4 envelope.
                (DpuDeploymentType::Bf4Generic, 1, 1, 0, 127, 126, false) => Fails,
                // An operator may select a smaller qualified envelope for BF3.
                (DpuDeploymentType::Bf3, 1, 1, 0, 31, 30, false) => Fails,
                // Enabled slots require a positive operator ceiling even when the inventory fits its pool.
                (DpuDeploymentType::Bf3, 1, 1, 0, 31, 0, false) => Fails,
                // A smaller legacy pool still resolves to GB200's fixed total before flavor rendering.
                (DpuDeploymentType::Bf3Gb200, 0, 0, 0, 30, 126, false) => Yields(128),
                // GB200 uses its fixed profile, independently of the generic platform ceiling.
                (DpuDeploymentType::Bf3Gb200, 1, 1, 0, 128, 126, false) => Yields(128),
                // A larger shared pool cannot invalidate a GB200 commitment that fits its fixed profile.
                (DpuDeploymentType::Bf3Gb200, 1, 1, 0, 129, 126, false) => Yields(128),
                // A smaller reserve still limits commitment before GB200's fixed profile is rendered.
                (DpuDeploymentType::Bf3Gb200, 1, 1, 0, 29, 126, false) => Fails,
                // The 129-SF commitment itself exceeds GB200's fixed profile, regardless of shared reserve.
                (DpuDeploymentType::Bf3Gb200, 1, 100, 0, 200, 126, false) => FailsWith(
                    "configuration error: Bf3Gb200 requires PF_TOTAL_SF=129 (132096 KiB SF BAR per PF), exceeding the SF ceiling 128 (131072 KiB per PF); GB200 fixed profile (configured dpf.pf_total_sf_reserved=200)".to_string()
                ),
                // With enabled slots, intercept reserve is additional commitment and must fit the profile.
                (DpuDeploymentType::Bf3Gb200, 1, 1, 0, 119, 126, true) => Fails,
                // Disabled service/headroom settings retain shared BF3 reserve overrides on GB200.
                (DpuDeploymentType::Bf3Gb200, 0, 0, 0, 122, 126, true) => Yields(128),
                // Positive independent headroom disables that exception even with no service slots.
                (DpuDeploymentType::Bf3Gb200, 0, 0, 1, 121, 126, true) => Fails,
            }

            "Astra capacity" {
                // Zero settings retain the 40-SF profile and ignore both generic reserve and ceiling.
                (DpuDeploymentType::Bf4Astra, 0, 0, 0, u32::MAX, 0, false) => Yields(40),
                // A dormant slot commits exactly one HBN and one DHCP SF.
                (DpuDeploymentType::Bf4Astra, 1, 0, 0, 0, 42, false) => Yields(42),
                // Multiple slots, endpoints, and independent headroom each contribute once.
                (DpuDeploymentType::Bf4Astra, 5, 5, 2, 0, 57, false) => Yields(57),
                // The same reservations extend the sparse topology's 19-SF Astra commitment.
                (DpuDeploymentType::Bf4Astra, 5, 5, 2, u32::MAX, 36, true) => Yields(36),
                // Fixed slot capacity must fit the declared per-PF SF and BAR envelope.
                (DpuDeploymentType::Bf4Astra, 1, 0, 0, 0, 41, false) => FailsWith(
                    "configuration error: Bf4Astra requires PF_TOTAL_SF=42 (688128 KiB SF BAR per PF), exceeding the SF ceiling 41 (671744 KiB per PF)".to_string()
                ),
                // Independent headroom is usable without slots when the enlarged pool fits.
                (DpuDeploymentType::Bf4Astra, 0, 0, 1, 0, 41, false) => Yields(41),
                // Headroom alone cannot bypass Astra's ceiling with slots disabled.
                (DpuDeploymentType::Bf4Astra, 0, 0, 1, 0, 40, false) => Fails,
                // Endpoint admission remains unusable without a provisioned VPC slot.
                (DpuDeploymentType::Bf4Astra, 0, 1, 0, 0, 126, false) => Fails,
                // Reservation overflow rejects before adding any topology commitment.
                (DpuDeploymentType::Bf4Astra, 1, 1, u32::MAX, 0, 126, false) => FailsWith(
                    "configuration error: DPF managed SF reservation exceeds u32".to_string()
                ),
                // A representable reservation must still reject overflow when Astra's base is added.
                (DpuDeploymentType::Bf4Astra, 0, 0, u32::MAX, 0, 126, false) => Fails,
            }
        );

        // All three settings stay zero; direct SF consumers must still fit GB200's fixed profile.
        let input = (DpuDeploymentType::Bf3Gb200, 0, 0, 0, 122, 126, true);
        let config = capacity_config(input)
            .build()
            .expect("zero-service compatibility fixture");
        for (direct_sf_count, exceeds_profile) in [
            // Seven chained SFs plus these consumers fill the physical profile exactly.
            (121, false),
            // One more direct consumer must fail even inside the legacy-reserve exception.
            (122, true),
        ] {
            // Extend the same complete service inventory through the public builder, preserving all chains.
            let mut services = config.services.clone();
            services.push(ServiceDefinition {
                interfaces: (0..direct_sf_count)
                    .map(|index| crate::ServiceInterface {
                        name: format!("direct{index}"),
                        network: "direct-sf".to_string(),
                    })
                    .collect(),
                service_nads: vec![ServiceNAD {
                    name: "direct-sf".to_string(),
                    bridge: Some("br-sfc".to_string()),
                    resource_type: ServiceNADResourceType::Sf,
                    ipam: Some(false),
                    mtu: Some(crate::SERVICE_VPC_MTU),
                }],
                ..ServiceDefinition::new("direct-sf-consumer", "repo", "chart", "1")
            });
            let result = capacity_config(input).services(services).build();

            // Check the managed-count boundary rather than treating shared reserve as managed demand.
            if exceeds_profile {
                let error = result
                    .expect_err("129 managed SFs must exceed the fixed profile")
                    .to_string();
                assert!(error.contains("requires PF_TOTAL_SF=129"), "{error}");
                assert!(error.contains("GB200 fixed profile"), "{error}");
            } else {
                let config = result.expect("128 managed SFs must fit");
                let resolved = resolve_initialization_inventory(&config, None)
                    .expect("validated inventory must resolve");
                assert_eq!(resolved.pf_total_sf, 128);
            }
        }

        // Additional direct SF consumers remain supported beside fixed slot DHCP listeners.
        for (deployment_type, expected_sf_total) in [
            // Generic BF4 fits its 28 base SFs, two slot SFs, and one direct SF in the legacy pool.
            (DpuDeploymentType::Bf4Generic, 31),
            // Astra adds both slot SFs and the direct consumer to its 40-SF base instead of using the generic pool.
            (DpuDeploymentType::Bf4Astra, 43),
        ] {
            let mut slot_config = capacity_config((deployment_type, 1, 0, 0, 31, 126, false))
                .build()
                .expect("one complete dormant slot");
            slot_config
                .services
                .iter_mut()
                .find(|service| service.name == DHCP_SERVER_SERVICE_NAME)
                .expect("slot configuration contains DHCP")
                .interfaces
                .push(crate::ServiceInterface {
                    name: "direct_dhcp_if".to_string(), // Distinct from the fixed slot listener.
                    network: "mybrsfc-dhcp".to_string(), // Known local SF NAD without a service chain.
                });

            // Check each profile's accepted total after adding the direct consumer.
            let resolved = resolve_initialization_inventory(&slot_config, None)
                .expect("an additional direct listener must fit its declared SF capacity");
            assert_eq!(
                resolved.pf_total_sf, expected_sf_total,
                "{deployment_type:?}"
            );
        }

        // Ordinary Astra DHCP/FMDS SF consumers are already committed by their service chains.
        let astra_input = (DpuDeploymentType::Bf4Astra, 0, 0, 0, 30, 126, false);
        let astra_config = capacity_config(astra_input)
            .build()
            .expect("Astra must accept already-chained DHCP and FMDS SF consumers");

        for (network, veth_shadow, expected_network, expected_sf_total) in [
            // A logical local SF reference adds one consumer outside the service chains.
            ("mybrsfc-dhcp", false, "mybrsfc-dhcp-bf4astra", 41),
            // A rendered local SF reference must reserve the same single SF.
            ("mybrsfc-dhcp-bf4astra", false, "mybrsfc-dhcp-bf4astra", 41),
            // A local Veth logical name takes precedence over another NAD's rendered SF name.
            (
                "mybrsfc-dhcp-bf4astra",
                true,
                "mybrsfc-dhcp-bf4astra-bf4astra",
                40,
            ),
            // A qualified local SF reference must reserve capacity in the target namespace.
            (
                "test-namespace/mybrsfc-dhcp-bf4astra",
                false,
                "test-namespace/mybrsfc-dhcp-bf4astra",
                41,
            ),
            // Qualified references stay literal even when a bare logical Veth name shadows the SF name.
            (
                "test-namespace/mybrsfc-dhcp-bf4astra",
                true,
                "test-namespace/mybrsfc-dhcp-bf4astra",
                41,
            ),
            // Another namespace's attachment has no local NAD type and must retain its literal reference.
            (
                "other-namespace/mybrsfc-dhcp-bf4astra",
                false,
                "other-namespace/mybrsfc-dhcp-bf4astra",
                40,
            ),
        ] {
            // Clone the complete inventory; the added listener's network is the variable under test.
            let mut services = astra_config.services.clone();
            let dhcp = services
                .iter_mut()
                .find(|service| service.name == DHCP_SERVER_SERVICE_NAME)
                .expect("complete fixture includes DHCP");
            dhcp.interfaces.push(crate::ServiceInterface {
                name: "direct_dhcp_if".to_string(), // Absent from the effective service chains.
                network: network.to_string(),       // Selects the logical or rendered attachment.
            });

            // This logical Veth name must shadow an unqualified literal SF CR name during reference resolution.
            if veth_shadow {
                dhcp.service_nads.push(ServiceNAD {
                    name: "mybrsfc-dhcp-bf4astra".to_string(), // Bare logical name, including for qualified references.
                    bridge: Some("br-sfc".to_string()),
                    resource_type: ServiceNADResourceType::Veth, // Does not consume SF capacity.
                    ipam: Some(false),
                    mtu: Some(crate::SERVICE_VPC_MTU),
                });
            }
            // The builder lacks a namespace; use the same namespace-aware resolver as SDK initialization.
            let config = capacity_config(astra_input)
                .services(services)
                .build()
                .expect("direct SF, Veth, and external references are supported");
            let resolved = resolve_initialization_inventory(&config, Some(TEST_NAMESPACE))
                .expect("the declared local SF demand must fit");

            // Local SF references add one SF; Veth and unclassified external references add none.
            assert_eq!(resolved.pf_total_sf, expected_sf_total, "{network}");

            // Capacity must agree with the network actually rendered for this listener.
            let suffix = deployment_cr_suffix(config.deployment_type);
            let nad_rename = service_nad_renames(&config.services, suffix);
            let dhcp = config
                .services
                .iter()
                .find(|service| service.name == DHCP_SERVER_SERVICE_NAME)
                .expect("complete fixture includes DHCP");
            let rendered = build_service_configuration(dhcp, TEST_NAMESPACE, suffix, &nad_rename);
            let listener = rendered
                .spec
                .interfaces
                .expect("DHCP interfaces exist")
                .into_iter()
                .find(|interface| interface.name == "direct_dhcp_if")
                .expect("direct listener is rendered");
            assert_eq!(listener.network, expected_network, "{network}");
        }
    }

    /// Verifies legacy managed endpoints cannot overcommit the unchanged SF pool.
    #[test]
    fn legacy_pf_total_sf_rejects_endpoint_overcommit() {
        let interfaces = build_effective_dpu_interfaces(16, None);

        scenarios!(
            run = |additional_managed_sf: u32| {
                calculate_pf_total_sf(
                    &interfaces,
                    None,
                    DEFAULT_PF_TOTAL_SF_RESERVED,
                    additional_managed_sf,
                )
                .map_err(drop)
            };

            "generated and additional endpoints fit" {
                2 => Yields(DEFAULT_PF_TOTAL_SF_RESERVED),
            }

            "additional endpoints overcommit the pool" {
                3 => Fails,
            }
        );
    }

    /// Verifies invalid SF arithmetic is rejected before it can become a wrapped NVConfig value.
    #[test]
    fn pf_total_sf_rejects_overflow() {
        // Any configured endpoint added to the maximum reserve must overflow.
        let topology = configured_topology();
        let interfaces = build_effective_dpu_interfaces(16, Some(&topology));

        // Configuration failure is preferable to emitting an unusable DPUFlavor.
        assert!(matches!(
            calculate_pf_total_sf(&interfaces, Some(&topology), u32::MAX, 0),
            Err(DpfError::ConfigError(_))
        ));
    }

    /// Verifies custom SDK inventories cannot exceed HBN's interface capacity.
    #[test]
    fn topology_rejects_more_than_thirty_two_hbn_interfaces() {
        // A valid topology selects endpoint-derived sizing; custom callers may supply their own
        // rendered interface vector, so the guard must validate that vector directly.
        let topology = configured_topology();
        let interfaces = vec![DpuServiceInterfaceTemplateDefinition {
            name: "oversized-hbn".to_string(),
            iface_type: DpuServiceInterfaceTemplateType::Physical,
            pf_id: 0,
            vf_id: 0,
            chained_svc_if: Some(
                (0..=MAX_HBN_SERVICE_INTERFACES)
                    .map(|index| (DOCA_HBN_SERVICE_NAME.to_string(), format!("hbn{index}_if")))
                    .collect(),
            ),
        }];

        // Rejecting during pure capacity resolution keeps the invalid inventory out of Kubernetes.
        assert!(matches!(
            calculate_pf_total_sf(
                &interfaces,
                Some(&topology),
                DEFAULT_PF_TOTAL_SF_RESERVED,
                0,
            ),
            Err(DpfError::ConfigError(message)) if message.contains("exceeding the supported maximum of 32")
        ));
    }

    /// Verifies baseline and fixed-xplane deployments reject a topology built for a different VF
    /// population, preventing profile-specific bypasses of the shared validation boundary.
    #[test]
    fn initialization_rejects_mismatched_topology_vf_count() {
        value_scenarios!(
            run = |deployment_type| {
                // Only the deployment profile varies. Scoped mode satisfies the fixed-xplane
                // prerequisite while the remaining defaults isolate the VF-count mismatch.
                let error = InitDpfResourcesConfigBuilder::default()
                    .deployment_scoped_service_interfaces(true)
                    .deployment_type(deployment_type)
                    .num_of_vfs(8)
                    .intercept_bridging(configured_topology())
                    .build()
                    .expect_err(
                        "a topology validated for 16 VFs must reject initialization for 8 VFs",
                    );
                match error {
                    DpfError::ConfigError(message) => {
                        message.contains("validated for num_of_vfs=16")
                            && message.contains("requested num_of_vfs=8")
                    }
                    error => panic!(
                        "unexpected topology mismatch error for {deployment_type:?}: {error}"
                    ),
                }
            };

            // The baseline case proves the shared VF-count invariant for an ordinary profile.
            "baseline deployment" {
                DpuDeploymentType::Bf3 => true,
            }

            // The fixed-xplane case proves Astra applies the shared topology VF-count invariant.
            "fixed-xplane deployment" {
                DpuDeploymentType::Bf4Astra => true,
            }
        );
    }

    /// Verifies Astra reports every externally owned OVS namespace collision because accepting one
    /// could bind a topology-selected endpoint to fixed xplane, Weave, or autogenerated patch state.
    #[test]
    fn astra_initialization_rejects_reserved_ovs_name_collisions() {
        value_scenarios!(
            run = |(bridge, patch_port)| {
                // Validate one selected PF through the public initialization-config boundary.
                let result = DpfInterceptBridging::new(
                    vec![DpfInterceptBridge::new(
                        DpfInterfaceIdentity {
                            controller_id: 2,
                            pf_id: 3,
                            vf_id: None,
                        },
                        bridge,
                        patch_port,
                    )],
                    16,
                )
                .and_then(|topology| {
                    InitDpfResourcesConfigBuilder::default()
                        .deployment_scoped_service_interfaces(true)
                        .deployment_type(DpuDeploymentType::Bf4Astra)
                        .intercept_bridging(topology)
                        .build()
                });
                match result {
                    Ok(_) => None,
                    Err(DpfError::ConfigError(message)) => Some(message),
                    Err(error) => panic!("unexpected Astra validation error: {error}"),
                }
            };

            "ordinary intercept names" {
                // Names outside externally managed Astra namespaces remain available.
                ("br-host", "p-host") => None,
            }

            "similar autogenerated name with a short hash" {
                // Only the exact eight-character DPF suffix is reserved.
                ("br-host", "p_brxplane_to_brsfc_0123abc") => None,
            }

            "Astra aggregate xplane bridge" {
                // The shared xplane bridge cannot also become an intermediate intercept bridge.
                ("br-xplane", "p-host") => Some(
                    "OVS name br-xplane for intermediate bridge on DPF intercept-bridging interface c2pf3 conflicts with BF4 Astra aggregate xplane bridge".to_string()
                ),
            }

            "Astra rail bridge as a patch port" {
                // OVS bridge names keep their physical case, which intercept patch names reject.
                ("br-host", "brcx-A56") => Some(
                    "DPF intercept bridging patch port name \"brcx-A56\" for interface c2pf3 must be non-empty, start with a lowercase ASCII letter, and contain only lowercase ASCII letters, digits, hyphens, or underscores".to_string()
                ),
            }

            "Weave DHCP bridge as a patch port" {
                // Weave DHCP names are already rejected by the lowercase intercept-name contract.
                ("br-host", "br-dhcp-A56") => Some(
                    "DPF intercept bridging patch port name \"br-dhcp-A56\" for interface c2pf3 must be non-empty, start with a lowercase ASCII letter, and contain only lowercase ASCII letters, digits, hyphens, or underscores".to_string()
                ),
            }

            "Weave drop bridge as a patch port" {
                // Weave drop names are already rejected by the lowercase intercept-name contract.
                ("br-host", "br-drop-A56") => Some(
                    "DPF intercept bridging patch port name \"br-drop-A56\" for interface c2pf3 must be non-empty, start with a lowercase ASCII letter, and contain only lowercase ASCII letters, digits, hyphens, or underscores".to_string()
                ),
            }

            "DPF-generated rail peer port" {
                // The uppercase generated peer port fails syntax validation before ownership checks.
                ("br-host", "p_brcxA56_to_brsfc_0123abcd") => Some(
                    "DPF intercept bridging patch port name \"p_brcxA56_to_brsfc_0123abcd\" for interface c2pf3 must be non-empty, start with a lowercase ASCII letter, and contain only lowercase ASCII letters, digits, hyphens, or underscores".to_string()
                ),
            }

            "DPF-generated rail local port" {
                // This uppercase peer name is rejected before a local patch name is generated.
                ("br-host", "brcxA56_0123abcd") => Some(
                    "DPF intercept bridging patch port name \"brcxA56_0123abcd\" for interface c2pf3 must be non-empty, start with a lowercase ASCII letter, and contain only lowercase ASCII letters, digits, hyphens, or underscores".to_string()
                ),
            }

            "DPF-generated aggregate peer port" {
                // The aggregate-side autogenerated orientation is independent of rail group names.
                ("br-host", "p_brxplane_to_brsfc_0123abcd") => Some(
                    "OVS name p_brxplane_to_brsfc_0123abcd for peer patch port on DPF intercept-bridging interface c2pf3 conflicts with DPF-generated BF4 Astra aggregate patch port".to_string()
                ),
            }

            "DPF-generated aggregate local port" {
                // The topology's local-name derivation must also reserve the br-sfc-side orientation.
                ("br-host", "brxplane_0123abcd") => Some(
                    "OVS name p_brsfc_to_brxplane_0123abcd for DPF-generated local patch port on DPF intercept-bridging interface c2pf3 conflicts with DPF-generated BF4 Astra aggregate patch port".to_string()
                ),
            }
        );
    }

    /// Verifies generic and Astra callers cannot diverge from their authoritative topology.
    /// Astra is distinct because its canonical projection also appends fixed patch interfaces.
    #[test]
    fn initialization_rejects_mismatched_topology_interface_projection() {
        value_scenarios!(
            run = |(deployment_type, expected_count)| {
                let topology = configured_topology();
                // Build the complete projection so every untouched field remains canonical.
                let mut interfaces = build_deployment_dpu_interfaces(
                    deployment_type,
                    crate::DEFAULT_DPU_NUM_OF_VFS,
                    Some(&topology),
                );
                // Corrupt only p1 to exercise ordered canonical-projection validation.
                interfaces[1].name = "unexpected".to_string();
                let config = InitDpfResourcesConfigBuilder::default()
                    .deployment_scoped_service_interfaces(matches!(
                        deployment_type,
                        DpuDeploymentType::Bf4Astra
                    ))
                    .deployment_type(deployment_type)
                    .intercept_bridging(topology)
                    // A non-empty custom inventory previously bypassed projection and could
                    // diverge from the Patch-backed HBN endpoints used to generate the DHCP ACL.
                    .interfaces(interfaces);

                matches!(
                    config.build(),
                    Err(DpfError::ConfigError(message))
                        if message.contains(
                            "first differing interface: received unexpected, expected p1"
                        ) && message.contains(&format!(
                            "received {expected_count} interfaces, expected {expected_count}"
                        ))
                )
            };
            "generic topology projection" {
                // Retain the shared check on the smallest four-interface projection.
                (DpuDeploymentType::Bf3, 4) => true,
            }

            "Astra topology projection" {
                // Fixed patch interfaces must remain validated instead of reviving the old bypass.
                (DpuDeploymentType::Bf4Astra, 20) => true,
            }
        );
    }

    /// Verifies callers may still provide the canonical topology projection explicitly.
    #[test]
    fn initialization_accepts_matching_topology_interface_projection() {
        let topology = configured_topology();
        let interfaces =
            build_effective_dpu_interfaces(crate::DEFAULT_DPU_NUM_OF_VFS, Some(&topology));
        let config = InitDpfResourcesConfigBuilder::default()
            .intercept_bridging(topology)
            .interfaces(interfaces.clone())
            .build()
            .expect("canonical custom topology projection must be accepted");

        assert_eq!(config.interfaces, interfaces);
    }

    /// Verifies explicit Astra inventories are augmented without changing non-Astra callers.
    #[test]
    fn initialization_augments_explicit_astra_interface_projection_only() {
        let base_interfaces = build_dpu_interfaces_vec();
        let astra_config = InitDpfResourcesConfigBuilder::default()
            .deployment_scoped_service_interfaces(true)
            .deployment_type(DpuDeploymentType::Bf4Astra)
            .interfaces(base_interfaces.clone())
            .build()
            .expect("explicit Astra inventory must be accepted");
        let astra_resolved = resolve_initialization_inventory(&astra_config, None)
            .expect("explicit Astra inventory must resolve");

        assert_eq!(
            &astra_resolved.interfaces.as_ref()[..base_interfaces.len()],
            base_interfaces.as_slice()
        );
        assert_eq!(
            astra_resolved.interfaces.len(),
            base_interfaces.len() + build_astra_patch_dpu_interfaces_vec().len()
        );
        assert!(
            astra_resolved
                .interfaces
                .iter()
                .any(|interface| interface.name == "p-brcx-a56-to-br-sfc")
        );
        assert!(
            astra_resolved
                .interfaces
                .iter()
                .any(|interface| interface.name == "p-br-xplane-a16-to-br-sfc")
        );

        let bf4_config = InitDpfResourcesConfigBuilder::default()
            .deployment_type(DpuDeploymentType::Bf4Generic)
            .interfaces(base_interfaces.clone())
            .build()
            .expect("explicit BF4 inventory must be accepted unchanged");
        assert_eq!(bf4_config.interfaces, base_interfaces);
    }

    /// Astra's NICo-owned patch names cannot be rebound by a direct SDK caller.
    #[test]
    fn initialization_rejects_conflicting_astra_patch_interface() {
        let mut interfaces = build_dpu_interfaces_vec();
        interfaces.push(DpuServiceInterfaceTemplateDefinition {
            name: "p-brcx-a56-to-br-sfc".to_string(),
            iface_type: DpuServiceInterfaceTemplateType::Physical,
            pf_id: 0,
            vf_id: 0,
            chained_svc_if: None,
        });
        let config = InitDpfResourcesConfigBuilder::default()
            .deployment_scoped_service_interfaces(true)
            .deployment_type(DpuDeploymentType::Bf4Astra)
            .interfaces(interfaces);

        assert!(matches!(
            config.build(),
            Err(DpfError::ConfigError(message))
                if message.contains("p-brcx-a56-to-br-sfc")
                    && message.contains("reserved")
        ));
    }

    /// Verifies topology-free Astra resolves to exactly 40 SFs and ignores the BF3/generic reserve,
    /// because either value changing would alter its immutable flavor template.
    #[test]
    fn astra_pf_total_sf_ignores_site_reserve() {
        let config = InitDpfResourcesConfigBuilder::default()
            .deployment_scoped_service_interfaces(true)
            .deployment_type(DpuDeploymentType::Bf4Astra)
            // A value that would overflow if Astra incorrectly treated this as additional SF
            // capacity proves the reserve is not part of Astra's calculation.
            .pf_total_sf_reserved(u32::MAX)
            .build()
            .expect("Astra capacity must not consume the BF3/generic SF reserve");
        let resolved = resolve_initialization_inventory(&config, None)
            .expect("Astra initialization must resolve");

        // The independently pinned inventory has 28 endpoints; Weave consumes eight and headroom four.
        assert_eq!(resolved.pf_total_sf, 40);
    }

    /// Verifies the public initialization boundary rejects unsupported hardware VF populations.
    #[test]
    fn initialization_rejects_hardware_vf_count_above_platform_limit() {
        // Direct SDK callers do not pass through api-core configuration deserialization.
        let config =
            InitDpfResourcesConfigBuilder::default().num_of_vfs(MAX_BLUEFIELD_VFS_PER_PF + 1);

        // Pure preflight runs before the SDK writes its shared BMC Secret.
        assert!(matches!(
            config.build(),
            Err(DpfError::ConfigError(message)) if message.contains("num_of_vfs must be <= 126")
        ));
    }

    /// Verifies Patch CR serialization follows the installed controller contract.
    #[test]
    fn configured_interface_serializes_one_dpf_owned_patch() {
        // Select the configured PF from the shared effective inventory.
        let topology = configured_topology();
        let interfaces = build_effective_dpu_interfaces(16, Some(&topology));
        let configured_pf = interfaces
            .iter()
            .find(|interface| interface.name == "c2pf3")
            .expect("configured PF interface must exist");

        // Patch serialization owns only the peer pair and omits optional caller metadata such as
        // `peerExternalIDs`.
        let cr = build_service_interface(configured_pf, TEST_NAMESPACE);
        let spec = &cr.spec.template.spec.template.spec;
        let patch = spec.patch.as_ref().expect("Patch definition must be set");
        assert_eq!(patch.peer_bridge, "br-pf3");
        assert_eq!(patch.peer_patch_name.as_deref(), Some("p-pf3"));
        assert!(patch.peer_external_i_ds.is_none());
        assert!(spec.pf.is_none() && spec.vf.is_none() && spec.physical.is_none());
    }

    /// Verifies Astra's static CX patch interfaces serialize the installed controller contract.
    #[test]
    fn astra_inventory_serializes_cx_and_xplane_patches() {
        let interfaces = build_astra_dpu_interfaces_vec();
        let by_name = |name: &str| {
            interfaces
                .iter()
                .find(|interface| interface.name == name)
                .unwrap_or_else(|| panic!("Astra interface {name} must exist"))
        };

        let cx = build_service_interface(by_name("p-brcx-a56-to-br-sfc"), TEST_NAMESPACE);
        let cx_patch = cx.spec.template.spec.template.spec.patch.as_ref().unwrap();
        assert_eq!(cx_patch.peer_bridge, "brcx-A56");
        assert!(cx_patch.peer_patch_name.is_none());
        assert!(cx_patch.peer_external_i_ds.is_none());

        let xplane = build_service_interface(by_name("p-br-xplane-a16-to-br-sfc"), TEST_NAMESPACE);
        let xplane_patch = xplane
            .spec
            .template
            .spec
            .template
            .spec
            .patch
            .as_ref()
            .unwrap();
        assert_eq!(xplane_patch.peer_bridge, "br-xplane");
        assert!(xplane_patch.peer_patch_name.is_none());
        assert_eq!(
            xplane_patch.peer_external_i_ds.as_ref(),
            Some(&BTreeMap::from([
                ("xplane".to_string(), "true".to_string()),
                ("xplane-group-id".to_string(), "A16".to_string()),
                ("xplane-downlink".to_string(), "patch".to_string()),
            ]))
        );
    }

    fn already_exists_error(name: &str) -> DpfError {
        DpfError::KubeError(kube::Error::Api(Box::new(
            kube::core::Status::failure(&format!("{name} already exists"), "AlreadyExists")
                .with_code(409),
        )))
    }

    /// Builds the Kubernetes response returned for an already absent resource.
    fn not_found_error(name: &str) -> DpfError {
        DpfError::KubeError(kube::Error::Api(Box::new(
            kube::core::Status::failure(&format!("{name} was not found"), "NotFound")
                .with_code(404),
        )))
    }

    const TEST_NAMESPACE: &str = "test-namespace";

    #[test]
    fn otelcol_depends_on_includes_dts() {
        // Regression: otelcol templates its DTS scrape target from
        // `{{ (index .Services "dts").Name }}`. That lookup only resolves when
        // dts is declared as a dependency of the otelcol service, otherwise the
        // rendered target host is `carbide-dpf-cluster--doca-telemetry` (empty
        // name) and DTS metrics never get scraped.
        let svc = |name: &str| ServiceDefinition::new(name, "repo", "chart", "1.0.0");
        let services = vec![
            svc(OTEL_COLLECTOR_SERVICE_NAME),
            svc(DTS_SERVICE_NAME),
            svc(DPU_AGENT_SERVICE_NAME),
            svc(FMDS_SERVICE_NAME),
        ];

        let deployment = build_deployment(
            &services,
            "dep",
            &DpuProvisioningSource::Bfb("bfb".to_string()),
            "flavor",
            TEST_NAMESPACE,
            &[],
            BTreeMap::new(),
            DpuDeploymentType::Bf3,
        );

        let otel = deployment
            .spec
            .services
            .get(OTEL_COLLECTOR_SERVICE_NAME)
            .expect("otelcol service present");
        let deps: Vec<&str> = otel
            .depends_on
            .as_ref()
            .expect("otelcol should declare dependencies")
            .iter()
            .map(|d| d.name.as_str())
            .collect();

        assert!(
            deps.contains(&DTS_SERVICE_NAME),
            "otelcol must depend on dts so its scrape target resolves; got {deps:?}"
        );
        // The previously-working dependencies must remain.
        assert!(deps.contains(&DPU_AGENT_SERVICE_NAME));
        assert!(deps.contains(&FMDS_SERVICE_NAME));
    }

    /// Service/NAD CR names are suffixed per deployment so BF3 and BF4 don't
    /// overwrite each other, but BF3 keeps its original (unsuffixed) names so
    /// existing clusters are untouched. The logical `deploymentServiceName` and
    /// the DPUDeployment `services` map keys are never suffixed.
    #[test]
    fn service_cr_names_suffix_only_non_bf3() {
        let svc = ServiceDefinition::new(DOCA_HBN_SERVICE_NAME, "repo", "chart", "1.0.5");

        let bf3_suffix = deployment_cr_suffix(DpuDeploymentType::Bf3);
        let bf3_gb200_suffix = deployment_cr_suffix(DpuDeploymentType::Bf3Gb200);
        let bf4_suffix = deployment_cr_suffix(DpuDeploymentType::Bf4Generic);

        // BF3: CR name unchanged.
        let bf3 = build_service_template(&svc, TEST_NAMESPACE, bf3_suffix);
        assert_eq!(bf3.metadata.name.as_deref(), Some(DOCA_HBN_SERVICE_NAME));
        assert_eq!(bf3.spec.deployment_service_name, DOCA_HBN_SERVICE_NAME);

        // GB200 BF3: separate CR name while retaining the same logical service name.
        let bf3_gb200 = build_service_template(&svc, TEST_NAMESPACE, bf3_gb200_suffix);
        assert_eq!(
            bf3_gb200.metadata.name.as_deref(),
            Some("doca-hbn-bf3gb200")
        );
        assert_eq!(
            bf3_gb200.spec.deployment_service_name,
            DOCA_HBN_SERVICE_NAME
        );

        // BF4: CR name suffixed, logical name unchanged.
        let bf4 = build_service_template(&svc, TEST_NAMESPACE, bf4_suffix);
        assert_eq!(
            bf4.metadata.name.as_deref(),
            Some("doca-hbn-bf4generic"),
            "BF4 service CRs must be suffixed to avoid overwriting BF3"
        );
        assert_eq!(bf4.spec.deployment_service_name, DOCA_HBN_SERVICE_NAME);

        // The DPUDeployment map key stays the logical name; the template/config
        // references point at the per-deployment CR name.
        let services = vec![svc];
        let bf4_deployment = build_deployment(
            &services,
            "dep",
            &DpuProvisioningSource::Bfb("bfb".to_string()),
            "flavor",
            TEST_NAMESPACE,
            &[],
            BTreeMap::new(),
            DpuDeploymentType::Bf4Generic,
        );
        let entry = bf4_deployment
            .spec
            .services
            .get(DOCA_HBN_SERVICE_NAME)
            .expect("map key is the logical service name");
        assert_eq!(
            entry.service_template.as_deref(),
            Some("doca-hbn-bf4generic")
        );
        assert_eq!(
            entry.service_configuration.as_deref(),
            Some("doca-hbn-bf4generic")
        );
    }

    #[test]
    fn deployment_type_controls_cr_suffix_and_astra_enablement() {
        value_scenarios!(
            run = |deployment_type| {
                let deployment = build_deployment(
                    &[],
                    "deployment",
                    &DpuProvisioningSource::Bfb("bfb".to_string()),
                    "flavor",
                    TEST_NAMESPACE,
                    &[],
                    BTreeMap::new(),
                    deployment_type,
                );
                (
                    deployment_cr_suffix(deployment_type),
                    deployment.spec.dpus.astra_enabled,
                )
            };
            "BF3 preserves unsuffixed resource names" {
                DpuDeploymentType::Bf3 => ("", None),
            }

            "GB200 BF3 uses its deployment suffix" {
                DpuDeploymentType::Bf3Gb200 => ("bf3gb200", None),
            }

            "generic BF4 uses its deployment suffix" {
                DpuDeploymentType::Bf4Generic => ("bf4generic", None),
            }

            "Astra BF4 uses its deployment suffix and enables Astra" {
                DpuDeploymentType::Bf4Astra => ("bf4astra", Some(true)),
            }
        );
    }

    #[test]
    fn deployment_defaults() {
        let deployment = build_deployment(
            &[],
            "deployment",
            &DpuProvisioningSource::Bfb("bfb".to_string()),
            "flavor",
            TEST_NAMESPACE,
            &[],
            BTreeMap::new(),
            DpuDeploymentType::Bf3,
        );

        assert_eq!(deployment.spec.revision_history_limit, Some(1000));
        assert_eq!(deployment.spec.dpus.secure_boot, Some(false));
        assert_eq!(
            serde_json::to_value(deployment).unwrap()["spec"]["dpus"]["secureBoot"],
            false,
        );
    }

    #[derive(Clone, Default)]
    struct SdkMock {
        clusters: Arc<RwLock<BTreeMap<String, crate::crds::dpuclusters_generated::DPUCluster>>>,
        observer_clients: Arc<RwLock<BTreeMap<String, kube::Client>>>,
        observer_requests: Arc<RwLock<Vec<crate::types::DpuClusterIdentity>>>,
        devices: Arc<RwLock<BTreeMap<String, DPUDevice>>>,
        nodes: Arc<RwLock<BTreeMap<String, DPUNode>>>,
        dpus: Arc<RwLock<BTreeMap<String, DPU>>>,
        flavors: Arc<RwLock<BTreeMap<String, DPUFlavor>>>,
        flavor_templates: Arc<RwLock<BTreeMap<String, DPUFlavorTemplate>>>,
        services: Arc<RwLock<BTreeMap<String, DPUService>>>,
        service_interfaces: Arc<RwLock<BTreeMap<String, DPUServiceInterface>>>,
        service_chains: Arc<RwLock<BTreeMap<String, DPUServiceChain>>>,
        chain_list_client: Arc<RwLock<Option<kube::Client>>>,
        chain_patch_requests: Arc<RwLock<Vec<serde_json::Value>>>,
        chain_patch_error: Arc<RwLock<Option<DpfError>>>,
        service_patch: Arc<RwLock<Option<(String, String, serde_json::Value)>>>,
        service_delete_preconditions: Arc<RwLock<Option<(String, String, DpfDeletePreconditions)>>>,
        service_interface_delete_preconditions:
            Arc<RwLock<Option<(String, String, DpfDeletePreconditions)>>>,
        service_chain_delete_preconditions:
            Arc<RwLock<Option<(String, String, DpfDeletePreconditions)>>>,
        node_patches: Arc<RwLock<Vec<serde_json::Value>>>,
        dpu_delete_error: Arc<RwLock<Option<DpfError>>>,
    }

    impl SdkMock {
        fn new() -> Self {
            Self::default()
        }

        fn key<T: Resource>(r: &T) -> String {
            format!(
                "{}/{}",
                r.meta().namespace.as_deref().unwrap_or(""),
                r.meta().name.as_deref().unwrap_or("")
            )
        }

        fn ns_key(ns: &str, name: &str) -> String {
            format!("{}/{}", ns, name)
        }

        /// Applies an RFC 6902 patch to an in-memory CR and returns the resulting observation.
        /// Mirroring apiserver patch application keeps SDK tests honest about response-based
        /// convergence.
        fn patch_resource<T>(
            resources: &RwLock<BTreeMap<String, T>>,
            key: String,
            kind: &'static str,
            patch: serde_json::Value,
        ) -> Result<T, DpfError>
        where
            T: Clone + serde::Serialize + serde::de::DeserializeOwned,
        {
            let mut resources = resources.write().unwrap();
            let resource = resources
                .get(&key)
                .cloned()
                .ok_or_else(|| DpfError::not_found(kind, &key))?;
            let mut document = serde_json::to_value(resource).unwrap();
            let patch = serde_json::from_value::<json_patch::Patch>(patch).unwrap();
            json_patch::patch(&mut document, &patch).unwrap();
            let resource: T = serde_json::from_value(document).unwrap();
            resources.insert(key, resource.clone());
            Ok(resource)
        }

        /// Matches one label equality selector so SDK mock lists mirror Kubernetes filtering.
        fn matches_selector<T: Resource>(resource: &T, selector: Option<&str>) -> bool {
            let Some(selector) = selector else {
                return true;
            };
            let Some((key, value)) = selector.split_once('=') else {
                return false;
            };
            resource
                .meta()
                .labels
                .as_ref()
                .and_then(|labels| labels.get(key))
                .is_some_and(|label| label == value)
        }
    }

    #[async_trait]
    impl DpuServiceRepository for SdkMock {
        async fn list_by_selector(
            &self,
            ns: &str,
            selector: &str,
        ) -> Result<Vec<DPUService>, DpfError> {
            Ok(DpuServiceRepository::list(self, ns)
                .await?
                .into_iter()
                .filter(|service| Self::matches_selector(service, Some(selector)))
                .collect())
        }

        async fn get(&self, name: &str, ns: &str) -> Result<Option<DPUService>, DpfError> {
            Ok(self
                .services
                .read()
                .unwrap()
                .get(&Self::ns_key(ns, name))
                .cloned())
        }

        async fn list(&self, ns: &str) -> Result<Vec<DPUService>, DpfError> {
            Ok(self
                .services
                .read()
                .unwrap()
                .iter()
                .filter(|(key, _)| key.starts_with(&format!("{ns}/")))
                .map(|(_, service)| service.clone())
                .collect())
        }

        async fn create(&self, service: &DPUService) -> Result<DPUService, DpfError> {
            let key = Self::key(service);
            let mut services = self.services.write().unwrap();
            if services.contains_key(&key) {
                return Err(already_exists_error(
                    service.meta().name.as_deref().unwrap_or(""),
                ));
            }
            // Model metadata assigned by Kubernetes so SDK tests distinguish the response from
            // the submitted resource.
            let mut created = service.clone();
            created.metadata.uid = Some("created-service-uid".to_string());
            created.metadata.resource_version = Some("1".to_string());
            services.insert(key, created.clone());
            Ok(created)
        }

        async fn patch(
            &self,
            name: &str,
            ns: &str,
            patch: serde_json::Value,
        ) -> Result<DPUService, DpfError> {
            *self.service_patch.write().unwrap() =
                Some((name.to_string(), ns.to_string(), patch.clone()));
            Self::patch_resource(&self.services, Self::ns_key(ns, name), "DPUService", patch)
        }

        async fn delete(&self, name: &str, ns: &str) -> Result<(), DpfError> {
            self.services
                .write()
                .unwrap()
                .remove(&Self::ns_key(ns, name));
            Ok(())
        }

        async fn delete_if_current(
            &self,
            name: &str,
            ns: &str,
            preconditions: &DpfDeletePreconditions,
        ) -> Result<(), DpfError> {
            // This in-memory repository has no apiserver race, so conditional deletion shares
            // the same observable behavior as its unconditional test helper.
            *self.service_delete_preconditions.write().unwrap() =
                Some((name.to_string(), ns.to_string(), preconditions.clone()));
            <Self as DpuServiceRepository>::delete(self, name, ns).await
        }
    }

    #[async_trait]
    impl DpuServiceInterfaceRepository for SdkMock {
        async fn get(&self, name: &str, ns: &str) -> Result<Option<DPUServiceInterface>, DpfError> {
            Ok(self
                .service_interfaces
                .read()
                .unwrap()
                .get(&Self::ns_key(ns, name))
                .cloned())
        }

        async fn list(
            &self,
            ns: &str,
            label_selector: Option<&str>,
        ) -> Result<Vec<DPUServiceInterface>, DpfError> {
            Ok(self
                .service_interfaces
                .read()
                .unwrap()
                .iter()
                .filter(|(key, interface)| {
                    key.starts_with(&format!("{ns}/"))
                        && Self::matches_selector(*interface, label_selector)
                })
                .map(|(_, interface)| interface.clone())
                .collect())
        }

        async fn apply(
            &self,
            interface: &DPUServiceInterface,
        ) -> Result<DPUServiceInterface, DpfError> {
            self.service_interfaces
                .write()
                .unwrap()
                .insert(Self::key(interface), interface.clone());
            Ok(interface.clone())
        }

        async fn create(
            &self,
            interface: &DPUServiceInterface,
        ) -> Result<DPUServiceInterface, DpfError> {
            let key = Self::key(interface);
            let mut interfaces = self.service_interfaces.write().unwrap();
            if interfaces.contains_key(&key) {
                return Err(already_exists_error(
                    interface.meta().name.as_deref().unwrap_or(""),
                ));
            }
            interfaces.insert(key, interface.clone());
            Ok(interface.clone())
        }

        async fn patch(
            &self,
            name: &str,
            ns: &str,
            patch: serde_json::Value,
        ) -> Result<DPUServiceInterface, DpfError> {
            Self::patch_resource(
                &self.service_interfaces,
                Self::ns_key(ns, name),
                "DPUServiceInterface",
                patch,
            )
        }

        async fn delete(&self, name: &str, ns: &str) -> Result<(), DpfError> {
            self.service_interfaces
                .write()
                .unwrap()
                .remove(&Self::ns_key(ns, name));
            Ok(())
        }

        async fn delete_if_current(
            &self,
            name: &str,
            ns: &str,
            preconditions: &DpfDeletePreconditions,
        ) -> Result<(), DpfError> {
            *self.service_interface_delete_preconditions.write().unwrap() =
                Some((name.to_string(), ns.to_string(), preconditions.clone()));
            <Self as DpuServiceInterfaceRepository>::delete(self, name, ns).await
        }
    }

    #[async_trait]
    impl DpuServiceChainRepository for SdkMock {
        async fn get(&self, name: &str, ns: &str) -> Result<Option<DPUServiceChain>, DpfError> {
            Ok(self
                .service_chains
                .read()
                .unwrap()
                .get(&Self::ns_key(ns, name))
                .cloned())
        }

        async fn list(
            &self,
            ns: &str,
            label_selector: Option<&str>,
        ) -> Result<Vec<DPUServiceChain>, DpfError> {
            // Use the real management reader when a test must hold an HTTP response pending.
            let client = self
                .chain_list_client
                .read()
                .expect("chain list client")
                .clone();
            if let Some(client) = client {
                return DpuServiceChainRepository::list(
                    &crate::KubeRepository::with_client(client),
                    ns,
                    label_selector,
                )
                .await;
            }
            Ok(self
                .service_chains
                .read()
                .unwrap()
                .iter()
                .filter(|(key, chain)| {
                    key.starts_with(&format!("{ns}/"))
                        && Self::matches_selector(*chain, label_selector)
                })
                .map(|(_, chain)| chain.clone())
                .collect())
        }

        /// Assigns and stores a chain UID and resource version so stamp tests use a POST observation.
        async fn create(&self, chain: &DPUServiceChain) -> Result<DPUServiceChain, DpfError> {
            let key = Self::key(chain);
            let mut chains = self.service_chains.write().unwrap();
            if chains.contains_key(&key) {
                return Err(already_exists_error(
                    chain.meta().name.as_deref().unwrap_or(""),
                ));
            }
            // Assign creation metadata before retaining the chain for later stamp and repair requests.
            let mut created = chain.clone();
            created.metadata.uid = Some(format!(
                "uid-{}",
                chain.metadata.name.as_deref().expect("chain name")
            ));
            created.metadata.resource_version = Some("1".to_owned());
            chains.insert(key, created.clone());
            Ok(created)
        }

        /// Records chain PATCHes and consumes one injected error so later calls can exercise stamp repair.
        async fn patch(
            &self,
            name: &str,
            ns: &str,
            patch: serde_json::Value,
        ) -> Result<DPUServiceChain, DpfError> {
            // Record failed attempts as well as accepted writes so recovery tests can count every PATCH.
            self.chain_patch_requests
                .write()
                .unwrap()
                .push(patch.clone());
            // Consume the injected failure once so a later repair can reach the retained chain.
            if let Some(error) = self.chain_patch_error.write().unwrap().take() {
                return Err(error);
            }
            // Apply successful writes to retained state so a fresh GET can verify the repaired chain.
            Self::patch_resource(
                &self.service_chains,
                Self::ns_key(ns, name),
                "DPUServiceChain",
                patch,
            )
        }

        async fn delete_if_current(
            &self,
            name: &str,
            ns: &str,
            preconditions: &DpfDeletePreconditions,
        ) -> Result<(), DpfError> {
            *self.service_chain_delete_preconditions.write().unwrap() =
                Some((name.to_string(), ns.to_string(), preconditions.clone()));
            self.service_chains
                .write()
                .unwrap()
                .remove(&Self::ns_key(ns, name));
            Ok(())
        }
    }

    #[async_trait]
    impl crate::repository::DpuDeviceRepository for SdkMock {
        async fn get(&self, name: &str, ns: &str) -> Result<Option<DPUDevice>, DpfError> {
            Ok(self
                .devices
                .read()
                .unwrap()
                .get(&Self::ns_key(ns, name))
                .cloned())
        }
        async fn list(&self, ns: &str) -> Result<Vec<DPUDevice>, DpfError> {
            Ok(self
                .devices
                .read()
                .unwrap()
                .iter()
                .filter(|(k, _)| k.starts_with(&format!("{}/", ns)))
                .map(|(_, v)| v.clone())
                .collect())
        }
        async fn create(&self, d: &DPUDevice) -> Result<DPUDevice, DpfError> {
            let key = Self::key(d);
            let mut devices = self.devices.write().unwrap();
            if devices.contains_key(&key) {
                return Err(already_exists_error(d.meta().name.as_deref().unwrap_or("")));
            }
            devices.insert(key, d.clone());
            Ok(d.clone())
        }
        async fn patch(
            &self,
            name: &str,
            ns: &str,
            patch: serde_json::Value,
        ) -> Result<(), DpfError> {
            let mut devices = self.devices.write().unwrap();
            let device = devices
                .get_mut(&Self::ns_key(ns, name))
                .ok_or_else(|| DpfError::not_found("DPUDevice", name))?;

            if let Some(values) = patch
                .pointer("/spec/values")
                .and_then(serde_json::Value::as_object)
            {
                device.spec.values = Some(
                    values
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                );
                return Ok(());
            }

            let Some(node_labels) = patch
                .pointer("/spec/cluster/nodeLabels")
                .and_then(serde_json::Value::as_object)
            else {
                return Ok(());
            };

            let cluster = device.spec.cluster.get_or_insert(DpuDeviceCluster {
                node_annotations: None,
                node_labels: None,
            });
            let labels = cluster.node_labels.get_or_insert_with(BTreeMap::new);
            for (key, value) in node_labels {
                if value.is_null() {
                    labels.remove(key);
                } else if let Some(value) = value.as_str() {
                    labels.insert(key.clone(), value.to_owned());
                }
            }
            Ok(())
        }
        async fn delete(&self, name: &str, ns: &str) -> Result<(), DpfError> {
            self.devices
                .write()
                .unwrap()
                .remove(&Self::ns_key(ns, name));
            Ok(())
        }
    }

    #[async_trait]
    impl crate::repository::DpuNodeRepository for SdkMock {
        async fn get(&self, name: &str, ns: &str) -> Result<Option<DPUNode>, DpfError> {
            Ok(self
                .nodes
                .read()
                .unwrap()
                .get(&Self::ns_key(ns, name))
                .cloned())
        }
        async fn list(&self, ns: &str) -> Result<Vec<DPUNode>, DpfError> {
            Ok(self
                .nodes
                .read()
                .unwrap()
                .iter()
                .filter(|(k, _)| k.starts_with(&format!("{}/", ns)))
                .map(|(_, v)| v.clone())
                .collect())
        }
        async fn create(&self, n: &DPUNode) -> Result<DPUNode, DpfError> {
            let key = Self::key(n);
            let mut nodes = self.nodes.write().unwrap();
            if nodes.contains_key(&key) {
                return Err(already_exists_error(n.meta().name.as_deref().unwrap_or("")));
            }
            nodes.insert(key, n.clone());
            Ok(n.clone())
        }
        async fn patch(
            &self,
            name: &str,
            ns: &str,
            patch: serde_json::Value,
        ) -> Result<(), DpfError> {
            self.node_patches.write().unwrap().push(patch.clone());

            if let Some(node) = self.nodes.write().unwrap().get_mut(&Self::ns_key(ns, name)) {
                if let Some(annos) = patch
                    .pointer("/metadata/annotations")
                    .and_then(|v| v.as_object())
                {
                    let node_annos = node.metadata.annotations.get_or_insert_with(BTreeMap::new);
                    for (k, v) in annos {
                        if v.is_null() {
                            node_annos.remove(k);
                        } else if let Some(s) = v.as_str() {
                            node_annos.insert(k.clone(), s.to_string());
                        }
                    }
                }
                if let Some(labels) = patch
                    .pointer("/metadata/labels")
                    .and_then(|v| v.as_object())
                {
                    let node_labels = node.metadata.labels.get_or_insert_with(BTreeMap::new);
                    for (k, v) in labels {
                        if v.is_null() {
                            node_labels.remove(k);
                        } else if let Some(s) = v.as_str() {
                            node_labels.insert(k.clone(), s.to_string());
                        }
                    }
                }
            }
            Ok(())
        }
        async fn delete(&self, name: &str, ns: &str) -> Result<(), DpfError> {
            self.nodes.write().unwrap().remove(&Self::ns_key(ns, name));
            Ok(())
        }
    }

    #[async_trait]
    impl crate::repository::DpuRepository for SdkMock {
        async fn get(&self, name: &str, ns: &str) -> Result<Option<DPU>, DpfError> {
            Ok(self
                .dpus
                .read()
                .unwrap()
                .get(&Self::ns_key(ns, name))
                .cloned())
        }
        async fn list(
            &self,
            ns: &str,
            _label_selector: Option<&str>,
        ) -> Result<Vec<DPU>, DpfError> {
            Ok(self
                .dpus
                .read()
                .unwrap()
                .iter()
                .filter(|(k, _)| k.starts_with(&format!("{}/", ns)))
                .map(|(_, v)| v.clone())
                .collect())
        }
        async fn patch_status(
            &self,
            _name: &str,
            _ns: &str,
            _patch: serde_json::Value,
        ) -> Result<(), DpfError> {
            Ok(())
        }
        async fn delete(&self, name: &str, ns: &str) -> Result<(), DpfError> {
            if let Some(error) = self.dpu_delete_error.write().unwrap().take() {
                return Err(error);
            }
            self.dpus.write().unwrap().remove(&Self::ns_key(ns, name));
            Ok(())
        }
        async fn delete_if_uid(&self, name: &str, ns: &str, uid: &str) -> Result<(), DpfError> {
            let current_uid = self
                .dpus
                .read()
                .unwrap()
                .get(&Self::ns_key(ns, name))
                .map(|dpu| dpu.metadata.uid.clone())
                .ok_or_else(|| not_found_error(name))?;
            if current_uid.as_deref() != Some(uid) {
                return Err(DpfError::InvalidState(format!(
                    "DPU {name} UID changed before deletion"
                )));
            }
            DpuRepository::delete(self, name, ns).await
        }
        fn watch<F, Fut>(
            &self,
            _ns: &str,
            _label_selector: Option<&str>,
            _handler: F,
        ) -> impl Future<Output = ()> + Send + 'static
        where
            F: Fn(Arc<DPU>) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = Result<(), DpfError>> + Send + 'static,
        {
            futures::future::pending()
        }
    }

    #[async_trait]
    impl crate::repository::K8sConfigRepository for SdkMock {
        async fn create_configmap(
            &self,
            _name: &str,
            _ns: &str,
            _data: BTreeMap<String, String>,
        ) -> Result<bool, DpfError> {
            Ok(true)
        }

        async fn get_configmap(
            &self,
            _name: &str,
            _ns: &str,
        ) -> Result<Option<BTreeMap<String, String>>, DpfError> {
            Ok(None)
        }
        async fn apply_configmap(
            &self,
            _name: &str,
            _ns: &str,
            _data: BTreeMap<String, String>,
        ) -> Result<(), DpfError> {
            Ok(())
        }
        async fn get_secret(
            &self,
            _name: &str,
            _ns: &str,
        ) -> Result<Option<BTreeMap<String, Vec<u8>>>, DpfError> {
            Ok(None)
        }
        async fn create_secret_if_absent(
            &self,
            _name: &str,
            _ns: &str,
            _data: BTreeMap<String, Vec<u8>>,
        ) -> Result<(), DpfError> {
            Ok(())
        }
    }

    #[async_trait]
    impl crate::repository::DpfOperatorConfigRepository for SdkMock {
        async fn get_version(&self, _: &str, _: &str) -> Result<String, DpfError> {
            Ok(crate::sdk::version::test_operator_version())
        }

        async fn get(
            &self,
            _name: &str,
            _ns: &str,
        ) -> Result<Option<crate::crds::dpfoperatorconfigs_generated::DPFOperatorConfig>, DpfError>
        {
            Ok(None)
        }

        async fn patch(&self, _: &str, _: &str, _: serde_json::Value) -> Result<(), DpfError> {
            Ok(())
        }
    }

    #[async_trait]
    impl DpuFlavorRepository for SdkMock {
        async fn get(&self, name: &str, ns: &str) -> Result<Option<DPUFlavor>, DpfError> {
            Ok(self
                .flavors
                .read()
                .unwrap()
                .get(&Self::ns_key(ns, name))
                .cloned())
        }
        async fn create(&self, f: &DPUFlavor) -> Result<DPUFlavor, DpfError> {
            let key = Self::key(f);
            let mut flavors = self.flavors.write().unwrap();
            if flavors.contains_key(&key) {
                return Err(already_exists_error(f.meta().name.as_deref().unwrap_or("")));
            }
            flavors.insert(key, f.clone());
            Ok(f.clone())
        }
    }

    #[async_trait]
    impl DpuFlavorTemplateRepository for SdkMock {
        async fn get(&self, name: &str, ns: &str) -> Result<Option<DPUFlavorTemplate>, DpfError> {
            Ok(self
                .flavor_templates
                .read()
                .unwrap()
                .get(&Self::ns_key(ns, name))
                .cloned())
        }
        async fn create(
            &self,
            template: &DPUFlavorTemplate,
        ) -> Result<DPUFlavorTemplate, DpfError> {
            let key = Self::key(template);
            let mut templates = self.flavor_templates.write().unwrap();
            if templates.contains_key(&key) {
                return Err(already_exists_error(
                    template.meta().name.as_deref().unwrap_or(""),
                ));
            }
            templates.insert(key, template.clone());
            Ok(template.clone())
        }
    }

    /// Rejects unidentified or excluded Nodes while retaining placement requirements, preventing
    /// cached Node labels from reconnecting a retired service chain.
    #[test]
    fn detached_chain_selector_fences_unidentified_and_excluded_nodes() {
        // Vary identity, exclusion and placement; other fields provide a complete chain definition.
        let retiring_dpu: carbide_uuid::machine::DpuMachineId =
            "fm100dsvstfujf6mis0gpsoi81tadmllicv7rqo4s7gc16gi0t2478672vg"
                .parse()
                .expect("valid retiring DPU ID");
        let sibling_dpu: carbide_uuid::machine::DpuMachineId =
            "fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng"
                .parse()
                .expect("valid sibling DPU ID");
        let cases = [
            // NotIn alone accepts missing identity, so Exists must reject the cached Node.
            ("missing identity", vec![retiring_dpu], None, true, false),
            // Fresh active placement remains selectable before any retirement.
            ("active DPU", vec![], Some(retiring_dpu), true, true),
            // An old placement label cannot override this DPU's committed exclusion.
            (
                "excluded DPU",
                vec![retiring_dpu],
                Some(retiring_dpu),
                true,
                false,
            ),
            // Retirement on one DPU must leave the same service eligible on another.
            (
                "unexcluded sibling",
                vec![retiring_dpu],
                Some(sibling_dpu),
                true,
                true,
            ),
            // Identity does not replace the existing slot placement requirement.
            (
                "missing placement",
                vec![retiring_dpu],
                Some(sibling_dpu),
                false,
                false,
            ),
        ];
        carbide_test_support::check_values(
            cases.into_iter().map(
                |(scenario, excluded_dpu_ids, node_identity, placed, expected)| {
                    carbide_test_support::Check {
                        scenario,
                        input: (excluded_dpu_ids, node_identity, placed),
                        expect: expected,
                    }
                },
            ),
            |(excluded_dpu_ids, node_identity, placed)| {
                // Selector inputs drive matching; other fields provide a complete checked chain.
                let chain = DetachedDpuServiceChainDefinition {
                    name: "chain".to_owned(),
                    namespace: TEST_NAMESPACE.to_owned(),
                    labels: BTreeMap::new(),
                    node_selector_labels: BTreeMap::from([(
                        "slot-placement".to_owned(),
                        "enabled".to_owned(),
                    )]), // Retain slot placement alongside identity.
                    excluded_dpu_ids, // Fence only these physical DPUs.
                    selector_version: None,
                    template_labels: BTreeMap::new(),
                    interface_selectors: vec![BTreeMap::from([(
                        "interface".to_owned(),
                        "service".to_owned(),
                    )])],
                    service_mtu: 9_000,
                };
                let mut labels = BTreeMap::new();
                if placed {
                    labels.insert("slot-placement".to_owned(), "enabled".to_owned());
                }
                if let Some(identity) = node_identity {
                    labels.insert(DPU_MACHINE_ID_LABEL.to_owned(), identity.to_string());
                }

                // Evaluate the checked CR's selector using Kubernetes label-matching semantics.
                let spec = detached_dpu_service_chain_spec(&chain)
                    .expect("convert checked chain specification");
                let selector: k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector =
                    serde_json::from_value(spec["template"]["spec"]["nodeSelector"].clone())
                        .expect("decode Node selector");
                let selector =
                    kube::core::Selector::try_from(selector).expect("valid Node selector");

                // Every placement and identity requirement must hold before a Node receives a chain.
                selector.matches(&labels)
            },
        );
    }

    /// Provides an owned chain definition so identity tests vary observed metadata and patch failures.
    fn registration_chain_definition() -> DetachedDpuServiceChainDefinition {
        DetachedDpuServiceChainDefinition {
            name: "registration-chain".to_owned(),
            namespace: TEST_NAMESPACE.to_owned(),
            labels: BTreeMap::from([("owner".to_owned(), "service".to_owned())]),
            node_selector_labels: BTreeMap::from([("slot".to_owned(), "enabled".to_owned())]),
            excluded_dpu_ids: Vec::new(),
            selector_version: None,
            template_labels: BTreeMap::from([("owner".to_owned(), "service".to_owned())]),
            interface_selectors: vec![
                BTreeMap::from([("interface".to_owned(), "service".to_owned())]),
                BTreeMap::from([("interface".to_owned(), "patch".to_owned())]),
            ],
            service_mtu: 9_000,
        }
    }

    /// Repairs a partially created chain after a transient stamp failure while retaining exclusions,
    /// so callers can recover without reopening the chain on a retiring DPU.
    #[tokio::test]
    async fn partial_chain_creation_retains_exclusions_until_uid_stamp_repair() {
        // Build independent SDK and repository state for the failed creation and subsequent repair.
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .expect("SDK");
        // Only the excluded DPU and selector version drive recovery; other fields supply a valid chain.
        let mut definition = registration_chain_definition();
        definition.excluded_dpu_ids = vec![
            "fm100dsvstfujf6mis0gpsoi81tadmllicv7rqo4s7gc16gi0t2478672vg"
                .parse()
                .expect("DPU ID"),
        ];
        definition.selector_version = Some(ConfigVersion::initial());
        // Fail the first stamp PATCH with a transient ServiceUnavailable response.
        *mock.chain_patch_error.write().unwrap() = Some(DpfError::KubeError(kube::Error::Api(
            kube::core::Status::failure("temporary unavailable", "ServiceUnavailable")
                .with_code(503)
                .boxed(),
        )));

        // Create through the SDK before checking the failed stamp result.
        let created = sdk.create_detached_dpu_service_chain(&definition).await;
        assert!(
            matches!(created, Err(DpfError::KubeError(kube::Error::Api(status))) if status.code == 503)
        );
        let partial = sdk
            .get_detached_dpu_service_chain(&definition.name)
            .await
            .expect("read partial creation")
            .expect("created chain persists");

        // Failed stamping must retain the exclusion while leaving the missing UID stamp observable.
        let selector = partial
            .spec
            .pointer("/template/spec/nodeSelector")
            .expect("selector")
            .clone();
        assert!(
            selector["matchExpressions"]
                .as_array()
                .expect("expressions")
                .iter()
                .any(|expression| expression["operator"] == "NotIn"
                    && expression["values"] == json!([definition.excluded_dpu_ids[0].to_string()]))
        );
        assert!(
            partial
                .spec
                .pointer("/template/metadata/labels")
                .expect("template labels")
                .get(SERVICE_VPC_CHAIN_REGISTRATION_UID_LABEL)
                .is_none()
        );

        // Repair the observed object instead of replaying a create or discarding persisted desire.
        let preconditions = partial
            .delete_preconditions()
            .expect("observed write identity");
        let repaired = sdk
            .patch_detached_dpu_service_chain(&definition, &preconditions)
            .await
            .expect("repair current UID stamp");
        assert_eq!(repaired.uid, partial.uid);
        let persisted = sdk
            .get_detached_dpu_service_chain(&definition.name)
            .await
            .expect("read repaired chain")
            .expect("chain remains");

        // A fresh read must contain both UID stamps and retain the original excluded-DPU selector.
        assert_eq!(persisted.spec, repaired.spec);
        assert_eq!(
            persisted.spec.pointer("/template/spec/nodeSelector"),
            Some(&selector)
        );
        for metadata in ["/template/metadata", "/template/spec/template/metadata"] {
            assert_eq!(
                persisted.spec.pointer(metadata).expect("metadata")["labels"]
                    .get(SERVICE_VPC_CHAIN_REGISTRATION_UID_LABEL),
                Some(&json!(preconditions.uid))
            );
        }
    }

    /// Preserves genuine validation failures while making replaced or disappeared registrations
    /// retryable, so an old UID test cannot permanently fail a newly recreated registration.
    /// An advanced resourceVersion also requires a fresh observation before validation is terminal.
    #[tokio::test]
    async fn chain_validation_errors_are_conflicts_only_after_identity_changes() {
        let cases = [
            // Validation failure on the same observation remains terminal for unchanged desire.
            ("same observed object", Some(("original", "1")), false),
            // An intervening write invalidates the observation even while the UID remains current.
            ("same object advanced", Some(("original", "2")), true),
            // A failed old-UID test requires a new registration observation.
            ("same-name replacement", Some(("replacement", "2")), true),
            // Disappearance before the verification read cannot establish a validation failure.
            ("object disappeared", None, true),
        ];
        carbide_test_support::check_cases_async(
            cases
                .into_iter()
                .map(|(scenario, current, conflict)| carbide_test_support::Case {
                    scenario,
                    input: current,
                    expect: Yields(conflict),
                }),
            |current| async move {
                // Vary the current UID or resource version; the definition supplies a complete owned chain.
                let mock = SdkMock::new();
                let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
                    .build_without_resources()
                    .await
                    .expect("SDK");
                let definition = registration_chain_definition();

                // Store the current UID and resource version, or leave the disappeared object absent.
                if let Some((uid, version)) = current {
                    let mut resource =
                        detached_dpu_service_chain_to_resource(&definition).expect("chain");
                    resource.metadata.uid = Some(uid.to_owned());
                    resource.metadata.resource_version = Some(version.to_owned());
                    mock.service_chains
                        .write()
                        .unwrap()
                        .insert(SdkMock::key(&resource), resource);
                }

                // Inject a 422 from PATCH, then let the SDK read the actual current metadata.
                *mock.chain_patch_error.write().unwrap() =
                    Some(DpfError::KubeError(kube::Error::Api(
                        kube::core::Status::failure("validation rejected", "Invalid")
                            .with_code(422)
                            .boxed(),
                    )));
                let result = sdk
                    .patch_detached_dpu_service_chain(
                        &definition,
                        &DpfResourcePreconditions {
                            uid: "original".to_owned(),
                            resource_version: "1".to_owned(),
                        },
                    )
                    .await;

                // Distinguish changed identity from validation failure without retrying the write.
                assert_eq!(mock.chain_patch_requests.read().unwrap().len(), 1);
                match result {
                    Err(DpfError::PatchConflict { .. }) => Ok(true),
                    Err(DpfError::KubeError(kube::Error::Api(status))) if status.code == 422 => {
                        Ok(false)
                    }
                    other => Err(format!("unexpected patch result: {other:?}")),
                }
            },
        )
        .await;
    }

    /// Verifies detached parents preserve specs, scoped observations, patch results, and delete
    /// preconditions.
    /// Scoped lists prevent cross-owner reconciliation, while delete preconditions preserve
    /// same-name replacements.
    /// Both chain template annotations retain the durable selector version for remote observations.
    /// Chain templates also carry their assigned management UID, and spec updates send both write preconditions.
    #[tokio::test]
    async fn detached_parent_lifecycle_preserves_specs_scoping_and_delete_preconditions() {
        // Share one repository across both resource groups so scoped operations can prove isolation.
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .expect("build SDK");
        let labels = |owner: &str| BTreeMap::from([("owner".to_string(), owner.to_string())]);

        // Owner A's service variant makes every placement and attachment field observable.
        let service_interface = DetachedDpuServiceInterfaceDefinition {
            name: "interface-a".to_string(),
            namespace: TEST_NAMESPACE.to_string(),
            labels: labels("a"),
            node_selector_labels: BTreeMap::from([("node".to_string(), "a".to_string())]),
            template_labels: BTreeMap::from([("template".to_string(), "a".to_string())]),
            interface: DetachedDpuServiceInterface::Service {
                service_id: "service-a".to_string(),
                interface_name: "svc0".to_string(),
                network: "dpf-operator/service-vpc-ipv4".to_string(),
            },
        };

        // Use Owner B's patch variant to exercise bridge conversion with a complete placement spec.
        let patch_interface = DetachedDpuServiceInterfaceDefinition {
            name: "interface-b".to_string(),
            namespace: TEST_NAMESPACE.to_string(),
            labels: labels("b"),
            node_selector_labels: BTreeMap::from([("node".to_string(), "b".to_string())]),
            template_labels: BTreeMap::from([("template".to_string(), "b".to_string())]),
            interface: DetachedDpuServiceInterface::Patch {
                peer_bridge: "br-svc-1".to_string(),
            },
        };

        // The owner-A chain carries two distinct ports and a nondefault MTU through checked
        // conversion.
        let selector_version = ConfigVersion::initial();
        let chain_definition = DetachedDpuServiceChainDefinition {
            name: "chain-a".to_string(),
            namespace: TEST_NAMESPACE.to_string(),
            labels: labels("a"),
            node_selector_labels: BTreeMap::from([("node".to_string(), "a".to_string())]),
            excluded_dpu_ids: Vec::new(),
            selector_version: Some(selector_version), // Carry the durable version through both templates.
            template_labels: BTreeMap::from([("template".to_string(), "a".to_string())]),
            interface_selectors: vec![labels("a"), labels("b")],
            service_mtu: 9_000,
        };

        // Owner B supplies the foreign same-namespace object that scoping and preservation
        // assertions need.
        let chain_b = DetachedDpuServiceChainDefinition {
            name: "chain-b".to_string(),
            namespace: TEST_NAMESPACE.to_string(),
            labels: labels("b"),
            node_selector_labels: BTreeMap::from([("node".to_string(), "b".to_string())]),
            excluded_dpu_ids: Vec::new(),
            selector_version: None,
            template_labels: BTreeMap::from([("template".to_string(), "b".to_string())]),
            interface_selectors: vec![labels("b")],
            service_mtu: 1_500,
        };

        // Creation must preserve both interface variants and every placement field in checked CR
        // specs.
        let observed_service_interface = sdk
            .create_detached_dpu_service_interface(&service_interface)
            .await
            .expect("create service interface");
        let observed_patch_interface = sdk
            .create_detached_dpu_service_interface(&patch_interface)
            .await
            .expect("create patch interface");
        assert_eq!(
            observed_service_interface
                .spec
                .pointer("/template/metadata/labels"),
            Some(&json!({"template": "a"}))
        );
        assert_eq!(
            observed_service_interface
                .spec
                .pointer("/template/spec/nodeSelector/matchLabels"),
            Some(&json!({"node": "a"}))
        );
        assert_eq!(
            observed_service_interface
                .spec
                .pointer("/template/spec/template/metadata/labels"),
            Some(&json!({"template": "a"}))
        );
        assert_eq!(
            observed_service_interface
                .spec
                .pointer("/template/spec/template/spec/interfaceType"),
            Some(&json!("service"))
        );
        assert_eq!(
            observed_service_interface
                .spec
                .pointer("/template/spec/template/spec/service"),
            Some(&json!({
                "serviceID": "service-a",
                "interfaceName": "svc0",
                "network": "dpf-operator/service-vpc-ipv4",
            }))
        );
        assert_eq!(
            observed_patch_interface
                .spec
                .pointer("/template/spec/template/spec/interfaceType"),
            Some(&json!("patch"))
        );
        assert_eq!(
            observed_patch_interface
                .spec
                .pointer("/template/spec/nodeSelector/matchLabels"),
            Some(&json!({"node": "b"}))
        );
        assert_eq!(
            observed_patch_interface
                .spec
                .pointer("/template/spec/template/spec/patch/peerBridge"),
            Some(&json!("br-svc-1"))
        );
        // Create both chains before checking their assigned UID stamps and preserved specs.
        let observed_chain = sdk
            .create_detached_dpu_service_chain(&chain_definition)
            .await
            .expect("create owner-a chain");
        sdk.create_detached_dpu_service_chain(&chain_b)
            .await
            .expect("create owner-b chain");
        assert_eq!(
            observed_chain.spec.pointer("/template/metadata/labels"),
            Some(
                &json!({"template": "a", SERVICE_VPC_CHAIN_REGISTRATION_UID_LABEL: "uid-chain-a"})
            )
        );
        assert_eq!(
            observed_chain
                .spec
                .pointer("/template/spec/nodeSelector/matchLabels"),
            Some(&json!({"node": "a"}))
        );
        assert_eq!(
            observed_chain
                .spec
                .pointer("/template/spec/template/metadata/labels"),
            Some(
                &json!({"template": "a", SERVICE_VPC_CHAIN_REGISTRATION_UID_LABEL: "uid-chain-a"})
            )
        );
        assert_eq!(
            observed_chain
                .spec
                .pointer("/template/spec/template/spec/switches/0"),
            Some(&json!({
                "ports": [
                    {"serviceInterface": {"matchLabels": {"owner": "a"}}},
                    {"serviceInterface": {"matchLabels": {"owner": "b"}}},
                ],
                "serviceMTU": 9_000,
            }))
        );

        // Both template metadata blocks must carry the same durable selector version.
        for metadata in ["/template/metadata", "/template/spec/template/metadata"] {
            let annotations = observed_chain
                .spec
                .pointer(metadata)
                .expect("template metadata")
                .get("annotations")
                .expect("selector version annotation");
            assert_eq!(
                annotations.get(SERVICE_VPC_CHAIN_SELECTOR_VERSION_ANNOTATION),
                Some(&json!(selector_version.to_string()))
            );
        }

        // Both creation stamps must use the assigned UID and the exact POST resource version.
        {
            let requests = mock.chain_patch_requests.read().unwrap();
            assert_eq!(requests.len(), 2);
            for (patch, uid) in requests.iter().zip(["uid-chain-a", "uid-chain-b"]) {
                assert_eq!(
                    patch[0],
                    json!({"op": "test", "path": "/metadata/uid", "value": uid})
                );
                assert_eq!(
                    patch[1],
                    json!({"op": "replace", "path": "/metadata/resourceVersion", "value": "1"})
                );
            }
        }

        // Seed API-assigned identities and deletion timestamps so SDK observations drive safe deletion.
        {
            let mut interfaces = mock.service_interfaces.write().unwrap();
            let interface_a = interfaces
                .get_mut(&SdkMock::ns_key(TEST_NAMESPACE, "interface-a"))
                .expect("owner-a interface is retained by the mock");
            interface_a.metadata.uid = Some("interface-uid".to_string());
            interface_a.metadata.resource_version = Some("7".to_string());
            interfaces
                .get_mut(&SdkMock::ns_key(TEST_NAMESPACE, "interface-b"))
                .expect("owner-b interface is retained by the mock")
                .metadata
                .deletion_timestamp = Some(terminating_timestamp());
        }
        {
            let mut chains = mock.service_chains.write().unwrap();
            let chain_a = chains
                .get_mut(&SdkMock::ns_key(TEST_NAMESPACE, "chain-a"))
                .expect("owner-a chain is retained by the mock");
            chain_a.metadata.uid = Some("uid-chain-a".to_string());
            chain_a.metadata.resource_version = Some("9".to_string());
            chains
                .get_mut(&SdkMock::ns_key(TEST_NAMESPACE, "chain-b"))
                .expect("owner-b chain is retained by the mock")
                .metadata
                .deletion_timestamp = Some(terminating_timestamp());
        }

        // Owner-scoped lists return only owner A, while exact GET can still find owner B by name.
        let interfaces = sdk
            .list_detached_dpu_service_interfaces(Some("owner=a"))
            .await
            .expect("list owner interfaces");
        let chains = sdk
            .list_detached_dpu_service_chains(Some("owner=a"))
            .await
            .expect("list owner chains");
        assert_eq!(
            interfaces
                .iter()
                .filter_map(|resource| resource.name.as_deref())
                .collect::<Vec<_>>(),
            vec!["interface-a"]
        );
        assert_eq!(
            chains
                .iter()
                .filter_map(|resource| resource.name.as_deref())
                .collect::<Vec<_>>(),
            vec!["chain-a"]
        );
        let interface_a = interfaces.first().expect("owner-a interface is listed");
        assert_eq!(interface_a.uid.as_deref(), Some("interface-uid"));
        assert_eq!(interface_a.resource_version.as_deref(), Some("7"));
        let interface_preconditions = interface_a
            .delete_preconditions()
            .expect("observed interface has complete deletion identity");
        let chain_a = chains.first().expect("owner-a chain is listed");
        assert_eq!(chain_a.uid.as_deref(), Some("uid-chain-a"));
        assert_eq!(chain_a.resource_version.as_deref(), Some("9"));
        let chain_preconditions = chain_a
            .delete_preconditions()
            .expect("observed chain has complete deletion identity");

        // Revision-fenced parent PATCHes return the resulting observation with Kubernetes identity
        // intact.
        let mut interface_spec = interface_a.spec.clone();
        *interface_spec
            .pointer_mut("/template/spec/template/spec/service/network")
            .expect("service interface carries its NAD") = json!("dpf-operator/repaired");
        let patched_interface = sdk
            .patch_detached_dpu_service_interface(
                "interface-a",
                json!([
                    {"op": "test", "path": "/metadata/resourceVersion", "value": "7"},
                    {"op": "replace", "path": "/spec", "value": interface_spec},
                ]),
            )
            .await
            .expect("patch owner-a interface");
        assert_eq!(patched_interface.uid.as_deref(), Some("interface-uid"));
        assert_eq!(patched_interface.resource_version.as_deref(), Some("7"));
        assert_eq!(
            patched_interface
                .spec
                .pointer("/template/spec/template/spec/service/network"),
            Some(&json!("dpf-operator/repaired"))
        );

        // Change the chain MTU to exercise spec replacement using the observed UID and resource version.
        let mut repair_definition = chain_definition.clone();
        repair_definition.service_mtu = 1_500;
        let patched_chain = sdk
            .patch_detached_dpu_service_chain(&repair_definition, &chain_preconditions)
            .await
            .expect("patch owner-a chain");
        assert_eq!(patched_chain.uid.as_deref(), Some("uid-chain-a"));
        assert_eq!(patched_chain.resource_version.as_deref(), Some("9"));
        assert_eq!(
            patched_chain
                .spec
                .pointer("/template/spec/template/spec/switches/0/serviceMTU"),
            Some(&json!(1_500))
        );

        // Exact GET retains finalization state for resources excluded by owner-scoped lists.
        let interface_b = sdk
            .get_detached_dpu_service_interface("interface-b")
            .await
            .expect("get interface")
            .expect("owner-b interface exists");
        assert_eq!(interface_b.name.as_deref(), Some("interface-b"));
        assert!(interface_b.is_deleting);
        let chain_b = sdk
            .get_detached_dpu_service_chain("chain-b")
            .await
            .expect("get chain")
            .expect("owner-b chain exists");
        assert_eq!(chain_b.name.as_deref(), Some("chain-b"));
        assert!(chain_b.is_deleting);

        // Observation-derived identities reach each repository, and only the selected owner is
        // deleted.
        sdk.delete_detached_dpu_service_interface("interface-a", &interface_preconditions)
            .await
            .expect("delete owner-a interface");
        assert_eq!(
            *mock.service_interface_delete_preconditions.read().unwrap(),
            Some((
                "interface-a".to_string(),
                TEST_NAMESPACE.to_string(),
                interface_preconditions,
            ))
        );
        assert!(
            sdk.get_detached_dpu_service_interface("interface-a")
                .await
                .expect("get deleted interface")
                .is_none()
        );
        assert!(
            sdk.get_detached_dpu_service_interface("interface-b")
                .await
                .expect("get preserved interface")
                .is_some()
        );

        sdk.delete_detached_dpu_service_chain("chain-a", &chain_preconditions)
            .await
            .expect("delete owner-a chain");
        assert_eq!(
            *mock.service_chain_delete_preconditions.read().unwrap(),
            Some((
                "chain-a".to_string(),
                TEST_NAMESPACE.to_string(),
                chain_preconditions,
            ))
        );
        assert!(
            sdk.get_detached_dpu_service_chain("chain-a")
                .await
                .expect("get deleted chain")
                .is_none()
        );
        assert!(
            sdk.get_detached_dpu_service_chain("chain-b")
                .await
                .expect("get preserved chain")
                .is_some()
        );
    }

    /// Declares DPU identity in cluster.nodeLabels for generic and Astra registration so DPF can
    /// propagate the identity required by service-chain selectors.
    #[tokio::test]
    async fn test_register_dpu_device() {
        for (scenario, astra, server_name) in [
            // Generic provisioning must declare Node identity without Astra values.
            ("generic", false, None),
            // Astra must retain Node identity alongside an explicitly supplied server name.
            ("Astra with server name", true, Some("server-01")),
            // An omitted server name must not suppress identity or Astra's empty-name fallback.
            ("Astra without server name", true, None),
        ] {
            // Build the SDK and provisioning inputs, including credential-leak sentinels.
            let mock = SdkMock::new();
            let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
                .build_without_resources()
                .await
                .unwrap();
            let expected = ExpectedMachine {
                id: None,
                bmc_mac_address: "02:00:00:00:00:01".parse().unwrap(),
                data: model::expected_machine::ExpectedMachineData {
                    server_name: server_name.map(str::to_owned), // Exercise Astra name and empty-name output.
                    interfaces: astra_declared_interfaces(),
                    bmc_username: "fixture-user".to_string(), // Detect username leakage into the DPUDevice.
                    bmc_password: "fixture-password-must-not-leak".to_string(), // Detect password leakage.
                    ..Default::default()
                },
            };
            let astra_provisioning_inputs = astra.then_some((
                &expected,
                AstraRoutePrefixes {
                    rail_route_prefix_len: 16,
                    software_plane_route_prefix_len: 13,
                },
            ));
            // The DPU ID drives the Node label; remaining fields supply normal provisioning data.
            let registration = test_dpu_device_info();
            let expected_node_identity = registration.dpu_machine_id.clone();

            // Register through the SDK to exercise the checked DPUDevice sent to Kubernetes.
            sdk.register_dpu_device(registration, astra_provisioning_inputs)
                .await
                .expect("register DPU device");

            // Read the stored resource to verify the declared Node identity and provisioning fields.
            let devices = DpuDeviceRepository::list(&mock, TEST_NAMESPACE)
                .await
                .unwrap();
            assert_eq!(devices.len(), 1, "{scenario}");
            let declared_node_identity = devices[0]
                .spec
                .cluster
                .as_ref()
                .and_then(|cluster| cluster.node_labels.as_ref())
                .and_then(|labels| labels.get(DPU_MACHINE_ID_LABEL));
            assert_eq!(
                declared_node_identity,
                Some(&expected_node_identity),
                "{scenario}"
            );
            assert_eq!(devices[0].spec.serial_number, "SN123456", "{scenario}");
            assert!(matches!(
                devices[0].spec.bmc_factory_reset_policy.as_ref(),
                Some(DpuDeviceBmcFactoryResetPolicy::Never)
            ));
            if astra {
                let values = devices[0].spec.values.as_ref().unwrap();
                assert_eq!(
                    values["server_name"],
                    json!(server_name.unwrap_or_default())
                );
                assert_eq!(values.len(), 2);
                assert!(values.contains_key("dpu_device_underlay_rows"));
            } else {
                assert!(devices[0].spec.values.is_none());
            }
            // Node label propagation must not expose the ExpectedMachine's BMC credentials.
            let serialized = serde_json::to_string(&devices[0]).unwrap();
            assert!(!serialized.contains("fixture-user"));
            assert!(!serialized.contains("fixture-password-must-not-leak"));
        }
    }

    fn astra_declared_interfaces() -> Vec<ExpectedInterface> {
        (0..32)
            .map(|index| ExpectedInterface {
                // One addressed port per hardware-plane group; retain the other ports by name.
                mac_address: (index % 4 == 0)
                    .then(|| format!("00:00:00:00:00:{index:02x}").parse().unwrap()),
                physical_ifname: Some(format!(
                    "C{}-{}-L{}",
                    index / 8 + 1,
                    (index % 8) / 4 + 1,
                    index % 4 + 1
                )),
                logical_ifname: Some(format!("eth_r{}_p{}", index / 8, index % 8)),
                fixed_ip: (index % 4 == 0)
                    .then(|| IpAddr::V4(Ipv4Addr::new(100, 96 + index as u8 / 4, 0, 212))),
                nic_type: Some("CX9".to_string()),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn astra_dpu_device_underlay_rows_retain_all_declared_ports() {
        let nics = astra_declared_interfaces();
        let values = astra_underlay_configuration(
            "dpu-001",
            &nics.iter().collect::<Vec<_>>(),
            AstraRoutePrefixes {
                rail_route_prefix_len: 16,
                software_plane_route_prefix_len: 13,
            },
        )
        .unwrap();
        assert_eq!(values.len(), 1);
        let interfaces = values["dpu_device_underlay_rows"].as_array().unwrap();
        assert_eq!(interfaces.len(), 32);
        assert_eq!(
            interfaces[0],
            json!({
                "cerebro_ifname": "C1-1-L1",
                "mac_address": "00:00:00:00:00:00",
                "ip": "100.96.0.212/31",
                "rail_route": "100.96.0.0/16",
                "sw_plane_route": "100.96.0.0/13",
                "logical_ifname": "eth_r0_p0",
                "gateway": "100.96.0.213",
            })
        );
        assert_eq!(
            interfaces[1],
            json!({
                "cerebro_ifname": "C1-1-L2",
                "mac_address": "",
                "ip": "",
                "rail_route": "",
                "sw_plane_route": "",
                "logical_ifname": "eth_r0_p1",
                "gateway": "",
            })
        );
        assert_eq!(interfaces[31]["logical_ifname"], "eth_r3_p7");
    }

    #[test]
    fn astra_dpu_device_underlay_rows_allow_shared_ip_within_cerebro_group() {
        let mut nics = astra_declared_interfaces();
        for group in nics.chunks_mut(4) {
            let shared_ip = group[0].fixed_ip;
            for nic in group {
                nic.fixed_ip = shared_ip;
                nic.mac_address = None;
            }
        }
        let values = astra_underlay_configuration(
            "dpu-001",
            &nics.iter().collect::<Vec<_>>(),
            AstraRoutePrefixes {
                rail_route_prefix_len: 16,
                software_plane_route_prefix_len: 13,
            },
        )
        .unwrap();
        let rows = values["dpu_device_underlay_rows"].as_array().unwrap();
        assert_eq!(rows.len(), 32);
        for group in rows.chunks(4) {
            assert!(!group[0]["ip"].as_str().unwrap().is_empty());
            for row in group {
                for key in ["ip", "gateway", "rail_route", "sw_plane_route"] {
                    assert_eq!(row[key], group[0][key]);
                }
            }
        }
    }

    #[test]
    fn astra_dpu_device_underlay_rows_reject_duplicate_mac_and_ip() {
        use carbide_test_support::{Check, check_values};
        check_values(
            [
                Check {
                    scenario: "duplicate configured IP",
                    input: true,
                    expect: "Astra underlay IPs must be unique across bridge groups".to_string(),
                },
                Check {
                    scenario: "duplicate supplied MAC",
                    input: false,
                    expect: "Astra underlay MACs must be unique".to_string(),
                },
            ],
            |duplicate_ip| {
                let mut nics = astra_declared_interfaces();
                if duplicate_ip {
                    nics[4].fixed_ip = nics[0].fixed_ip;
                } else {
                    nics[4].mac_address = nics[0].mac_address;
                }
                match astra_underlay_configuration(
                    "dpu-001",
                    &nics.iter().collect::<Vec<_>>(),
                    AstraRoutePrefixes {
                        rail_route_prefix_len: 16,
                        software_plane_route_prefix_len: 13,
                    },
                )
                .unwrap_err()
                {
                    DpfError::ConfigError(message) => message,
                    other => panic!("expected config error, got {other}"),
                }
            },
        );
    }

    #[test]
    fn astra_underlay_values_use_configured_route_prefixes() {
        let mut nics = astra_declared_interfaces();
        nics[0].fixed_ip = Some(IpAddr::V4(Ipv4Addr::new(100, 107, 13, 2)));
        let values = astra_underlay_configuration(
            "dpu-001",
            &nics.iter().collect::<Vec<_>>(),
            AstraRoutePrefixes {
                rail_route_prefix_len: 20,
                software_plane_route_prefix_len: 14,
            },
        )
        .unwrap();
        assert_eq!(
            values["dpu_device_underlay_rows"][0]["rail_route"],
            "100.107.0.0/20"
        );
        assert_eq!(
            values["dpu_device_underlay_rows"][0]["sw_plane_route"],
            "100.104.0.0/14"
        );
    }

    #[test]
    fn astra_dpu_device_interface_fields_match_flavor_references() {
        let nics = astra_declared_interfaces();
        let values = astra_underlay_configuration(
            "dpu-001",
            &nics.iter().collect::<Vec<_>>(),
            AstraRoutePrefixes {
                rail_route_prefix_len: 16,
                software_plane_route_prefix_len: 13,
            },
        )
        .unwrap();
        let template = crate::flavor::flavor_bf4_astra(
            "astra-ns",
            &None,
            calculate_astra_pf_total_sf(build_astra_dpu_interfaces_vec().as_slice()).unwrap(),
            &[],
            true,
        )
        .unwrap();
        let body: serde_yaml::Value = serde_yaml::from_str(&template.spec.template).unwrap();
        let spec: crate::crds::dpuflavors_generated::DpuFlavorSpec =
            serde_yaml::from_value(body["spec"].clone()).unwrap();
        let files = spec.config_files.unwrap();
        let script = files
            .iter()
            .find(|file| file.path == "/usr/local/sbin/configure-xplane-network.sh")
            .and_then(|file| file.raw.as_deref())
            .unwrap();
        assert!(script.contains("{{- range .dpu_device_underlay_rows }}"));
        assert!(script.contains("{{ .logical_ifname }}"));
        // References inside the range must resolve against each array entry.
        for reference in script.split("{{ .").skip(1) {
            let field = reference.split_once(" }}").unwrap().0;
            assert!(
                values["dpu_device_underlay_rows"][0].get(field).is_some(),
                "missing interface field {field}"
            );
        }
    }

    #[tokio::test]
    async fn test_register_dpu_node() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let info = DpuNodeInfo {
            node_id: "host-001".to_string(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            host_machine_id: "host-machine-001".to_string(),
            device_ids: vec!["dpu-001".to_string(), "dpu-002".to_string()],
            deployment_type: DpuDeploymentType::Bf3,
        };

        sdk.register_dpu_node(info).await.unwrap();

        let nodes = DpuNodeRepository::list(&mock, TEST_NAMESPACE)
            .await
            .unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].metadata.name, Some("node-host-001".to_string()));
        assert_eq!(nodes[0].spec.dpus.as_ref().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_delete_dpu_device() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let info = DpuDeviceInfo {
            device_id: "dpu-001".to_string(),
            dpu_bmc_ip: "10.0.0.10".parse().unwrap(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            serial_number: "SN123456".to_string(),
            dpu_machine_id: "dpu-bbb".to_string(),
            is_primary: true,
        };

        sdk.register_dpu_device(info, None).await.unwrap();

        let devices = DpuDeviceRepository::list(&mock, TEST_NAMESPACE)
            .await
            .unwrap();
        assert_eq!(devices.len(), 1);

        sdk.delete_dpu_device("dpu-001").await.unwrap();

        let devices = DpuDeviceRepository::list(&mock, TEST_NAMESPACE)
            .await
            .unwrap();
        assert_eq!(devices.len(), 0);
    }

    #[tokio::test]
    async fn test_delete_dpu_node() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let info = DpuNodeInfo {
            node_id: "host-001".to_string(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            host_machine_id: "host-machine-001".to_string(),
            device_ids: vec!["dpu-001".to_string()],
            deployment_type: DpuDeploymentType::Bf3,
        };

        sdk.register_dpu_node(info).await.unwrap();

        let nodes = DpuNodeRepository::list(&mock, TEST_NAMESPACE)
            .await
            .unwrap();
        assert_eq!(nodes.len(), 1);

        sdk.delete_dpu_node("node-host-001").await.unwrap();

        let nodes = DpuNodeRepository::list(&mock, TEST_NAMESPACE)
            .await
            .unwrap();
        assert_eq!(nodes.len(), 0);
    }

    struct TestLabeler;

    impl ResourceLabeler for TestLabeler {
        fn device_labels(&self, info: &DpuDeviceInfo) -> BTreeMap<String, String> {
            BTreeMap::from([
                ("test/device".to_string(), "true".to_string()),
                ("test/host-bmc-ip".to_string(), info.host_bmc_ip.to_string()),
                (
                    "test/dpu-machine-id".to_string(),
                    info.dpu_machine_id.clone(),
                ),
            ])
        }

        fn node_labels(&self) -> BTreeMap<String, String> {
            BTreeMap::from([("test/node".to_string(), "true".to_string())])
        }

        fn node_labels_for_deployment_type(
            &self,
            _deployment_type: DpuDeploymentType,
        ) -> Result<BTreeMap<String, String>, crate::DpfError> {
            Ok(self.node_labels())
        }

        fn node_context_labels(&self, _info: &DpuNodeInfo) -> BTreeMap<String, String> {
            BTreeMap::new()
        }
    }

    /// Supplies selectors with one shared label and one label unique to each
    /// deployment so transfer tests can distinguish both responsibilities.
    struct DeploymentTransferLabeler;

    impl ResourceLabeler for DeploymentTransferLabeler {
        fn node_labels_for_deployment_type(
            &self,
            deployment_type: DpuDeploymentType,
        ) -> Result<BTreeMap<String, String>, crate::DpfError> {
            let deployment_label = match deployment_type {
                DpuDeploymentType::Bf3 => "test/deployment-bf3",
                DpuDeploymentType::Bf3Gb200 => "test/deployment-bf3gb200",
                DpuDeploymentType::Bf4Generic => "test/deployment-bf4",
                DpuDeploymentType::Bf4Astra => "test/deployment-astra",
            };
            Ok(BTreeMap::from([
                ("test/shared".to_string(), "true".to_string()),
                (deployment_label.to_string(), "true".to_string()),
            ]))
        }
    }

    /// Merging DPUNode labels sends a merge patch naming only the given labels,
    /// so Kubernetes keeps every other label on the node.
    #[tokio::test]
    async fn merge_dpu_node_labels_patches_only_given_labels() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .with_labeler(TestLabeler)
            .build_without_resources()
            .await
            .unwrap();

        sdk.merge_dpu_node_labels(
            "node-host-001",
            BTreeMap::from([("test/host".to_string(), "stable".to_string())]),
        )
        .await
        .unwrap();

        assert_eq!(
            *mock.node_patches.read().unwrap(),
            vec![json!({ "metadata": { "labels": { "test/host": "stable" } } })]
        );
    }

    /// Builds the existing DPUNode used to exercise a deployment label
    /// transfer without involving registration behavior.
    fn dpu_node_for_deployment_transfer() -> DPUNode {
        DPUNode {
            metadata: ObjectMeta {
                name: Some("node-host-001".to_string()),
                namespace: Some(TEST_NAMESPACE.to_string()),
                resource_version: Some("7".to_string()),
                labels: Some(BTreeMap::from([
                    ("test/shared".to_string(), "true".to_string()),
                    ("test/deployment-bf3".to_string(), "true".to_string()),
                    ("test/host".to_string(), "host-001".to_string()),
                    ("external/label".to_string(), "preserved".to_string()),
                ])),
                ..Default::default()
            },
            spec: DpuNodeSpec {
                dpus: Some(vec![]),
                node_dms_address: None,
                node_reboot_method: None,
            },
            status: None,
        }
    }

    /// A deployment transfer removes only the source selector, adds the target
    /// selector, and leaves shared, contextual, and outside labels untouched.
    #[tokio::test]
    async fn deployment_label_transfer_is_idempotent_and_preserves_other_labels() {
        let mock = SdkMock::new();
        let node = dpu_node_for_deployment_transfer();
        mock.nodes
            .write()
            .unwrap()
            .insert(SdkMock::key(&node), node);
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .with_labeler(DeploymentTransferLabeler)
            .build_without_resources()
            .await
            .unwrap();

        sdk.transfer_dpu_node_deployment_labels(
            "node-host-001",
            DpuDeploymentType::Bf3,
            DpuDeploymentType::Bf3Gb200,
        )
        .await
        .unwrap();

        let node = mock
            .nodes
            .read()
            .unwrap()
            .get(&SdkMock::ns_key(TEST_NAMESPACE, "node-host-001"))
            .cloned()
            .unwrap();
        assert_eq!(
            node.metadata.labels,
            Some(BTreeMap::from([
                ("test/shared".to_string(), "true".to_string()),
                ("test/deployment-bf3gb200".to_string(), "true".to_string()),
                ("test/host".to_string(), "host-001".to_string()),
                ("external/label".to_string(), "preserved".to_string()),
            ]))
        );
        assert_eq!(
            mock.node_patches.read().unwrap()[0]
                .pointer("/metadata/resourceVersion")
                .and_then(serde_json::Value::as_str),
            Some("7")
        );

        sdk.transfer_dpu_node_deployment_labels(
            "node-host-001",
            DpuDeploymentType::Bf3,
            DpuDeploymentType::Bf3Gb200,
        )
        .await
        .unwrap();
        assert_eq!(mock.node_patches.read().unwrap().len(), 1);

        // Repair a node that was left matching both deployments by removing
        // the source-only selector even though the target already matches.
        mock.nodes
            .write()
            .unwrap()
            .get_mut(&SdkMock::ns_key(TEST_NAMESPACE, "node-host-001"))
            .unwrap()
            .metadata
            .labels
            .as_mut()
            .unwrap()
            .insert("test/deployment-bf3".to_string(), "true".to_string());
        sdk.transfer_dpu_node_deployment_labels(
            "node-host-001",
            DpuDeploymentType::Bf3,
            DpuDeploymentType::Bf3Gb200,
        )
        .await
        .unwrap();

        let node = mock
            .nodes
            .read()
            .unwrap()
            .get(&SdkMock::ns_key(TEST_NAMESPACE, "node-host-001"))
            .cloned()
            .unwrap();
        assert_eq!(
            node.metadata.labels,
            Some(BTreeMap::from([
                ("test/shared".to_string(), "true".to_string()),
                ("test/deployment-bf3gb200".to_string(), "true".to_string()),
                ("test/host".to_string(), "host-001".to_string()),
                ("external/label".to_string(), "preserved".to_string()),
            ]))
        );
        assert_eq!(mock.node_patches.read().unwrap().len(), 2);
    }

    /// A DPUNode outside both selectors cannot be claimed by the target
    /// deployment through the transfer operation.
    #[tokio::test]
    async fn deployment_label_transfer_rejects_unrelated_node() {
        let mock = SdkMock::new();
        let mut node = dpu_node_for_deployment_transfer();
        node.metadata.labels = Some(BTreeMap::from([
            ("test/shared".to_string(), "true".to_string()),
            ("external/label".to_string(), "preserved".to_string()),
        ]));
        mock.nodes
            .write()
            .unwrap()
            .insert(SdkMock::key(&node), node);
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .with_labeler(DeploymentTransferLabeler)
            .build_without_resources()
            .await
            .unwrap();

        let error = sdk
            .transfer_dpu_node_deployment_labels(
                "node-host-001",
                DpuDeploymentType::Bf3,
                DpuDeploymentType::Bf3Gb200,
            )
            .await
            .unwrap_err();

        assert!(matches!(error, DpfError::InvalidState(_)));
        assert!(mock.node_patches.read().unwrap().is_empty());
    }

    /// Empty selectors cannot authorize a deployment transfer, even though an
    /// empty map would otherwise match every DPUNode.
    #[tokio::test]
    async fn deployment_label_transfer_rejects_empty_selectors() {
        let mock = SdkMock::new();
        let node = dpu_node_for_deployment_transfer();
        mock.nodes
            .write()
            .unwrap()
            .insert(SdkMock::key(&node), node);
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let error = sdk
            .transfer_dpu_node_deployment_labels(
                "node-host-001",
                DpuDeploymentType::Bf3,
                DpuDeploymentType::Bf3Gb200,
            )
            .await
            .unwrap_err();

        assert!(matches!(error, DpfError::ConfigError(_)));
        assert!(mock.node_patches.read().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_dpu_device_info_labels() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .with_labeler(TestLabeler)
            .build_without_resources()
            .await
            .unwrap();

        let info = DpuDeviceInfo {
            device_id: "dpu-001".to_string(),
            dpu_bmc_ip: "10.0.0.10".parse().unwrap(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            serial_number: "SN123456".to_string(),
            dpu_machine_id: "dpu-bbb".to_string(),
            is_primary: true,
        };

        sdk.register_dpu_device(info, None).await.unwrap();

        let devices = DpuDeviceRepository::list(&mock, TEST_NAMESPACE)
            .await
            .unwrap();
        let device = &devices[0];
        let labels = device.metadata.labels.as_ref().unwrap();

        assert_eq!(labels.get("test/device").map(String::as_str), Some("true"));
        assert_eq!(
            labels.get("test/host-bmc-ip").map(String::as_str),
            Some("10.0.0.1")
        );
        assert_eq!(
            labels.get("test/dpu-machine-id").map(String::as_str),
            Some("dpu-bbb")
        );
    }

    #[tokio::test]
    async fn test_dpu_device_no_labels_without_labeler() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let info = DpuDeviceInfo {
            device_id: "dpu-001".to_string(),
            dpu_bmc_ip: "10.0.0.10".parse().unwrap(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            serial_number: "SN123456".to_string(),
            dpu_machine_id: "dpu-bbb".to_string(),
            is_primary: true,
        };

        sdk.register_dpu_device(info, None).await.unwrap();

        let devices = DpuDeviceRepository::list(&mock, TEST_NAMESPACE)
            .await
            .unwrap();
        let device = &devices[0];
        assert!(device.metadata.labels.is_none());
    }

    #[tokio::test]
    async fn test_dpu_node_labels() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .with_labeler(TestLabeler)
            .build_without_resources()
            .await
            .unwrap();

        let info = DpuNodeInfo {
            node_id: "host-001".to_string(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            host_machine_id: "host-machine-001".to_string(),
            device_ids: vec!["dpu-001".to_string()],
            deployment_type: DpuDeploymentType::Bf3,
        };

        sdk.register_dpu_node(info).await.unwrap();

        let nodes = DpuNodeRepository::list(&mock, TEST_NAMESPACE)
            .await
            .unwrap();
        let node = &nodes[0];
        let labels = node.metadata.labels.as_ref().unwrap();

        assert_eq!(labels.get("test/node").map(String::as_str), Some("true"));
    }

    #[tokio::test]
    async fn test_dpu_node_no_labels_without_labeler() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let info = DpuNodeInfo {
            node_id: "host-001".to_string(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            host_machine_id: "host-machine-001".to_string(),
            device_ids: vec!["dpu-001".to_string()],
            deployment_type: DpuDeploymentType::Bf3,
        };

        sdk.register_dpu_node(info).await.unwrap();

        let nodes = DpuNodeRepository::list(&mock, TEST_NAMESPACE)
            .await
            .unwrap();
        let node = &nodes[0];
        assert!(node.metadata.labels.is_none());
    }

    #[tokio::test]
    async fn test_node_label_removal_patch_contains_labeler_keys() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock, TEST_NAMESPACE, String::new())
            .with_labeler(TestLabeler)
            .build_without_resources()
            .await
            .unwrap();

        let patch = sdk.node_label_removal_patch();
        let labels = patch
            .pointer("/metadata/labels")
            .unwrap()
            .as_object()
            .unwrap();

        assert!(labels.contains_key("test/node"));
        assert!(labels["test/node"].is_null());
    }

    #[tokio::test]
    async fn test_node_label_removal_patch_empty_without_labeler() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock, TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let patch = sdk.node_label_removal_patch();
        let labels = patch
            .pointer("/metadata/labels")
            .unwrap()
            .as_object()
            .unwrap();

        assert!(labels.is_empty());
    }

    #[tokio::test]
    async fn test_reprovision_dpu_deletes_dpu_not_device() {
        use kube::core::ObjectMeta;

        use crate::crds::dpus_generated::{DpuSpec, DpuStatus, DpuStatusPhase};

        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let device_info = DpuDeviceInfo {
            device_id: "dpu-001".to_string(),
            dpu_bmc_ip: "10.0.0.10".parse().unwrap(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            serial_number: "SN123".to_string(),
            dpu_machine_id: "dpu-bbb".to_string(),
            is_primary: true,
        };
        sdk.register_dpu_device(device_info, None).await.unwrap();

        let dpu_name = "node-dpu-001-device-dpu-001";
        let dpu = DPU {
            metadata: ObjectMeta {
                name: Some(dpu_name.to_string()),
                namespace: Some(TEST_NAMESPACE.to_string()),
                ..Default::default()
            },
            spec: DpuSpec {
                bfb: Some("bf-bundle".to_string()),
                bmc_ip: None,
                cluster: None,
                dpu_device_name: "dpu-001".to_string(),
                dpu_flavor: crate::flavor::DEFAULT_FLAVOR_NAME.to_string(),
                dpu_node_name: "node-dpu-001".to_string(),
                node_effect: DpuNodeEffect {
                    apply_on_label_change: None,
                    custom_action: None,
                    custom_label: None,
                    drain: None,
                    force: None,
                    hold: None,
                    no_effect: None,
                    node_maintenance_additional_requestors: None,
                    taint: None,
                },
                pci_address: None,
                serial_number: "SN123".to_string(),
                blue_field_software: None,
                secure_boot: None,
                astra_enabled: None,
            },
            status: Some(DpuStatus {
                phase: Some(DpuStatusPhase::Ready),
                bmc_last_reset_time_before_restart: None,
                dpu_reconfig: None,
                post_provisioning_dpu_config: None,
                addresses: None,
                bf_cfg_file: None,
                bfb_file: None,
                bfb_version: None,
                conditions: None,
                dpf_version: None,
                dpu_install_interface: None,
                dpu_mode: None,
                firmware: None,
                observed_generation: None,
                pci_device: None,
                post_provisioning_node_effect: None,
                required_reset: None,
                agent_last_startup_time: None,
                agent_status: None,
                dpu_type: None,
                operational_conditions: None,
                previous_phase: None,
                redfish_task_id: None,
                secure_boot: None,
                deployment_mode: None,
                hostless: None,
                identity_mode: None,
                outdated: None,
                reboot_status: None,
            }),
        };
        mock.dpus
            .write()
            .unwrap()
            .insert(format!("{}/{}", TEST_NAMESPACE, dpu_name), dpu);

        sdk.reprovision_dpu("dpu-001", "node-dpu-001")
            .await
            .unwrap();

        let dpus = DpuRepository::list(&mock, TEST_NAMESPACE, None)
            .await
            .unwrap();
        assert_eq!(dpus.len(), 0, "DPU CR should be deleted");

        let devices = DpuDeviceRepository::list(&mock, TEST_NAMESPACE)
            .await
            .unwrap();
        assert_eq!(devices.len(), 1, "DPUDevice should remain");
    }

    /// Reprovision suppresses only the error for a missing DPU so retries are
    /// safe after the deterministic DPU CR has already been deleted.
    #[tokio::test]
    async fn reprovision_dpu_suppresses_only_not_found() {
        use carbide_test_support::Outcome::{Fails, Yields};
        use carbide_test_support::{Case, check_cases_async};

        /// Input for checking which DPU deletion errors reprovision suppresses.
        struct ReprovisionDpuInput {
            /// Error returned by the mock DPU repository.
            delete_error: DpfError,
        }

        let run = |input: ReprovisionDpuInput| async move {
            let mock = SdkMock::new();
            *mock.dpu_delete_error.write().unwrap() = Some(input.delete_error);
            let sdk = DpfSdkBuilder::new(mock, TEST_NAMESPACE, String::new())
                .build_without_resources()
                .await
                .unwrap();

            sdk.reprovision_dpu("dpu-001", "node-host-001")
                .await
                .map_err(|error| error.to_string())
        };

        check_cases_async(
            [
                Case {
                    scenario: "DPU was already deleted",
                    input: ReprovisionDpuInput {
                        delete_error: not_found_error("node-host-001-device-dpu-001"),
                    },
                    expect: Yields(()),
                },
                Case {
                    scenario: "DPU deletion failed",
                    input: ReprovisionDpuInput {
                        delete_error: DpfError::InvalidState("delete failed".to_string()),
                    },
                    expect: Fails,
                },
            ],
            run,
        )
        .await;
    }

    #[tokio::test]
    async fn test_get_dpu_phase_reports_deleting_when_terminating() {
        use carbide_test_support::Outcome::Yields;
        use carbide_test_support::{Case, check_cases_async};
        use kube::core::ObjectMeta;

        use crate::crds::dpus_generated::{DpuSpec, DpuStatus, DpuStatusPhase};

        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        // Reprovisioning sets `deletionTimestamp` while the finalizer is still
        // cleaning up. The old phase must not make this CR actionable again.
        let dpu_name = "node-dpu-001-device-dpu-001";
        let dpu = DPU {
            metadata: ObjectMeta {
                name: Some(dpu_name.to_string()),
                namespace: Some(TEST_NAMESPACE.to_string()),
                deletion_timestamp: Some(terminating_timestamp()),
                ..Default::default()
            },
            spec: DpuSpec {
                bfb: Some("bf-bundle".to_string()),
                bmc_ip: None,
                cluster: None,
                dpu_device_name: "dpu-001".to_string(),
                dpu_flavor: crate::flavor::DEFAULT_FLAVOR_NAME.to_string(),
                dpu_node_name: "node-dpu-001".to_string(),
                node_effect: DpuNodeEffect {
                    apply_on_label_change: None,
                    custom_action: None,
                    custom_label: None,
                    drain: None,
                    force: None,
                    hold: None,
                    no_effect: None,
                    node_maintenance_additional_requestors: None,
                    taint: None,
                },
                pci_address: None,
                serial_number: "SN123".to_string(),
                blue_field_software: None,
                secure_boot: None,
                astra_enabled: None,
            },
            status: Some(DpuStatus {
                phase: Some(DpuStatusPhase::Error),
                bmc_last_reset_time_before_restart: None,
                dpu_reconfig: None,
                post_provisioning_dpu_config: None,
                addresses: None,
                bf_cfg_file: None,
                bfb_file: None,
                bfb_version: None,
                conditions: None,
                dpf_version: None,
                dpu_install_interface: None,
                dpu_mode: None,
                firmware: None,
                observed_generation: None,
                pci_device: None,
                post_provisioning_node_effect: None,
                required_reset: None,
                agent_last_startup_time: None,
                agent_status: None,
                dpu_type: None,
                operational_conditions: None,
                previous_phase: None,
                redfish_task_id: None,
                secure_boot: None,
                deployment_mode: None,
                hostless: None,
                identity_mode: None,
                outdated: None,
                reboot_status: None,
            }),
        };
        check_cases_async(
            [
                Case {
                    scenario: "deletion overrides stale Ready status",
                    input: DpuStatusPhase::Ready,
                    expect: Yields((DpuPhase::Deleting, true, DpuPhase::Deleting)),
                },
                Case {
                    scenario: "deletion overrides stale Error status",
                    input: DpuStatusPhase::Error,
                    expect: Yields((DpuPhase::Deleting, true, DpuPhase::Deleting)),
                },
            ],
            |stale_phase| {
                let mut dpu = dpu.clone();
                let mock = &mock;
                let sdk = &sdk;
                async move {
                    dpu.status.as_mut().expect("DPU status").phase = Some(stale_phase);
                    mock.dpus
                        .write()
                        .unwrap()
                        .insert(format!("{}/{}", TEST_NAMESPACE, dpu_name), dpu);

                    let observation = sdk
                        .get_dpu_phase_observation("dpu-001", "node-dpu-001")
                        .await
                        .map_err(|error| error.to_string())?;
                    let phase = sdk
                        .get_dpu_phase("dpu-001", "node-dpu-001")
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok::<_, String>((observation.phase, observation.failure.is_none(), phase))
                }
            },
        )
        .await;
    }

    #[tokio::test]
    async fn test_namespace_isolation() {
        let mock = SdkMock::new();

        let sdk1 = DpfSdkBuilder::new(mock.clone(), "namespace-1", String::new())
            .build_without_resources()
            .await
            .unwrap();
        let sdk2 = DpfSdkBuilder::new(mock.clone(), "namespace-2", String::new())
            .build_without_resources()
            .await
            .unwrap();

        let info1 = DpuDeviceInfo {
            device_id: "dpu-001".to_string(),
            dpu_bmc_ip: "10.0.0.10".parse().unwrap(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            serial_number: "SN111".to_string(),
            dpu_machine_id: "dpu-111".to_string(),
            is_primary: true,
        };

        let info2 = DpuDeviceInfo {
            device_id: "dpu-002".to_string(),
            dpu_bmc_ip: "10.0.0.20".parse().unwrap(),
            host_bmc_ip: "10.0.0.2".parse().unwrap(),
            serial_number: "SN222".to_string(),
            dpu_machine_id: "dpu-222".to_string(),
            is_primary: false,
        };

        sdk1.register_dpu_device(info1, None).await.unwrap();
        sdk2.register_dpu_device(info2, None).await.unwrap();

        let devices1 = DpuDeviceRepository::list(&mock, "namespace-1")
            .await
            .unwrap();
        let devices2 = DpuDeviceRepository::list(&mock, "namespace-2")
            .await
            .unwrap();

        assert_eq!(devices1.len(), 1);
        assert_eq!(devices2.len(), 1);
        assert_eq!(devices1[0].spec.serial_number, "SN111");
        assert_eq!(devices2[0].spec.serial_number, "SN222");
    }

    #[tokio::test]
    async fn merge_dpu_device_node_labels_preserves_unrelated_labels() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let device_name = dpu_device_cr_name("dpu-001");
        let device = DPUDevice {
            metadata: ObjectMeta {
                name: Some(device_name.clone()),
                namespace: Some(TEST_NAMESPACE.to_string()),
                ..Default::default()
            },
            spec: DpuDeviceSpec {
                bmc_ip: None,
                bmc_port: None,
                number_of_p_fs: None,
                opn: None,
                pf0_name: None,
                psid: None,
                serial_number: "SN123456".to_string(),
                bmc_credential_secret_name: None,
                cluster: Some(DpuDeviceCluster {
                    node_annotations: Some(BTreeMap::from([(
                        "other-annotation".to_string(),
                        "other-value".to_string(),
                    )])),
                    node_labels: Some(BTreeMap::from([
                        ("other-controller".to_string(), "preserve".to_string()),
                        ("nico/extsvc-remove".to_string(), "enabled".to_string()),
                    ])),
                }),
                nic_device_count: None,
                values: None,
                bmc_factory_reset_policy: None,
            },
            status: None,
        };
        DpuDeviceRepository::create(&mock, &device).await.unwrap();

        sdk.merge_dpu_device_node_labels(
            "dpu-001",
            BTreeMap::from([
                ("nico/extsvc-add".to_string(), Some("enabled".to_string())),
                ("nico/extsvc-remove".to_string(), None),
            ]),
        )
        .await
        .unwrap();
        // Reapplying the same patch is the normal Ready-loop retry path and
        // must leave the resource in the same converged state.
        sdk.merge_dpu_device_node_labels(
            "dpu-001",
            BTreeMap::from([
                ("nico/extsvc-add".to_string(), Some("enabled".to_string())),
                ("nico/extsvc-remove".to_string(), None),
            ]),
        )
        .await
        .unwrap();

        assert_eq!(
            sdk.get_dpu_device_node_labels("dpu-001").await.unwrap(),
            BTreeMap::from([
                ("nico/extsvc-add".to_string(), "enabled".to_string()),
                ("other-controller".to_string(), "preserve".to_string()),
            ])
        );

        let updated = DpuDeviceRepository::get(&mock, &device_name, TEST_NAMESPACE)
            .await
            .unwrap()
            .unwrap();
        let cluster = updated.spec.cluster.unwrap();
        assert_eq!(
            cluster.node_annotations,
            Some(BTreeMap::from([(
                "other-annotation".to_string(),
                "other-value".to_string(),
            )]))
        );
        assert_eq!(
            cluster.node_labels,
            Some(BTreeMap::from([
                ("nico/extsvc-add".to_string(), "enabled".to_string()),
                ("other-controller".to_string(), "preserve".to_string()),
            ]))
        );
    }

    #[derive(Clone, Default)]
    struct SecretTrackingMock {
        secrets_written: Arc<std::sync::Mutex<Vec<String>>>,
        dpu_devices: Arc<RwLock<Vec<DPUDevice>>>,
    }

    #[async_trait]
    impl crate::repository::DpuDeviceRepository for SecretTrackingMock {
        async fn get(&self, name: &str, _ns: &str) -> Result<Option<DPUDevice>, DpfError> {
            Ok(self
                .dpu_devices
                .read()
                .unwrap()
                .iter()
                .find(|device| device.metadata.name.as_deref() == Some(name))
                .cloned())
        }

        async fn list(&self, _ns: &str) -> Result<Vec<DPUDevice>, DpfError> {
            Ok(self.dpu_devices.read().unwrap().clone())
        }

        async fn create(&self, device: &DPUDevice) -> Result<DPUDevice, DpfError> {
            self.dpu_devices.write().unwrap().push(device.clone());
            Ok(device.clone())
        }

        async fn patch(
            &self,
            _name: &str,
            _ns: &str,
            _patch: serde_json::Value,
        ) -> Result<(), DpfError> {
            Ok(())
        }

        async fn delete(&self, name: &str, _ns: &str) -> Result<(), DpfError> {
            self.dpu_devices
                .write()
                .unwrap()
                .retain(|device| device.metadata.name.as_deref() != Some(name));
            Ok(())
        }
    }

    #[async_trait]
    impl crate::repository::K8sConfigRepository for SecretTrackingMock {
        async fn create_configmap(
            &self,
            _name: &str,
            _ns: &str,
            _data: BTreeMap<String, String>,
        ) -> Result<bool, DpfError> {
            Ok(true)
        }

        async fn get_configmap(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<BTreeMap<String, String>>, DpfError> {
            Ok(None)
        }
        async fn apply_configmap(
            &self,
            _: &str,
            _: &str,
            _: BTreeMap<String, String>,
        ) -> Result<(), DpfError> {
            Ok(())
        }
        async fn get_secret(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<BTreeMap<String, Vec<u8>>>, DpfError> {
            Ok(None)
        }
        async fn create_secret_if_absent(
            &self,
            _name: &str,
            _ns: &str,
            data: BTreeMap<String, Vec<u8>>,
        ) -> Result<(), DpfError> {
            let mut secrets = self.secrets_written.lock().unwrap();
            if secrets.is_empty()
                && let Some(pw_bytes) = data.get("password")
            {
                secrets.push(String::from_utf8(pw_bytes.clone()).unwrap());
            }
            Ok(())
        }
    }

    #[async_trait]
    impl crate::repository::DpfOperatorConfigRepository for SecretTrackingMock {
        async fn get_version(&self, _: &str, _: &str) -> Result<String, DpfError> {
            Ok(crate::sdk::version::test_operator_version())
        }

        async fn get(
            &self,
            _name: &str,
            _ns: &str,
        ) -> Result<Option<crate::crds::dpfoperatorconfigs_generated::DPFOperatorConfig>, DpfError>
        {
            Ok(None)
        }

        async fn patch(&self, _: &str, _: &str, _: serde_json::Value) -> Result<(), DpfError> {
            Ok(())
        }
    }

    /// Provider that always reports a transient backend failure.
    struct TransientBmcPasswordFailureProvider;

    #[async_trait]
    impl BmcPasswordProvider for TransientBmcPasswordFailureProvider {
        async fn get_bmc_password(&self) -> Result<String, DpfError> {
            Err(DpfError::InvalidState("temporary backend failure".into()))
        }
    }

    struct InvalidatedBmcPasswordProvider;

    #[async_trait]
    impl BmcPasswordProvider for InvalidatedBmcPasswordProvider {
        async fn get_bmc_password(&self) -> Result<String, DpfError> {
            Err(DpfError::BmcPasswordSourceUnavailable(
                "local version 0 is missing".into(),
            ))
        }
    }

    struct MissingLocalV0BmcPasswordProvider;

    #[async_trait]
    impl BmcPasswordProvider for MissingLocalV0BmcPasswordProvider {
        async fn get_bmc_password(&self) -> Result<String, DpfError> {
            Err(DpfError::LocalBmcPasswordSourceUnavailable(
                "local version 0 is missing".into(),
            ))
        }
    }

    #[derive(Clone, Default)]
    struct MutableBmcPasswordProvider(Arc<RwLock<Option<String>>>);

    #[async_trait]
    impl BmcPasswordProvider for MutableBmcPasswordProvider {
        async fn get_bmc_password(&self) -> Result<String, DpfError> {
            self.0.read().unwrap().clone().ok_or_else(|| {
                DpfError::BmcPasswordSourceUnavailable("BMC credential is missing".to_string())
            })
        }
    }

    fn test_dpu_device_info() -> DpuDeviceInfo {
        DpuDeviceInfo {
            device_id: "dpu-001".to_string(),
            dpu_bmc_ip: "10.0.0.10".parse().unwrap(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            serial_number: "SN123456".to_string(),
            dpu_machine_id: "dpu-bbb".to_string(),
            is_primary: true,
        }
    }

    /// The bootstrap task retries transient source failures after initialization.
    #[tokio::test]
    async fn test_build_succeeds_on_transient_read_failure_with_bootstrap_configured() {
        let mock = SecretTrackingMock::default();

        let sdk = DpfSdkBuilder::new(
            mock.clone(),
            TEST_NAMESPACE,
            TransientBmcPasswordFailureProvider,
        )
        .with_bmc_secret_retry_interval(Duration::from_secs(3600))
        .build_without_resources()
        .await
        .expect("initialization tolerates a transient credential read failure");

        assert_eq!(sdk.namespace(), TEST_NAMESPACE);
        assert!(mock.secrets_written.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_build_tolerates_unavailable_source_with_bootstrap_configured() {
        let mock = SecretTrackingMock::default();

        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, InvalidatedBmcPasswordProvider)
            .with_bmc_secret_retry_interval(Duration::from_secs(3600))
            .build_without_resources()
            .await
            .expect("initialization defers an unavailable credential source");

        assert_eq!(sdk.namespace(), TEST_NAMESPACE);
        assert!(mock.secrets_written.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn local_v0_must_exist_before_startup() {
        let mock = SecretTrackingMock::default();
        let Err(error) =
            DpfSdkBuilder::new(mock, TEST_NAMESPACE, MissingLocalV0BmcPasswordProvider)
                .with_bmc_secret_retry_interval(Duration::from_secs(3600))
                .build_without_resources()
                .await
        else {
            panic!("authoritative local ownership without v0 must not activate");
        };

        assert!(
            matches!(&error, DpfError::LocalBmcPasswordSourceUnavailable(message) if message.contains("local version 0 is missing")),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn unavailable_credential_blocks_dpu_registration() {
        let mock = SecretTrackingMock::default();

        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, InvalidatedBmcPasswordProvider)
            .with_bmc_secret_retry_interval(Duration::from_secs(3600))
            .build_without_resources()
            .await
            .expect("a fresh DPF site may wait for a non-authoritative credential source");

        assert_eq!(sdk.namespace(), TEST_NAMESPACE);
        assert!(mock.secrets_written.lock().unwrap().is_empty());
        assert!(matches!(
            sdk.register_dpu_device(test_dpu_device_info(), None)
                .await,
            Err(DpfError::BmcPasswordSourceUnavailable(message))
                if message.contains("cannot register a DPUDevice")
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn dpu_registration_unblocks_after_credential_is_published() {
        let mock = SecretTrackingMock::default();
        let provider = MutableBmcPasswordProvider::default();
        let mut tasks = tokio::task::JoinSet::new();

        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, provider.clone())
            .with_bmc_secret_retry_interval(Duration::from_secs(60))
            .with_join_set(&mut tasks)
            .build_without_resources()
            .await
            .expect("a fresh DPF site may wait for a non-authoritative credential source");
        assert!(
            sdk.register_dpu_device(test_dpu_device_info(), None)
                .await
                .is_err()
        );

        *provider.0.write().unwrap() = Some("local-password".to_string());
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;

        sdk.register_dpu_device(test_dpu_device_info(), None)
            .await
            .expect("registration resumes after the shared credential is published");
        assert_eq!(
            mock.secrets_written.lock().unwrap().as_slice(),
            &["local-password"]
        );
        assert!(tasks.try_join_next().is_none());
    }

    /// Without a bootstrap task nothing would retry the read, so a transient
    /// source failure stays fatal rather than leaving the Secret absent.
    #[tokio::test]
    async fn test_build_fails_on_transient_read_failure_without_bootstrap_configured() {
        let mock = SecretTrackingMock::default();

        let Err(error) =
            DpfSdkBuilder::new(mock, TEST_NAMESPACE, TransientBmcPasswordFailureProvider)
                .build_without_resources()
                .await
        else {
            panic!("a transient BMC password failure with no bootstrap task is fatal");
        };

        assert!(
            matches!(error, DpfError::InvalidState(msg) if msg.contains("backend failure")),
            "unexpected error"
        );
    }

    /// Provides a detached service with explicit placement so lifecycle tests
    /// verify that caller-owned DaemonSet settings reach the DPF resource.
    fn test_dpu_service(name: &str) -> DetachedDpuServiceDefinition {
        DetachedDpuServiceDefinition {
            name: name.to_owned(),
            namespace: "another-namespace".to_owned(),
            labels: BTreeMap::from([("nico/extension-service-id".to_owned(), "id".to_owned())]),
            helm_chart: DetachedHelmChart {
                repo_url: "oci://registry.example.com/extensions".to_owned(),
                chart: "extension".to_owned(),
                version: "1.0.0".to_owned(),
                release_name: "extension-release".to_owned(),
                values: Some(BTreeMap::from([("replicas".to_owned(), json!(1))])),
            },
            deploy_in_cluster: Some(false),
            service_id: Some("extension-service-v1".to_owned()),
            security: DetachedDpuServiceSecurity {
                privileged: false,
                spiffe: true,
            },
            service_daemon_set: Some(crate::types::DetachedServiceDaemonSet {
                node_selector_labels: Some(BTreeMap::from([(
                    "nico/extension-service".to_owned(),
                    "enabled".to_owned(),
                )])),
                ..Default::default()
            }),
            interfaces: None,
        }
    }

    /// Verifies explicitly supplied DaemonSet fields survive conversion through
    /// the generated DPF type, including caller-selected placement.
    #[test]
    fn detached_dpu_service_daemon_set_fields_round_trip_through_checked_cr_type() {
        let mut service = test_dpu_service("extension-service");
        service.service_daemon_set = Some(crate::types::DetachedServiceDaemonSet {
            node_selector_labels: Some(BTreeMap::from([(
                "nico/extension-service".to_owned(),
                "enabled".to_owned(),
            )])),
            annotations: Some(BTreeMap::from([(
                "example.com/owner".to_owned(),
                "tenant".to_owned(),
            )])),
            labels: Some(BTreeMap::from([("app".to_owned(), "storage".to_owned())])),
            resources: Some(BTreeMap::from([(
                "nvidia.com/bf_sf".to_owned(),
                IntOrString::String("1".to_owned()),
            )])),
            update_strategy: Some(crate::types::DetachedServiceDaemonSetUpdateStrategy {
                strategy_type: Some("RollingUpdate".to_owned()),
                rolling_update: Some(crate::types::DetachedServiceDaemonSetRollingUpdate {
                    max_surge: None,
                    max_unavailable: Some(IntOrString::Int(1)),
                }),
            }),
        });

        // Convert through the checked CR type to exercise the SDK boundary.
        let observed = dpu_service_from_resource(dpu_service_to_resource(&service)).unwrap();
        let observed_security = observed.security.as_ref().unwrap();
        let observed_daemon_set = observed.service_daemon_set.unwrap();
        let expected_daemon_set = service.service_daemon_set.unwrap();

        // All caller-supplied fields must remain present.
        assert_eq!(observed.service_id, service.service_id);
        assert_eq!(observed_security.privileged, Some(false));
        assert!(observed_security.spiffe);
        assert_eq!(
            observed_daemon_set.annotations,
            expected_daemon_set.annotations
        );
        assert_eq!(observed_daemon_set.labels, expected_daemon_set.labels);
        assert_eq!(observed_daemon_set.resources, expected_daemon_set.resources);
        assert_eq!(
            observed_daemon_set.update_strategy,
            Some(json!({
                "type": "RollingUpdate",
                "rollingUpdate": {"maxUnavailable": 1},
            }))
        );
        assert!(observed_daemon_set.node_selector.is_some());
    }

    /// Verifies a networked DPUService retains its checked interface list and stable service
    /// identity.
    /// DPF requires these fields together before it can attach a service-side interface to the pod.
    #[test]
    fn detached_dpu_service_network_identity_round_trips_through_checked_cr_type() {
        // Add the one service-side parent that a networked registration exposes to DPF.
        let mut service = test_dpu_service("extension-service");
        service.service_id = Some("extsvc-stable-identity".to_string());
        service.interfaces = Some(vec!["extsvc-stable-identity-if0-svc".to_string()]);

        // Conversion through the generated type proves both required fields survive together.
        let observed = dpu_service_from_resource(dpu_service_to_resource(&service)).unwrap();
        assert_eq!(observed.service_id, service.service_id);
        assert_eq!(observed.interfaces, service.interfaces);
    }

    /// Verifies privileged opt-in survives while disabled SPIFFE and omitted DPF DaemonSet settings
    /// stay absent because the platform chart owns its privileged CNI daemon manifest.
    #[tokio::test]
    async fn dpu_service_absent_spiffe_and_daemon_set_round_trip_through_repository() {
        // Disable the two optional fields on a complete service; the helper supplies valid
        // metadata and Helm settings needed to exercise repository creation.
        let mut desired_service = test_dpu_service("detached-service");
        desired_service.security.privileged = true;
        desired_service.security.spiffe = false;
        desired_service.service_daemon_set = None;
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        // Create through DpfSdk and verify the repository response preserves both omissions.
        let created_service = sdk.create_dpu_service(&desired_service).await.unwrap();
        let created_security = created_service
            .security
            .as_ref()
            .expect("created service must retain its security object");
        assert_eq!(created_security.privileged, Some(true));
        assert!(!created_security.spiffe);
        assert!(created_service.service_daemon_set.is_none());

        // Inspect the stored checked CR because both fields must be absent from Kubernetes JSON.
        let stored_service = mock
            .services
            .read()
            .unwrap()
            .get(&SdkMock::ns_key(
                &desired_service.namespace,
                "detached-service",
            ))
            .cloned()
            .expect("created service must be stored");
        let stored_document = serde_json::to_value(stored_service).unwrap();
        assert_eq!(
            stored_document["spec"]["security"],
            json!({"privileged": true})
        );
        assert!(stored_document["spec"].get("serviceDaemonSet").is_none());

        // Reread through the public SDK operation to prove persistence preserves both omissions.
        let persisted_service = sdk
            .get_dpu_service("detached-service", &desired_service.namespace)
            .await
            .unwrap()
            .expect("created service must be observable");
        let persisted_security = persisted_service
            .security
            .as_ref()
            .expect("persisted service must retain its security object");
        assert_eq!(persisted_security.privileged, Some(true));
        assert!(!persisted_security.spiffe);
        assert!(persisted_service.service_daemon_set.is_none());
    }

    /// Verifies the serialized DPUService omits nodeSelector when no selector is
    /// supplied, so DPF can deploy the baseline service to all DPU nodes.
    #[test]
    fn detached_dpu_service_omits_absent_node_selector_from_checked_cr_type() {
        // Build a detached service with DaemonSet settings but no placement selector.
        let mut service = test_dpu_service("baseline-extension-service");
        service.service_daemon_set = Some(crate::types::DetachedServiceDaemonSet {
            node_selector_labels: None,
            labels: Some(BTreeMap::from([("app".to_owned(), "baseline".to_owned())])),
            ..Default::default()
        });

        // Check the serialized DPUService omits both selectors so neither
        // node selection nor cluster selection restricts deployment.
        let resource = serde_json::to_value(dpu_service_to_resource(&service)).unwrap();
        assert!(
            resource
                .pointer("/spec/serviceDaemonSet/nodeSelector")
                .is_none()
        );
        assert!(resource.pointer("/spec/dpuClusterSelector").is_none());
        assert_eq!(
            resource.pointer("/spec/serviceDaemonSet/labels/app"),
            Some(&json!("baseline"))
        );
    }

    /// Verifies detached DPUService create, observe, patch, and conditional delete preserve
    /// namespace, returned observations, and delete preconditions across `DpfSdk` and
    /// `DpuServiceRepository`.
    #[tokio::test]
    async fn dpu_service_lifecycle_delegates_to_repository() {
        // Build the checked SDK over an inspectable repository so every delegated mutation is
        // visible.
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();
        let service = test_dpu_service("extension-service");

        // Creation preserves the requested namespace even when the SDK uses another namespace.
        let created = sdk.create_dpu_service(&service).await.unwrap();
        assert_eq!(created.name.as_deref(), Some("extension-service"));
        assert_eq!(
            created.namespace.as_deref(),
            Some(service.namespace.as_str())
        );
        assert_eq!(created.uid.as_deref(), Some("created-service-uid"));
        assert_eq!(created.resource_version.as_deref(), Some("1"));
        let resource = mock
            .services
            .read()
            .unwrap()
            .get(&SdkMock::ns_key(&service.namespace, "extension-service"))
            .cloned()
            .unwrap();
        assert_eq!(
            serde_json::to_value(resource).unwrap(),
            json!({
                "apiVersion": "svc.dpu.nvidia.com/v1alpha1",
                "kind": "DPUService",
                "metadata": {
                    "labels": {"nico/extension-service-id": "id"},
                    "name": "extension-service",
                    "namespace": service.namespace,
                    "resourceVersion": "1",
                    "uid": "created-service-uid",
                },
                "spec": {
                    "deployInCluster": false,
                    "helmChart": {
                        "source": {
                            "chart": "extension",
                            "releaseName": "extension-release",
                            "repoURL": "oci://registry.example.com/extensions",
                            "version": "1.0.0",
                        },
                        "values": {"replicas": 1},
                    },
                    "security": {"privileged": false, "spiffe": {}},
                    "serviceID": "extension-service-v1",
                    "serviceDaemonSet": {
                        "nodeSelector": {
                            "nodeSelectorTerms": [{
                                "matchExpressions": [{
                                    "key": "nico/extension-service",
                                    "operator": "In",
                                    "values": ["enabled"],
                                }],
                            }],
                        },
                    },
                },
            })
        );

        // A lookup in the SDK's default namespace must not observe the custom resource.
        assert!(
            sdk.get_dpu_service("extension-service", TEST_NAMESPACE)
                .await
                .unwrap()
                .is_none()
        );

        // Derive deletion preconditions from the metadata returned by the repository.
        let observed = sdk
            .get_dpu_service("extension-service", &service.namespace)
            .await
            .unwrap()
            .expect("created service can be observed");
        assert_eq!(observed.uid.as_deref(), Some("created-service-uid"));
        assert_eq!(observed.resource_version.as_deref(), Some("1"));
        assert!(!observed.is_deleting);
        let preconditions = observed
            .delete_preconditions()
            .expect("observed service has complete deletion identity");

        // A deletion timestamp remains observable so controllers wait on finalizers.
        mock.services
            .write()
            .unwrap()
            .get_mut(&SdkMock::ns_key(&service.namespace, "extension-service"))
            .expect("created service is retained by the mock")
            .metadata
            .deletion_timestamp = Some(terminating_timestamp());
        assert!(
            sdk.get_dpu_service("extension-service", &service.namespace)
                .await
                .unwrap()
                .expect("finalizer-held service can be observed")
                .is_deleting
        );

        // Apply a mutable JSON patch and require the returned DPUService identity and fields to
        // match the stored object.
        let patch = serde_json::json!([
            {"op": "add", "path": "/spec/paused", "value": true},
        ]);
        let patched = sdk
            .patch_dpu_service("extension-service", &service.namespace, patch.clone())
            .await
            .unwrap();
        assert_eq!(patched.paused, Some(true));
        assert_eq!(patched.uid.as_deref(), Some("created-service-uid"));
        assert_eq!(patched.resource_version.as_deref(), Some("1"));
        assert_eq!(
            *mock.service_patch.read().unwrap(),
            Some((
                "extension-service".to_string(),
                service.namespace.clone(),
                patch,
            ))
        );

        // Conditional delete forwards both observed identities before removing the namespaced
        // object.
        sdk.delete_dpu_service("extension-service", &service.namespace, &preconditions)
            .await
            .unwrap();
        assert_eq!(
            *mock.service_delete_preconditions.read().unwrap(),
            Some((
                "extension-service".to_string(),
                service.namespace.clone(),
                preconditions,
            ))
        );
        assert!(
            sdk.get_dpu_service("extension-service", &service.namespace)
                .await
                .unwrap()
                .is_none()
        );
    }

    fn terminating_timestamp() -> k8s_openapi::apimachinery::pkg::apis::meta::v1::Time {
        k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
            k8s_openapi::jiff::Timestamp::UNIX_EPOCH,
        )
    }

    #[tokio::test]
    async fn test_register_dpu_device_fails_when_terminating() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let terminating_device = DPUDevice {
            metadata: ObjectMeta {
                name: Some(dpu_device_cr_name("dpu-001")),
                namespace: Some(TEST_NAMESPACE.to_string()),
                deletion_timestamp: Some(terminating_timestamp()),
                ..Default::default()
            },
            spec: DpuDeviceSpec {
                bmc_ip: Some("10.0.0.10".to_string()),
                bmc_port: Some(443),
                number_of_p_fs: Some(1),
                opn: None,
                pf0_name: None,
                psid: None,
                serial_number: "SN123456".to_string(),
                bmc_credential_secret_name: None,
                cluster: None,
                nic_device_count: None,
                values: None,
                bmc_factory_reset_policy: None,
            },
            status: None,
        };
        mock.devices
            .write()
            .unwrap()
            .insert(SdkMock::key(&terminating_device), terminating_device);

        let info = DpuDeviceInfo {
            device_id: "dpu-001".to_string(),
            dpu_bmc_ip: "10.0.0.10".parse().unwrap(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            serial_number: "SN123456".to_string(),
            dpu_machine_id: "dpu-bbb".to_string(),
            is_primary: true,
        };
        let err = sdk.register_dpu_device(info, None).await.unwrap_err();
        assert!(
            matches!(err, DpfError::InvalidState(_)),
            "expected InvalidState, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_register_dpu_device_ok_when_existing_not_terminating() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let existing_device = DPUDevice {
            metadata: ObjectMeta {
                name: Some(dpu_device_cr_name("dpu-001")),
                namespace: Some(TEST_NAMESPACE.to_string()),
                ..Default::default()
            },
            spec: DpuDeviceSpec {
                bmc_ip: Some("10.0.0.10".to_string()),
                bmc_port: Some(443),
                number_of_p_fs: Some(1),
                opn: None,
                pf0_name: None,
                psid: None,
                serial_number: "SN123456".to_string(),
                bmc_credential_secret_name: None,
                cluster: None,
                nic_device_count: None,
                values: Some(BTreeMap::new()),
                bmc_factory_reset_policy: None,
            },
            status: None,
        };
        mock.devices
            .write()
            .unwrap()
            .insert(SdkMock::key(&existing_device), existing_device);

        let info = DpuDeviceInfo {
            device_id: "dpu-001".to_string(),
            dpu_bmc_ip: "10.0.0.10".parse().unwrap(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            serial_number: "SN123456".to_string(),
            dpu_machine_id: "dpu-bbb".to_string(),
            is_primary: true,
        };
        // An existing DPUDevice is left untouched, so a retry does not need a
        // complete Astra NIC declarations just to re-validate creation-only values.
        let expected = ExpectedMachine {
            id: None,
            bmc_mac_address: "02:00:00:00:00:01".parse().unwrap(),
            data: Default::default(),
        };
        sdk.register_dpu_device(
            info,
            Some((
                &expected,
                AstraRoutePrefixes {
                    rail_route_prefix_len: 16,
                    software_plane_route_prefix_len: 13,
                },
            )),
        )
        .await
        .unwrap();

        // This branch is a deliberate no-op: an existing, non-terminating device is left
        // alone. `.unwrap()` only said no error came back -- assert no second device was
        // created alongside it, which is the whole of what "left alone" means here.
        assert_eq!(mock.devices.read().unwrap().len(), 1);
    }

    #[derive(Clone, Default)]
    struct DuplicateSerialDeviceMock {
        dpu_devices: Arc<RwLock<Vec<DPUDevice>>>,
        /// When set, `create` returns this (reason, field, message) admission
        /// rejection instead of the duplicate-serial one.
        create_override: Option<(&'static str, &'static str, &'static str)>,
        /// When set, `list` fails (for the best-effort lookup path).
        list_fails: bool,
    }

    #[async_trait]
    impl crate::repository::DpuDeviceRepository for DuplicateSerialDeviceMock {
        async fn get(&self, name: &str, _ns: &str) -> Result<Option<DPUDevice>, DpfError> {
            Ok(self
                .dpu_devices
                .read()
                .unwrap()
                .iter()
                .find(|device| device.metadata.name.as_deref() == Some(name))
                .cloned())
        }

        async fn list(&self, _ns: &str) -> Result<Vec<DPUDevice>, DpfError> {
            if self.list_fails {
                Err(DpfError::KubeError(kube::Error::Api(Box::new(
                    kube::core::Status {
                        code: 500,
                        message: "list unavailable in test".to_string(),
                        ..Default::default()
                    },
                ))))
            } else {
                Ok(self.dpu_devices.read().unwrap().clone())
            }
        }

        async fn create(&self, _device: &DPUDevice) -> Result<DPUDevice, DpfError> {
            // Simulates the real admission webhook rejecting a duplicate
            // `spec.serialNumber` claimed by some other, differently-named
            // DPUDevice -- not the same-name 409 the `is_already_exists`/
            // `is_conflict` branch already handles.
            let (reason, field, message) = self.create_override.unwrap_or((
                "FieldValueDuplicate",
                "spec.serialNumber",
                "Duplicate value: \"SN123456\"",
            ));
            Err(DpfError::KubeError(invalid_field_error(
                reason, field, message,
            )))
        }

        async fn patch(
            &self,
            _name: &str,
            _ns: &str,
            _patch: serde_json::Value,
        ) -> Result<(), DpfError> {
            Ok(())
        }

        async fn delete(&self, _name: &str, _ns: &str) -> Result<(), DpfError> {
            Ok(())
        }
    }

    #[async_trait]
    impl crate::repository::K8sConfigRepository for DuplicateSerialDeviceMock {
        async fn create_configmap(
            &self,
            _name: &str,
            _ns: &str,
            _data: BTreeMap<String, String>,
        ) -> Result<bool, DpfError> {
            Ok(true)
        }

        async fn get_configmap(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<BTreeMap<String, String>>, DpfError> {
            Ok(None)
        }
        async fn apply_configmap(
            &self,
            _: &str,
            _: &str,
            _: BTreeMap<String, String>,
        ) -> Result<(), DpfError> {
            Ok(())
        }
        async fn get_secret(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<BTreeMap<String, Vec<u8>>>, DpfError> {
            Ok(None)
        }
        async fn create_secret_if_absent(
            &self,
            _name: &str,
            _ns: &str,
            _data: BTreeMap<String, Vec<u8>>,
        ) -> Result<(), DpfError> {
            Ok(())
        }
    }

    #[async_trait]
    impl crate::repository::DpfOperatorConfigRepository for DuplicateSerialDeviceMock {
        async fn get_version(&self, _: &str, _: &str) -> Result<String, DpfError> {
            Ok(crate::sdk::version::test_operator_version())
        }

        async fn get(
            &self,
            _name: &str,
            _ns: &str,
        ) -> Result<Option<crate::crds::dpfoperatorconfigs_generated::DPFOperatorConfig>, DpfError>
        {
            Ok(None)
        }

        async fn patch(&self, _: &str, _: &str, _: serde_json::Value) -> Result<(), DpfError> {
            Ok(())
        }
    }

    /// A 422 Invalid rejection from the DPUDevice admission webhook carrying a
    /// `spec.serialNumber` cause, as the real webhook returns for a duplicate
    /// serial under a different CR name.
    fn invalid_field_error(reason: &str, field: &str, message: &str) -> kube::Error {
        kube::Error::Api(Box::new(kube::core::Status {
            code: 422,
            message: "DPUDevice.api: admission webhook denied the request".to_string(),
            reason: "Invalid".to_string(),
            details: Some(kube::core::response::StatusDetails {
                name: String::new(),
                group: String::new(),
                kind: String::new(),
                uid: String::new(),
                retry_after_seconds: 0,
                causes: vec![kube::core::response::StatusCause {
                    reason: reason.to_string(),
                    message: message.to_string(),
                    field: field.to_string(),
                }],
            }),
            ..Default::default()
        }))
    }

    #[tokio::test]
    async fn test_register_dpu_device_reports_colliding_cr_on_duplicate_serial() {
        let mock = DuplicateSerialDeviceMock::default();
        let colliding = DPUDevice {
            metadata: ObjectMeta {
                name: Some("mt2501602kvr".to_string()),
                namespace: Some(TEST_NAMESPACE.to_string()),
                ..Default::default()
            },
            spec: DpuDeviceSpec {
                bmc_ip: Some("10.0.0.10".to_string()),
                bmc_port: Some(443),
                number_of_p_fs: Some(1),
                opn: None,
                pf0_name: None,
                psid: None,
                serial_number: "SN123456".to_string(),
                bmc_credential_secret_name: None,
                cluster: None,
                nic_device_count: None,
                values: None,
                bmc_factory_reset_policy: None,
            },
            status: None,
        };
        mock.dpu_devices.write().unwrap().push(colliding);

        let sdk = DpfSdkBuilder::new(mock, TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        // test_dpu_device_info() names a device ("dpu-001" / "SN123456") that does not
        // collide by CR name with the pre-seeded "mt2501602kvr" -- only by serial number,
        // which is exactly the gap the is_already_exists/is_conflict branch cannot catch.
        let err = sdk
            .register_dpu_device(test_dpu_device_info(), None)
            .await
            .unwrap_err();
        let DpfError::InvalidState(message) = err else {
            panic!("expected InvalidState naming the colliding CR, got: {err:?}");
        };
        assert!(
            message.contains("mt2501602kvr"),
            "error should name the colliding DPUDevice: {message}"
        );
    }

    /// A `spec.serialNumber` cause that is *not* a duplicate (e.g. the
    /// FieldValueInvalid the API server returns for an empty serial) must keep
    /// its original admission error instead of the false-collision diagnosis.
    #[tokio::test]
    async fn test_register_dpu_device_keeps_original_error_for_non_duplicate_serial_cause() {
        let mock = DuplicateSerialDeviceMock {
            create_override: Some((
                "FieldValueInvalid",
                "spec.serialNumber",
                "Invalid value: \"\": spec.serialNumber in body should be at least 1 chars long",
            )),
            ..Default::default()
        };

        let sdk = DpfSdkBuilder::new(mock, TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let err = sdk
            .register_dpu_device(test_dpu_device_info(), None)
            .await
            .unwrap_err();
        // The admission rejection itself surfaces -- no InvalidState
        // "already claimed" message for a validation error.
        assert!(
            matches!(
                err,
                DpfError::KubeError(kube::Error::Api(ref status))
                    if status.message.contains("admission webhook denied the request")
            ),
            "expected the original admission error, got: {err:?}"
        );
    }

    /// If the diagnostic lookup fails after a duplicate-serial rejection, the
    /// admission rejection itself is returned, not the lookup error.
    #[tokio::test]
    async fn test_register_dpu_device_returns_admission_error_when_diagnosis_lookup_fails() {
        let mock = DuplicateSerialDeviceMock {
            list_fails: true,
            ..Default::default()
        };

        let sdk = DpfSdkBuilder::new(mock, TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let err = sdk
            .register_dpu_device(test_dpu_device_info(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                DpfError::KubeError(kube::Error::Api(ref status))
                    if status.message.contains("admission webhook denied the request")
            ),
            "expected the admission error to survive the failed lookup, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_register_dpu_node_fails_when_terminating() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let node_name = dpu_node_cr_name("host-001");
        let terminating_node = DPUNode {
            metadata: ObjectMeta {
                name: Some(node_name.clone()),
                namespace: Some(TEST_NAMESPACE.to_string()),
                deletion_timestamp: Some(terminating_timestamp()),
                ..Default::default()
            },
            spec: DpuNodeSpec {
                dpus: Some(vec![]),
                node_dms_address: None,
                node_reboot_method: None,
            },
            status: None,
        };
        mock.nodes
            .write()
            .unwrap()
            .insert(SdkMock::key(&terminating_node), terminating_node);

        let info = DpuNodeInfo {
            node_id: "host-001".to_string(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            host_machine_id: "host-machine-001".to_string(),
            device_ids: vec!["dpu-001".to_string()],
            deployment_type: DpuDeploymentType::Bf3,
        };
        let err = sdk.register_dpu_node(info).await.unwrap_err();
        assert!(
            matches!(err, DpfError::InvalidState(_)),
            "expected InvalidState, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_register_dpu_node_ok_when_existing_not_terminating() {
        let mock = SdkMock::new();
        let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NAMESPACE, String::new())
            .build_without_resources()
            .await
            .unwrap();

        let node_name = dpu_node_cr_name("host-001");
        let existing_node = DPUNode {
            metadata: ObjectMeta {
                name: Some(node_name.clone()),
                namespace: Some(TEST_NAMESPACE.to_string()),
                ..Default::default()
            },
            spec: DpuNodeSpec {
                dpus: Some(vec![]),
                node_dms_address: None,
                node_reboot_method: None,
            },
            status: None,
        };
        mock.nodes
            .write()
            .unwrap()
            .insert(SdkMock::key(&existing_node), existing_node);

        let info = DpuNodeInfo {
            node_id: "host-001".to_string(),
            host_bmc_ip: "10.0.0.1".parse().unwrap(),
            host_machine_id: "host-machine-001".to_string(),
            device_ids: vec!["dpu-001".to_string()],
            deployment_type: DpuDeploymentType::Bf3,
        };
        sdk.register_dpu_node(info).await.unwrap();

        // Same no-op branch for nodes.
        assert_eq!(mock.nodes.read().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_create_dpu_flavor_fresh() {
        let mock = SdkMock::new();
        let config = flavor_test_config();
        let resolved = resolve_initialization_inventory(&config, None).unwrap();
        let name = create_dpu_flavor(&mock, TEST_NAMESPACE, &config, &resolved)
            .await
            .unwrap();

        // Returned name should have the expected "<prefix>-<hex>" shape.
        assert!(
            name.starts_with(crate::flavor::DEFAULT_FLAVOR_NAME),
            "flavor name should start with the default prefix; got {name}"
        );
        assert_ne!(
            name,
            crate::flavor::DEFAULT_FLAVOR_NAME,
            "name must include hash suffix"
        );

        // The flavor must actually be stored in the mock.
        let stored = DpuFlavorRepository::get(&mock, &name, TEST_NAMESPACE)
            .await
            .unwrap();
        assert!(stored.is_some(), "created flavor should be retrievable");
    }

    #[tokio::test]
    async fn test_create_dpu_flavor_fresh_with_proxy() {
        let mock = SdkMock::new();
        let proxy = DpfProxyDetails {
            https_proxy: "http://proxy.corp:3128".to_string(),
            no_proxy: vec!["10.0.0.0/8".to_string()],
        };
        let config = InitDpfResourcesConfigBuilder::default()
            .proxy(proxy)
            .build()
            .expect("proxy flavor test configuration must be valid");
        let resolved = resolve_initialization_inventory(&config, None).unwrap();
        let name_with_proxy = create_dpu_flavor(&mock, TEST_NAMESPACE, &config, &resolved)
            .await
            .unwrap();

        // Proxy flavor must get a different hash than the no-proxy flavor.
        let name_no_proxy = {
            let f = crate::flavor::default_flavor(TEST_NAMESPACE, &None).unwrap();
            f.unique_name(crate::flavor::DEFAULT_FLAVOR_NAME).unwrap()
        };
        assert_ne!(
            name_with_proxy, name_no_proxy,
            "proxy and no-proxy flavors must produce distinct names"
        );
    }

    #[tokio::test]
    async fn test_create_dpu_flavor_fresh_with_registry_mirrors() {
        let mock = SdkMock::new();
        let config = InitDpfResourcesConfigBuilder::default()
            .registry_mirrors(vec![DpfRegistryMirror {
                upstream: "nvcr.io".to_string(),
                mirror: "https://registry.example.com".to_string(),
                override_path: false,
                server: None,
                ca_pem: None,
                dial_timeout: None,
            }])
            .build()
            .expect("registry mirror flavor test configuration must be valid");
        let resolved = resolve_initialization_inventory(&config, None).unwrap();
        let name = create_dpu_flavor(&mock, TEST_NAMESPACE, &config, &resolved)
            .await
            .unwrap();

        let stored = DpuFlavorRepository::get(&mock, &name, TEST_NAMESPACE)
            .await
            .unwrap()
            .expect("created flavor should be retrievable");
        assert!(
            stored
                .spec
                .config_files
                .unwrap_or_default()
                .iter()
                .any(|file| file.path == "/etc/containerd/certs.d/nvcr.io/hosts.toml"),
            "the configured mirror must reach the created flavor"
        );
    }

    #[tokio::test]
    async fn test_create_dpu_flavor_template_with_registry_mirrors() {
        let mock = SdkMock::new();
        let config = InitDpfResourcesConfigBuilder::default()
            .deployment_scoped_service_interfaces(true)
            .deployment_type(DpuDeploymentType::Bf4Astra)
            .registry_mirrors(vec![DpfRegistryMirror {
                upstream: "nvcr.io".to_string(),
                mirror: "https://registry.example.com".to_string(),
                override_path: false,
                server: None,
                ca_pem: None,
                dial_timeout: None,
            }])
            .build()
            .expect("Astra registry mirror test configuration must be valid");
        let resolved = resolve_initialization_inventory(&config, None).unwrap();
        let name = create_dpu_flavor_template(&mock, TEST_NAMESPACE, &config, &resolved)
            .await
            .unwrap();

        let stored = DpuFlavorTemplateRepository::get(&mock, &name, TEST_NAMESPACE)
            .await
            .unwrap()
            .expect("created flavor template should be retrievable");
        assert!(
            serde_json::to_string(&stored)
                .unwrap()
                .contains("/etc/containerd/certs.d/nvcr.io/hosts.toml"),
            "the configured mirror must reach the created flavor template"
        );
    }

    /// Verifies a malformed registry mirror fails `build()`, before initialization writes anything.
    #[test]
    fn initialization_rejects_malformed_registry_mirrors() {
        let config =
            InitDpfResourcesConfigBuilder::default().registry_mirrors(vec![DpfRegistryMirror {
                upstream: "nvcr.io/nvidia".to_string(),
                mirror: "https://registry.example.com".to_string(),
                override_path: false,
                server: None,
                ca_pem: None,
                dial_timeout: None,
            }]);

        assert!(matches!(
            config.build(),
            Err(DpfError::ConfigError(message)) if message.contains("nvcr.io/nvidia")
        ));
    }

    #[tokio::test]
    async fn test_create_dpu_flavor_disappeared_after_conflict() {
        // Simulate a race: create() returns AlreadyExists but the flavor is gone by the time we
        // call get() — the function should return InvalidState rather than panic.

        // We need a mock whose create() always returns AlreadyExists but get() returns None.
        // Achieve this by pre-inserting then removing the flavor so the key is gone, and
        // instead rely on the fact that SdkMock::create returns AlreadyExists only when the
        // key is present — so we simply insert a *different* key so create conflicts but the
        // flavor we look up is absent.
        //
        // Easier: insert the flavor under a wrong key so `create` finds a key collision on the
        // real key (it won't), or just verify the existing None branch indirectly.
        //
        // The cleanest approach: build a custom mock that always errors on create.
        #[derive(Clone, Default)]
        struct AlwaysConflictsMock {
            // empty — get() will always return None
        }

        #[async_trait::async_trait]
        impl DpuFlavorRepository for AlwaysConflictsMock {
            async fn get(&self, _name: &str, _ns: &str) -> Result<Option<DPUFlavor>, DpfError> {
                Ok(None)
            }
            async fn create(&self, f: &DPUFlavor) -> Result<DPUFlavor, DpfError> {
                Err(already_exists_error(f.meta().name.as_deref().unwrap_or("")))
            }
        }

        let mock = AlwaysConflictsMock::default();
        let config = flavor_test_config();
        let resolved = resolve_initialization_inventory(&config, None).unwrap();
        let err = create_dpu_flavor(&mock, TEST_NAMESPACE, &config, &resolved)
            .await
            .unwrap_err();

        assert!(
            matches!(err, DpfError::InvalidState(_)),
            "expected InvalidState when flavor disappears after conflict; got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_create_dpu_flavor_fails_when_terminating() {
        let mock = SdkMock::new();
        let mut flavor = crate::flavor::default_flavor(TEST_NAMESPACE, &None).unwrap();
        // Use the hash-derived name so the mock key matches what create_dpu_flavor will use.
        let hash_name = flavor
            .unique_name(crate::flavor::DEFAULT_FLAVOR_NAME)
            .unwrap();
        flavor.metadata.name = Some(hash_name);
        let mut terminating_flavor = flavor.clone();
        terminating_flavor.metadata.deletion_timestamp = Some(terminating_timestamp());
        mock.flavors
            .write()
            .unwrap()
            .insert(SdkMock::key(&terminating_flavor), terminating_flavor);

        let config = flavor_test_config();
        let resolved = resolve_initialization_inventory(&config, None).unwrap();
        let err = create_dpu_flavor(&mock, TEST_NAMESPACE, &config, &resolved)
            .await
            .unwrap_err();
        assert!(
            matches!(err, DpfError::InvalidState(_)),
            "expected InvalidState, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_create_dpu_flavor_ok_when_existing_not_terminating() {
        let mock = SdkMock::new();
        let mut flavor = crate::flavor::default_flavor(TEST_NAMESPACE, &None).unwrap();
        // Use the hash-derived name so the mock key matches what create_dpu_flavor will use.
        flavor.metadata.name = Some(
            flavor
                .unique_name(crate::flavor::DEFAULT_FLAVOR_NAME)
                .unwrap(),
        );
        let flavor_name = flavor.metadata.name.clone().unwrap();
        mock.flavors
            .write()
            .unwrap()
            .insert(SdkMock::key(&flavor), flavor);

        let expected_name = flavor_name.clone();
        let config = flavor_test_config();
        let resolved = resolve_initialization_inventory(&config, None).unwrap();
        let returned = create_dpu_flavor(&mock, TEST_NAMESPACE, &config, &resolved)
            .await
            .unwrap();

        // The whole contract of this branch is "reuse what's already there". `.unwrap()`
        // only proved it didn't error -- so check it hands back the existing flavor's name
        // and, more to the point, that it didn't quietly create a second one alongside it.
        assert_eq!(returned, expected_name);
        assert_eq!(mock.flavors.read().unwrap().len(), 1);
    }

    #[derive(Clone, Default)]
    struct BfbMock {
        bfbs: Arc<RwLock<BTreeMap<String, BFB>>>,
    }

    #[async_trait]
    impl crate::repository::BfbRepository for BfbMock {
        async fn get(&self, name: &str, ns: &str) -> Result<Option<BFB>, DpfError> {
            Ok(self
                .bfbs
                .read()
                .unwrap()
                .get(&format!("{ns}/{name}"))
                .cloned())
        }
        async fn list(&self, ns: &str) -> Result<Vec<BFB>, DpfError> {
            let prefix = format!("{ns}/");
            Ok(self
                .bfbs
                .read()
                .unwrap()
                .iter()
                .filter(|(k, _)| k.starts_with(&prefix))
                .map(|(_, v)| v.clone())
                .collect())
        }
        async fn create(&self, bfb: &BFB) -> Result<BFB, DpfError> {
            let key = format!(
                "{}/{}",
                bfb.meta().namespace.as_deref().unwrap_or(""),
                bfb.meta().name.as_deref().unwrap_or("")
            );
            let mut store = self.bfbs.write().unwrap();
            if store.contains_key(&key) {
                return Err(already_exists_error(
                    bfb.meta().name.as_deref().unwrap_or(""),
                ));
            }
            store.insert(key, bfb.clone());
            Ok(bfb.clone())
        }
        async fn delete(&self, name: &str, ns: &str) -> Result<(), DpfError> {
            self.bfbs.write().unwrap().remove(&format!("{ns}/{name}"));
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_create_bfb_deterministic_name() {
        let url = "http://example.com/some.bfb";
        let name1 = create_bfb(&BfbMock::default(), TEST_NAMESPACE, url)
            .await
            .unwrap();
        let name2 = create_bfb(&BfbMock::default(), TEST_NAMESPACE, url)
            .await
            .unwrap();
        assert_eq!(name1, name2, "same URL must produce the same BFB name");
        assert!(name1.starts_with("bf-bundle-"));
    }

    #[tokio::test]
    async fn test_create_bfb_name_valid_k8s() {
        let url = "http://example.com/UPPER_case/special?chars=true&foo=bar#fragment";
        let name = create_bfb(&BfbMock::default(), TEST_NAMESPACE, url)
            .await
            .unwrap();
        assert!(name.len() <= 253, "name length {} exceeds 253", name.len());
        assert!(
            name.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.'),
            "name contains invalid characters: {name}"
        );
        assert!(
            name.chars().next().unwrap().is_ascii_alphanumeric(),
            "name must start with alphanumeric: {name}"
        );
        assert!(
            name.chars().last().unwrap().is_ascii_alphanumeric(),
            "name must end with alphanumeric: {name}"
        );
    }

    #[tokio::test]
    async fn test_create_bfb_different_urls_different_names() {
        let mock = BfbMock::default();
        let name_a = create_bfb(&mock, TEST_NAMESPACE, "http://a.example.com/a.bfb")
            .await
            .unwrap();
        let name_b = create_bfb(&mock, TEST_NAMESPACE, "http://b.example.com/b.bfb")
            .await
            .unwrap();
        assert_ne!(name_a, name_b);
    }

    #[tokio::test]
    async fn test_create_bfb_reuses_existing() {
        let mock = BfbMock::default();
        let url = "http://example.com/reuse.bfb";
        let name1 = create_bfb(&mock, TEST_NAMESPACE, url).await.unwrap();
        let name2 = create_bfb(&mock, TEST_NAMESPACE, url).await.unwrap();
        assert_eq!(name1, name2);
        assert_eq!(
            mock.bfbs.read().unwrap().len(),
            1,
            "only one BFB should exist"
        );
    }

    /// `verify_node_labels` against a `TestLabeler` (which requires the single
    /// label `test/node=true`): a node carries the current labels only when its
    /// `metadata.labels` is a superset of the labeler's `node_labels()`. A
    /// missing node verifies as `true` because it will be (re)created with the
    /// current labels. Each row seeds one node state and asserts the verdict.
    ///
    /// Folds the six former `test_verify_node_labels_*` cases.
    #[tokio::test]
    async fn verify_node_labels_against_seeded_node() {
        use carbide_test_support::Outcome::Yields;
        use carbide_test_support::{Case, check_cases_async};

        /// What the mock's node store holds before the check runs.
        enum Seeded {
            /// No node at all under the queried name.
            Absent,
            /// A node created through `register_dpu_node`, so it carries
            /// whatever labels the labeler currently produces.
            RegisteredByLabeler,
            /// A node inserted directly with these `metadata.labels`
            /// (`None` means the labels field is absent entirely).
            WithLabels(Option<BTreeMap<String, String>>),
        }

        struct Row {
            /// Pre-existing node state in the mock.
            seeded: Seeded,
            /// Node name passed to `verify_node_labels`.
            query: &'static str,
        }

        // Build the per-row mock + SDK, seed the node, run the check.
        let run = |row: Row| async move {
            let mock = SdkMock::new();
            // A node seeded with explicit labels is inserted before the SDK is
            // built; `RegisteredByLabeler` is handled after the build (it needs
            // the SDK to apply the labeler); `Absent` seeds nothing.
            if let Seeded::WithLabels(labels) = &row.seeded {
                let node = DPUNode {
                    metadata: ObjectMeta {
                        name: Some("node-host-001".to_string()),
                        namespace: Some(TEST_NAMESPACE.to_string()),
                        labels: labels.clone(),
                        ..Default::default()
                    },
                    spec: DpuNodeSpec {
                        dpus: Some(vec![]),
                        node_dms_address: None,
                        node_reboot_method: None,
                    },
                    status: None,
                };
                mock.nodes
                    .write()
                    .unwrap()
                    .insert(SdkMock::key(&node), node);
            }

            let sdk = DpfSdkBuilder::new(mock, TEST_NAMESPACE, String::new())
                .with_labeler(TestLabeler)
                .build_without_resources()
                .await
                .unwrap();

            if matches!(row.seeded, Seeded::RegisteredByLabeler) {
                sdk.register_dpu_node(DpuNodeInfo {
                    node_id: "host-001".to_string(),
                    host_bmc_ip: "10.0.0.1".parse().unwrap(),
                    host_machine_id: "host-machine-001".to_string(),
                    device_ids: vec!["dpu-001".to_string()],
                    deployment_type: DpuDeploymentType::Bf3,
                })
                .await
                .unwrap();
            }

            // DpfError isn't PartialEq, so render it to a String for the
            // table's Outcome comparison; these rows all expect success anyway.
            sdk.verify_node_labels(row.query, DpuDeploymentType::Bf3)
                .await
                .map_err(|e| e.to_string())
        };

        check_cases_async(
            [
                Case {
                    scenario: "node registered by labeler has current labels",
                    input: Row {
                        seeded: Seeded::RegisteredByLabeler,
                        query: "node-host-001",
                    },
                    expect: Yields(true),
                },
                Case {
                    scenario: "missing node verifies true (created with current labels)",
                    input: Row {
                        seeded: Seeded::Absent,
                        query: "node-does-not-exist",
                    },
                    expect: Yields(true),
                },
                Case {
                    scenario: "stale labels (none of the required keys) -> false",
                    input: Row {
                        seeded: Seeded::WithLabels(Some(BTreeMap::from([(
                            "old/stale-label".to_string(),
                            "true".to_string(),
                        )]))),
                        query: "node-host-001",
                    },
                    expect: Yields(false),
                },
                Case {
                    scenario: "no labels field at all -> false",
                    input: Row {
                        seeded: Seeded::WithLabels(None),
                        query: "node-host-001",
                    },
                    expect: Yields(false),
                },
                Case {
                    scenario: "superset of required labels -> true",
                    input: Row {
                        seeded: Seeded::WithLabels(Some(BTreeMap::from([
                            ("test/node".to_string(), "true".to_string()),
                            ("extra/label".to_string(), "extra-value".to_string()),
                        ]))),
                        query: "node-host-001",
                    },
                    expect: Yields(true),
                },
                Case {
                    scenario: "required key present but wrong value -> false",
                    input: Row {
                        seeded: Seeded::WithLabels(Some(BTreeMap::from([(
                            "test/node".to_string(),
                            "false".to_string(),
                        )]))),
                        query: "node-host-001",
                    },
                    expect: Yields(false),
                },
            ],
            run,
        )
        .await;
    }

    const TEST_FLAVOR: &str = "test-flavor";

    fn deployment_with(source: DpuProvisioningSource, flavor: &str) -> DPUDeployment {
        build_deployment(
            &[],
            "test-deployment",
            &source,
            flavor,
            TEST_NAMESPACE,
            &[],
            BTreeMap::new(),
            DpuDeploymentType::Bf3,
        )
    }

    /// Build a DPU through serde so the literal only names the fields each test
    /// cares about; every other CRD field defaults, and adding one upstream does
    /// not churn these tests.
    fn dpu_with(
        bfb: Option<&str>,
        blue_field_software: Option<&str>,
        flavor: &str,
        installed_bfb_file: Option<&str>,
    ) -> DPU {
        let spec = serde_json::json!({
            "bfb": bfb,
            "blueFieldSoftware": blue_field_software,
            "dpuDeviceName": "device-001",
            "dpuFlavor": flavor,
            "dpuNodeName": "node-host-001",
            "nodeEffect": {},
            "serialNumber": "SN123",
        });
        let status = serde_json::json!({
            "phase": "Ready",
            "bfbFile": installed_bfb_file,
        });

        DPU {
            metadata: kube::core::ObjectMeta {
                name: Some("node-host-001-device-001".to_string()),
                namespace: Some(TEST_NAMESPACE.to_string()),
                ..Default::default()
            },
            spec: serde_json::from_value(spec).expect("valid DpuSpec"),
            status: Some(serde_json::from_value(status).expect("valid DpuStatus")),
        }
    }

    #[test]
    fn bfb_dpu_matching_its_deployment_is_not_outdated() {
        let deployment = deployment_with(
            DpuProvisioningSource::Bfb("bf-bundle-abc".to_string()),
            TEST_FLAVOR,
        );
        let dpu = dpu_with(
            Some("bf-bundle-abc"),
            None,
            TEST_FLAVOR,
            Some("/bfb/test-namespace-bf-bundle-abc.bfb"),
        );

        assert!(dpu_mismatch(TEST_NAMESPACE, &dpu, &deployment).is_none());
    }

    #[test]
    fn bfb_dpu_running_an_older_image_is_outdated() {
        let deployment = deployment_with(
            DpuProvisioningSource::Bfb("bf-bundle-new".to_string()),
            TEST_FLAVOR,
        );
        let dpu = dpu_with(
            Some("bf-bundle-old"),
            None,
            TEST_FLAVOR,
            Some("/bfb/test-namespace-bf-bundle-old.bfb"),
        );

        let mismatch = dpu_mismatch(TEST_NAMESPACE, &dpu, &deployment).expect("outdated");
        assert_eq!(mismatch.target_source, "test-namespace-bf-bundle-new.bfb");
    }

    #[test]
    fn blue_field_software_dpu_matching_its_deployment_is_not_outdated() {
        let deployment = deployment_with(
            DpuProvisioningSource::BlueFieldSoftware("bf-software-abc".to_string()),
            TEST_FLAVOR,
        );
        let dpu = dpu_with(None, Some("bf-software-abc"), TEST_FLAVOR, None);

        assert!(dpu_mismatch(TEST_NAMESPACE, &dpu, &deployment).is_none());
    }

    /// A BlueFieldSoftware change used to be invisible: with no BFB to compare,
    /// only the flavor was checked, so a BF4 DPU pinned to superseded software
    /// was reported as up to date and never reprovisioned.
    #[test]
    fn blue_field_software_change_marks_dpu_outdated() {
        let deployment = deployment_with(
            DpuProvisioningSource::BlueFieldSoftware("bf-software-new".to_string()),
            TEST_FLAVOR,
        );
        let dpu = dpu_with(None, Some("bf-software-old"), TEST_FLAVOR, None);

        let mismatch = dpu_mismatch(TEST_NAMESPACE, &dpu, &deployment).expect("outdated");
        assert_eq!(mismatch.target_source, "bf-software-new");
        assert_eq!(
            mismatch.to_string(),
            "expected provisioning source bf-software-new, found bf-software-old"
        );
    }

    #[test]
    fn flavor_change_marks_blue_field_software_dpu_outdated() {
        let deployment = deployment_with(
            DpuProvisioningSource::BlueFieldSoftware("bf-software-abc".to_string()),
            "new-flavor",
        );
        let dpu = dpu_with(None, Some("bf-software-abc"), TEST_FLAVOR, None);

        let mismatch = dpu_mismatch(TEST_NAMESPACE, &dpu, &deployment).expect("outdated");
        assert_eq!(mismatch.target_source, "bf-software-abc");
        assert_eq!(
            mismatch.to_string(),
            "expected dpuFlavor new-flavor, found test-flavor"
        );
    }

    /// The DPU CRD requires exactly one provisioning source. A deployment that
    /// satisfies neither side of that rule must not reprovision the fleet.
    #[test]
    fn deployment_with_both_or_neither_source_is_skipped() {
        let dpu = dpu_with(Some("bf-bundle-abc"), None, TEST_FLAVOR, None);

        let mut both = deployment_with(
            DpuProvisioningSource::Bfb("bf-bundle-abc".to_string()),
            TEST_FLAVOR,
        );
        both.spec.dpus.blue_field_software = Some("bf-software-abc".to_string());
        assert!(dpu_mismatch(TEST_NAMESPACE, &dpu, &both).is_none());

        let mut neither = both;
        neither.spec.dpus.bfb = None;
        neither.spec.dpus.blue_field_software = None;
        assert!(dpu_mismatch(TEST_NAMESPACE, &dpu, &neither).is_none());
    }
}

#[cfg(test)]
mod configmap_seed_tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::repository::K8sConfigRepository;

    const NS: &str = "dpf-operator-system";

    /// Records applies and lets a test seed already-existing ConfigMaps.
    #[derive(Default)]
    struct ConfigMapMock {
        existing: Mutex<BTreeMap<String, BTreeMap<String, String>>>,
        applied: Mutex<Vec<(String, BTreeMap<String, String>)>>,
    }

    impl ConfigMapMock {
        fn seeded(name: &str, data: BTreeMap<String, String>) -> Self {
            let mock = Self::default();
            mock.existing.lock().unwrap().insert(name.to_string(), data);
            mock
        }

        fn applied_names(&self) -> Vec<String> {
            self.applied
                .lock()
                .unwrap()
                .iter()
                .map(|(name, _)| name.clone())
                .collect()
        }
    }

    #[async_trait]
    impl K8sConfigRepository for ConfigMapMock {
        async fn get_configmap(
            &self,
            name: &str,
            _ns: &str,
        ) -> Result<Option<BTreeMap<String, String>>, DpfError> {
            Ok(self.existing.lock().unwrap().get(name).cloned())
        }
        async fn create_configmap(
            &self,
            name: &str,
            _ns: &str,
            data: BTreeMap<String, String>,
        ) -> Result<bool, DpfError> {
            let mut existing = self.existing.lock().unwrap();
            if existing.contains_key(name) {
                return Ok(false);
            }
            self.applied
                .lock()
                .unwrap()
                .push((name.to_string(), data.clone()));
            existing.insert(name.to_string(), data);
            Ok(true)
        }

        async fn apply_configmap(
            &self,
            _name: &str,
            _ns: &str,
            _data: BTreeMap<String, String>,
        ) -> Result<(), DpfError> {
            unreachable!("seeding must never apply; it is create-only")
        }
        async fn get_secret(
            &self,
            _name: &str,
            _ns: &str,
        ) -> Result<Option<BTreeMap<String, Vec<u8>>>, DpfError> {
            Ok(None)
        }
        async fn create_secret_if_absent(
            &self,
            _name: &str,
            _ns: &str,
            _data: BTreeMap<String, Vec<u8>>,
        ) -> Result<(), DpfError> {
            Ok(())
        }
    }

    /// BF3 does not require the Astra Spectrum-X runtime ConfigMap.
    #[tokio::test]
    async fn bf3_does_not_require_the_astra_runtime_configmap() {
        let mock = ConfigMapMock::default();
        create_extra_script_configmaps(&mock, NS, DpuDeploymentType::Bf3)
            .await
            .expect("seeding succeeds");
        validate_bf4_astra_ra2_2_runtime_configmap(&mock, NS, DpuDeploymentType::Bf3)
            .await
            .expect("BF3 does not require the Astra runtime ConfigMap");
        assert!(mock.applied_names().is_empty());
    }

    /// Astra initialization fails rather than creating a placeholder Spectrum-X configuration.
    #[tokio::test]
    async fn bf4_astra_requires_the_runtime_configmap() {
        let mock = ConfigMapMock::default();
        let error =
            validate_bf4_astra_ra2_2_runtime_configmap(&mock, NS, DpuDeploymentType::Bf4Astra)
                .await
                .expect_err("Astra must require the site-owned runtime ConfigMap");

        assert!(matches!(
            error,
            DpfError::ConfigError(message)
                if message.contains("dpf-operator-system/ra2.2-runtime")
                    && message.contains("RA2.2-runtime.yaml")
        ));
        assert!(mock.applied_names().is_empty());
    }

    /// A site-owned runtime configuration must be the one the flavor consumes.
    #[tokio::test]
    async fn existing_bf4_astra_runtime_configmap_is_left_alone() {
        let site_config = "runtimeConfig:\n  roce: []\n";
        let mock = ConfigMapMock::seeded(
            BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_NAME,
            BTreeMap::from([(
                BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_KEY.to_string(),
                site_config.to_string(),
            )]),
        );

        validate_bf4_astra_ra2_2_runtime_configmap(&mock, NS, DpuDeploymentType::Bf4Astra)
            .await
            .expect("existing site configuration is valid");

        assert!(mock.applied_names().is_empty());
        assert_eq!(
            mock.existing.lock().unwrap()[BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_NAME]
                [BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_KEY],
            site_config
        );
    }

    #[tokio::test]
    async fn bf4_astra_runtime_configmap_requires_the_referenced_key() {
        let mock = ConfigMapMock::seeded(BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_NAME, BTreeMap::new());

        let error =
            validate_bf4_astra_ra2_2_runtime_configmap(&mock, NS, DpuDeploymentType::Bf4Astra)
                .await
                .expect_err("Astra runtime ConfigMap must contain the referenced key");

        assert!(matches!(
            error,
            DpfError::ConfigError(message) if message.contains(BF4_ASTRA_RA2_2_RUNTIME_CONFIGMAP_KEY)
        ));
    }

    /// Names and key must stay in lockstep with the flavors' `configMapKeyRef`.
    #[tokio::test]
    async fn bf4_seeds_both_hooks_under_the_referenced_key() {
        for (deployment_type, expected) in [
            (
                DpuDeploymentType::Bf4Generic,
                [
                    "extra-script-pre-ovs-bf4-generic",
                    "extra-script-post-ovs-bf4-generic",
                ],
            ),
            (
                DpuDeploymentType::Bf4Astra,
                [
                    "extra-script-pre-ovs-bf4-astra",
                    "extra-script-post-ovs-bf4-astra",
                ],
            ),
        ] {
            let mock = ConfigMapMock::default();
            create_extra_script_configmaps(&mock, NS, deployment_type)
                .await
                .expect("seeding succeeds");

            assert_eq!(mock.applied_names(), expected, "{deployment_type:?}");
            for (_, data) in mock.applied.lock().unwrap().iter() {
                let script = data
                    .get(EXTRA_SCRIPT_CONFIGMAP_KEY)
                    .expect("script key is present");
                assert!(
                    script.starts_with("#!"),
                    "placeholder needs a shebang, the flavor runs it by path: {script:?}"
                );
            }
        }
    }

    /// Re-running initialization must not put the placeholder back over an edit.
    #[tokio::test]
    async fn an_operator_edited_script_is_left_alone() {
        let operator_script = "#!/usr/bin/env bash\necho site-specific\n";
        let mock = ConfigMapMock::seeded(
            "extra-script-pre-ovs-bf4-generic",
            BTreeMap::from([(
                EXTRA_SCRIPT_CONFIGMAP_KEY.to_string(),
                operator_script.to_string(),
            )]),
        );

        create_extra_script_configmaps(&mock, NS, DpuDeploymentType::Bf4Generic)
            .await
            .expect("seeding succeeds");

        assert_eq!(
            mock.applied_names(),
            vec!["extra-script-post-ovs-bf4-generic"],
            "only the absent hook is created"
        );
        assert_eq!(
            mock.existing.lock().unwrap()["extra-script-pre-ovs-bf4-generic"]
                [EXTRA_SCRIPT_CONFIGMAP_KEY],
            operator_script
        );
    }

    /// Seeding is create-only, so an existing ConfigMap is never written to,
    /// whatever it holds. NICo has no `update` on these at the RBAC layer either.
    #[tokio::test]
    async fn an_existing_configmap_is_never_written_to() {
        for seeded in [
            BTreeMap::new(),
            BTreeMap::from([("other".into(), "x".into())]),
        ] {
            let mock = ConfigMapMock::seeded("extra-script-pre-ovs-bf4-astra", seeded.clone());
            create_extra_script_configmaps(&mock, NS, DpuDeploymentType::Bf4Astra)
                .await
                .expect("seeding succeeds");

            assert_eq!(
                mock.applied_names(),
                vec!["extra-script-post-ovs-bf4-astra"],
                "only the absent ConfigMap is created"
            );
            assert_eq!(
                mock.existing.lock().unwrap()["extra-script-pre-ovs-bf4-astra"],
                seeded,
                "the existing ConfigMap is left byte-for-byte alone"
            );
        }
    }
}
