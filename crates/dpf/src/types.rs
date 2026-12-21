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

//! SDK types for the DPF SDK.

use std::collections::BTreeMap;
use std::net::IpAddr;

use carbide_uuid::extension_service::ExtensionServiceId;
use carbide_uuid::machine::DpuMachineId;
use config_version::ConfigVersion;
use derive_builder::Builder;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use serde::{Deserialize, Serialize};

use crate::crds::dpus_generated::{
    DpuStatus, DpuStatusAgentStatus, DpuStatusOperationalConditions, DpuStatusPhase,
};

/// Identifies the physical DPU on management resources and remote DPU-cluster Nodes.
pub const DPU_MACHINE_ID_LABEL: &str = "carbide.nvidia.com/dpu-machine-id";

/// Correlates generated sets and chains with the management DPUServiceChain that created them.
pub(crate) const SERVICE_VPC_CHAIN_REGISTRATION_UID_LABEL: &str =
    "nico/service-vpc-chain-registration-uid";

/// Correlates generated chain specifications with the durable exclusion version.
pub(crate) const SERVICE_VPC_CHAIN_SELECTOR_VERSION_ANNOTATION: &str =
    "nico/service-vpc-chain-selector-version";

/// IPv4 route prefix lengths used to build Astra DPUDevice underlay values.
#[derive(Debug, Clone, Copy)]
pub struct AstraRoutePrefixes {
    pub rail_route_prefix_len: u8,
    pub software_plane_route_prefix_len: u8,
}

/// Async provider for the initial password used to create the shared K8s BMC
/// secret. Implement this trait to supply credentials dynamically (e.g. from
/// a vault or credential manager). Return
/// [`crate::DpfError::BmcPasswordSourceUnavailable`] when the configured source
/// cannot supply the credential. Return
/// [`crate::DpfError::LocalBmcPasswordSourceUnavailable`] for an authoritative
/// local version 0 miss so the SDK can reject source-policy activation before
/// startup. When startup retries are enabled, lookup errors can be retried
/// in the background until the shared Secret is published.
#[async_trait::async_trait]
pub trait BmcPasswordProvider: Send + Sync {
    async fn get_bmc_password(&self) -> Result<String, crate::DpfError>;
}

#[async_trait::async_trait]
impl BmcPasswordProvider for String {
    async fn get_bmc_password(&self) -> Result<String, crate::DpfError> {
        Ok(self.clone())
    }
}

/// Service name constants for use across crates
pub const DOCA_HBN_SERVICE_NAME: &str = "doca-hbn";
pub const DOCA_HBN_SERVICE_NETWORK: &str = "mybrhbn";
pub const DHCP_SERVER_SERVICE_NAME: &str = "carbide-dhcp-server";
/// Shared marker applied to every DPF-managed DPUNode.
pub const DPU_ENABLED_NODE_LABEL: &str = "feature.node.kubernetes.io/dpu-enabled";
pub const FMDS_SERVICE_NAME: &str = "carbide-fmds";
pub const DPU_AGENT_SERVICE_NAME: &str = "carbide-dpu-agent";
pub const OTEL_COLLECTOR_SERVICE_NAME: &str = "carbide-otelcol";
pub const DTS_SERVICE_NAME: &str = "dts";
pub const DOCA_WEAVE_DHCP_AGENT_SERVICE_NAME: &str = "doca-weave-dhcp-agent";
/// Number of PF scalable functions (SFs) allocated to the DOCA Weave DHCP Agent.
pub const DOCA_WEAVE_DHCP_AGENT_PF_TOTAL_SF: u32 = 8;
/// Additional PF scalable functions (SFs) reserved for Astra capacity headroom.
pub const PF_TOTAL_SF_BF4_ASTRA_FUDGE: u32 = 4;
pub const DOCA_WEAVE_FLOW_CONTROLLER_SERVICE_NAME: &str = "doca-weave-flow-controller";
pub const DOCA_XPLANE_SERVICE_NAME: &str = "doca-xplane";
/// Hash-stable legacy VF population used by default DPF flavors and SDK initialization.
pub const DEFAULT_DPU_NUM_OF_VFS: u32 = 16;
/// Default BF4 host PF controller, shared with the API's startup configuration.
pub const DEFAULT_DPU_HOST_PF_PCI_CONTROLLER_ID: u8 = 1;
/// Default SF capacity reserve for regular BF3 and generic BF4.
///
/// BF3 GB200 uses this pool for validation but emits fixed `PF_TOTAL_SF=128`; Astra derives its
/// capacity from managed endpoints and fixed allocations instead.
pub const DEFAULT_PF_TOTAL_SF_RESERVED: u32 = 30;
/// Default operator-declared SF ceiling per parent PF for BF3, generic BF4, and Astra.
pub const DEFAULT_MAX_SF_PER_PF: u32 = 126;
// Keep direct SDK validation aligned with api-core's general BlueField provisioning bound without
// coupling this lightweight crate to the complete API configuration model.
pub(crate) const MAX_BLUEFIELD_VFS_PER_PF: u32 = 126;
// Keep topology validation aligned with `model::instance::config::network::INTERFACE_VFID_MAX`
// without adding the complete API model as a DPF SDK dependency.
const MAX_INSTANCE_VF_ID: u8 = 15;

/// Configuration for creating DPF operator resources (BFB or
/// BlueFieldSoftware, DPUFlavor, DPUDeployment, services, etc.).
#[derive(Debug, Clone, Builder)]
#[builder(
    name = "InitDpfResourcesConfigBuilder",
    pattern = "owned",
    public,
    default,
    field(private),
    build_fn(private, name = "assemble")
)]
#[builder_struct_attr(must_use = "call build() to create a validated initialization configuration")]
pub struct InitDpfResourcesConfig {
    /// URL for the BFB (BlueField Bundle) image. Used for BF3-class DPUs.
    /// Ignored when [`bluefield_software`](Self::bluefield_software) is set.
    #[builder(setter(into))]
    pub(crate) bfb_url: String,
    /// BlueFieldSoftware spec for BF4-class DPUs. When set, a `BlueFieldSoftware`
    /// CR is created and referenced by the DPUDeployment instead of a BFB, and
    /// [`bfb_url`](Self::bfb_url) is ignored. Exactly one provisioning source
    /// (BFB or BlueFieldSoftware) is expected per deployment.
    #[builder(setter(strip_option))]
    pub(crate) bluefield_software: Option<BlueFieldSoftwareParams>,
    /// Name of the DPUDeployment CR.
    #[builder(setter(into))]
    pub(crate) deployment_name: String,
    /// Name of the DPUFlavor CR.
    #[builder(setter(into))]
    pub(crate) flavor_name: String,
    /// Service templates and configs for M4 DPUDeployment.
    /// When empty, `default_services()` is used automatically.
    /// Direct consumers of SF NADs declared in these services add one SF each when
    /// absent from the effective service chains. Fixed service-VPC DHCP listeners
    /// are included in slot demand.
    /// Namespace-qualified local references are counted during SDK initialization.
    pub(crate) services: Vec<ServiceDefinition>,

    /// Number of hardware VFs provisioned per DPU PF for BF3 and generic BF4.
    /// BF4 Astra always emits `NUM_OF_VFS=46`; this value does not shrink its topology-free static
    /// inventory, but it still bounds VF identities in the shared intercept-bridging topology.
    pub(crate) num_of_vfs: u32,
    /// SF capacity reserve for regular BF3 and generic BF4.
    ///
    /// With intercept bridging, it is added to NICo-managed service endpoints and
    /// `additional_managed_sf`. Without intercept bridging, it is the complete legacy
    /// `PF_TOTAL_SF` pool, and those endpoints plus `additional_managed_sf` must fit inside it. BF3
    /// GB200 applies the same validation but emits fixed `PF_TOTAL_SF=128`. BF4 Astra ignores this
    /// value and derives capacity from managed endpoints plus fixed allocations.
    pub(crate) pf_total_sf_reserved: u32,
    /// Managed SF capacity not represented in [`interfaces`](Self::interfaces).
    /// Added to calculated BF3/generic-BF4 capacity when intercept bridging is configured;
    /// otherwise it consumes the unchanged legacy pool. BF4 Astra adds it to its calculated
    /// commitment and validates that total against `max_sf_per_pf`.
    pub(crate) additional_managed_sf: u32,
    /// NICo-managed service-VPC slots wired from HBN to dedicated OVS bridges.
    pub(crate) service_vpc_slots: crate::ServiceVpcSlots,
    /// SFs reserved for active or terminating service-VPC interfaces (default zero).
    /// Sharing a VPC slot does not reduce this endpoint reservation.
    pub(crate) max_active_service_vpc_interfaces_per_dpu: u32,
    /// Operator-declared SF ceiling per parent PF (default 126, positive when slots are enabled).
    /// BF3/generic BF4 ignore it with zero slots; GB200 retains its fixed 128-SF ceiling.
    /// Astra applies it when slots, independent headroom, or direct local SF demand are nonzero,
    /// at 16 MiB per SF per PF.
    /// A ceiling does not establish physical BAR qualification.
    pub(crate) max_sf_per_pf: u32,
    /// Enables deployment-scoped DPUServiceInterface names and node selectors.
    /// False preserves the legacy global resource naming and selector mode for
    /// BF3 (including BF3 GB200) and generic BF4. BF4 Astra requires this to be true for the
    /// whole namespace so legacy match-all resources do not bind Astra nodes. When enabled,
    /// initialization removes
    /// legacy unscoped ServiceInterfaces before creating scoped replacements. If cleanup remains
    /// incomplete for ten minutes, NICo logs an error and continues waiting. If an operator
    /// manually completes unscoped cleanup, NICo creates scoped replacements. The setting is read
    /// only at startup. To return to unscoped interfaces, callers must stop NICo, delete scoped
    /// ServiceInterfaces and wait for their deletion, then restart with this disabled.
    /// API-core rejects a disabled value during DPF initialization while scoped
    /// ServiceInterfaces exist.
    pub(crate) deployment_scoped_service_interfaces: bool,
    /// BF4 host PF 0 controller (default 1). Non-1 values require scoped resources.
    /// BF3 profiles retain controller 1. Core validates its boot PF policy for intercept topology.
    pub(crate) dpu_host_pf_pci_controller_id: u8,
    /// Optional intercept-bridging topology for BF3 and both BF4 profiles. `Some` replaces the
    /// ordinary static PF/VF inventory and contains exactly one configured PF.
    #[builder(setter(strip_option))]
    pub(crate) intercept_bridging: Option<DpfInterceptBridging>,
    /// Effective interface inventory shared by ServiceInterfaces, service chains,
    /// and caller-built service definitions. Empty asks the SDK to build it. With
    /// intercept bridging, a non-empty inventory must exactly match the SDK projection.
    pub(crate) interfaces: Vec<DpuServiceInterfaceTemplateDefinition>,

    #[builder(setter(strip_option))]
    pub(crate) proxy: Option<DpfProxyDetails>,
    /// Containerd registry mirrors written into the flavor, one `hosts.toml` per upstream
    /// registry. Empty leaves the flavor unchanged.
    ///
    /// WARNING: Changing this will generate a new DPUFlavor, reprovisioning the deployment's
    /// DPUs.
    pub(crate) registry_mirrors: Vec<DpfRegistryMirror>,
    /// Operator-supplied bf.cfg lines appended to the flavor's built-in `bfcfgParameters`.
    ///
    /// Passed through verbatim; the SDK applies no quoting or interpretation. Entries containing
    /// the Go template delimiter `{{` are rejected, since BF4 Astra renders its
    /// DPUFlavorTemplate body and could not pass them through.
    ///
    /// WARNING: Changing this will generate a new DPUFlavor, reprovisioning the deployment's
    /// DPUs.
    pub(crate) extra_bfcfg_parameters: Vec<String>,
    /// Delays host initialization until the DPU's `DPUServiceCriticalPodsReady` condition is true.
    pub(crate) enable_delay_host_init: bool,
    /// Enables PCI switch emulation for DPU-emulated storage during provisioning.
    pub(crate) enable_pci_switch_emulation: bool,
    /// Omit partial-multiplane maintenance initialization from Astra provisioning when true.
    pub(crate) partial_multiplane_disabled: bool,
    /// Deployment type — determines which DPUFlavor spec to build.
    pub(crate) deployment_type: DpuDeploymentType,
}

/// Parameters for a `BlueFieldSoftware` CR, used to provision BF4-class DPUs.
/// Mirrors the `spec` of the `provisioning.dpu.nvidia.com/v1alpha1`
/// `BlueFieldSoftware` resource.
#[derive(Debug, Clone)]
pub struct BlueFieldSoftwareParams {
    /// OS ISO URL used by the DPU OS installation flow (`spec.osIso`).
    pub os_iso: String,
    /// Optional PLDM firmware bundle URLs for baseline firmware updates
    /// (`spec.pldmFwBundle`).
    pub pldm_fw_bundle: Option<BTreeMap<String, String>>,
}

impl InitDpfResourcesConfig {
    /// Returns the platform profile selected for this initialization configuration.
    pub fn deployment_type(&self) -> DpuDeploymentType {
        self.deployment_type
    }
}

impl Default for InitDpfResourcesConfig {
    fn default() -> Self {
        Self {
            bfb_url: String::new(),
            bluefield_software: None,
            deployment_name: "dpu-deployment".to_string(),
            flavor_name: crate::flavor::DEFAULT_FLAVOR_NAME.to_string(),
            services: Vec::new(),
            num_of_vfs: DEFAULT_DPU_NUM_OF_VFS,
            pf_total_sf_reserved: DEFAULT_PF_TOTAL_SF_RESERVED,
            additional_managed_sf: 0,
            service_vpc_slots: crate::ServiceVpcSlots::default(),
            max_active_service_vpc_interfaces_per_dpu: 0,
            max_sf_per_pf: DEFAULT_MAX_SF_PER_PF,
            deployment_scoped_service_interfaces: false,
            dpu_host_pf_pci_controller_id: DEFAULT_DPU_HOST_PF_PCI_CONTROLLER_ID,
            intercept_bridging: None,
            interfaces: Vec::new(),
            proxy: None,
            registry_mirrors: Vec::new(),
            extra_bfcfg_parameters: Vec::new(),
            enable_delay_host_init: false,
            enable_pci_switch_emulation: false,
            partial_multiplane_disabled: false,
            deployment_type: DpuDeploymentType::Bf3,
        }
    }
}

impl InitDpfResourcesConfigBuilder {
    /// Builds an immutable configuration after namespace-independent inventory and capacity validation.
    /// SDK `initialize` and `create_initialization_objects` additionally check namespace-qualified references to SF NADs declared in `services` within their target namespace.
    /// `initialize` checks before writing the BMC Secret. `create_initialization_objects` checks before writing provisioning resources.
    /// Types of NADs outside this inventory or namespace are not inspected.
    pub fn build(self) -> Result<InitDpfResourcesConfig, crate::DpfError> {
        let config = self
            .assemble()
            .map_err(|error| crate::DpfError::ConfigError(error.to_string()))?;
        crate::sdk::validate_initialization_config(&config)?;
        Ok(config)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DpfProxyDetails {
    pub https_proxy: String,
    #[serde(default)]
    pub no_proxy: Vec<String>,
}

/// A containerd registry mirror for one upstream registry.
///
/// The flavor carries it as `/etc/containerd/certs.d/<upstream>/hosts.toml`. containerd on the
/// DPU then tries `mirror` first and falls back to the upstream registry, provided its registry
/// `config_path` includes `/etc/containerd/certs.d` (the default from containerd 2.2).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DpfRegistryMirror {
    /// Registry host exactly as it appears in image references, with the port when the
    /// references carry one (`nvcr.io`, `registry.example.com:5000`). Docker Hub is `docker.io`.
    pub upstream: String,
    /// `http://` or `https://` URL of the mirror, without userinfo, query, or fragment.
    /// containerd offers the upstream registry's pull secret to a mirror that asks for
    /// credentials, so the mirror is trusted with it.
    pub mirror: String,
    /// Treats the path of `mirror` as the registry API root instead of appending `/v2`
    /// (containerd `override_path`). Needed when the mirror serves the upstream under a path
    /// prefix.
    #[serde(default)]
    pub override_path: bool,
    /// Fallback registry URL (containerd `server`). Unset keeps containerd's default, which is
    /// the upstream registry itself.
    #[serde(default)]
    pub server: Option<String>,
    /// PEM certificates that sign the mirror's TLS certificate. Unset uses the DPU's system
    /// trust store. Must hold at least one certificate that parses: containerd fails every pull
    /// for the upstream when it cannot load the file.
    #[serde(default)]
    pub ca_pem: Option<String>,
    /// Longest time containerd waits for a connection to the mirror before it moves on to the
    /// fallback (containerd `dial_timeout`): a positive whole number of seconds or milliseconds
    /// with at most six digits, such as `5s` or `500ms`. Unset keeps containerd's default of 30
    /// seconds. Takes effect from containerd 2.1; earlier versions ignore the key.
    #[serde(default)]
    pub dial_timeout: Option<String>,
}

/// A DPU CR whose installed BFB, BlueFieldSoftware, or `spec.dpuFlavor` does
/// not match the expected one. Returned by
/// [`crate::DpfSdk::find_outdated_dpus_dpf`]; the labels map is the DPU CR's
/// `metadata.labels` so callers can map back to their own identifiers.
#[derive(Debug, Clone)]
pub struct DpuMismatch {
    pub dpu_cr_name: String,
    pub dpu_labels: std::collections::BTreeMap<String, String>,
    /// Expected provisioning source, for traceability only. For a BFB-based
    /// deployment this is the expected BFB filename (e.g.
    /// `<namespace>-bf-bundle-<sha256>.bfb`); for a BlueFieldSoftware-based one
    /// it is the expected BlueFieldSoftware CR name.
    pub target_source: String,
    /// Observed BFB basename or BlueFieldSoftware CR name; `None` means absent.
    pub(crate) current_source: Option<String>,
    /// Expected concrete flavor; templates have no directly comparable flavor.
    pub(crate) target_flavor: Option<String>,
    /// Flavor recorded in the DPU's creation spec.
    pub(crate) current_flavor: String,
}

impl std::fmt::Display for DpuMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let source_mismatch = self.current_source.as_deref() != Some(&self.target_source);
        if source_mismatch {
            write!(
                f,
                "expected provisioning source {}, found {}",
                self.target_source,
                self.current_source.as_deref().unwrap_or("<missing>")
            )?;
        }
        if let Some(expected) = &self.target_flavor
            && *expected != self.current_flavor
        {
            if source_mismatch {
                write!(f, "; ")?;
            }
            write!(
                f,
                "expected dpuFlavor {expected}, found {}",
                self.current_flavor
            )?;
        }
        Ok(())
    }
}

/// Service type for configPorts (DPUServiceConfiguration).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigPortsServiceType {
    NodePort,
    ClusterIp,
    None,
}

/// Single port entry for DPUServiceConfiguration.serviceConfiguration.configPorts.
#[derive(Debug, Clone)]
pub struct ServiceConfigPort {
    pub name: String,
    pub port: i64,
    pub protocol: ServiceConfigPortProtocol,
    pub node_port: Option<i64>,
}

/// Resource kind allocated by a service Network Attachment Definition (NAD).
#[derive(Debug, Clone)]
pub enum ServiceNADResourceType {
    Vf,
    Sf,
    Veth,
}

#[derive(Debug, Clone)]
pub struct ServiceNAD {
    pub name: String,
    pub bridge: Option<String>,
    pub ipam: Option<bool>,
    pub resource_type: ServiceNADResourceType,
    pub mtu: Option<i64>,
}

/// Protocol for a config port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceConfigPortProtocol {
    Tcp,
    Udp,
}

/// Definition of a DPU service (DPUServiceTemplate + DPUServiceConfiguration).
#[derive(Debug, Clone, Default)]
pub struct ServiceDefinition {
    /// Service name (e.g. "dts").
    pub name: String,
    /// Whether DPF includes this service's pods in critical-service readiness. Defaults to false.
    pub critical: bool,
    /// Whether upgrades wait for DPF's NodeEffect gate. Defaults to true when omitted.
    pub apply_node_effect: Option<bool>,
    /// Helm chart repository URL.
    pub helm_repo_url: String,
    /// Helm chart name.
    pub helm_chart: String,
    /// Helm chart version.
    pub helm_version: String,
    /// Optional helm values for the template (merged into chart).
    pub helm_values: Option<serde_json::Value>,
    /// Network interfaces for the service.
    pub interfaces: Vec<ServiceInterface>,
    /// Optional service configuration (helm values for DPUServiceConfiguration).
    pub config_values: Option<serde_json::Value>,
    /// Config ports for DPUServiceConfiguration (e.g. DTS httpserverport 9189).
    pub config_ports: Option<Vec<ServiceConfigPort>>,
    /// Service type for config_ports (e.g. None for DTS).
    pub config_ports_service_type: Option<ConfigPortsServiceType>,
    /// Service chain switches connecting physical interfaces to this service's interfaces.
    pub service_chain_switches: Vec<ServiceChainSwitch>,
    /// Optional annotations for the service DaemonSet (e.g. Multus CNI networks).
    pub service_daemon_set_annotations: Option<std::collections::BTreeMap<String, String>>,
    /// Optional extended resources requested by the service DaemonSet.
    pub service_daemon_set_resources: Option<BTreeMap<String, IntOrString>>,
    /// Deployment-local NADs referenced by this service's interfaces.
    /// Empty creates no NADs; each name is remapped to the deployment's suffix.
    pub service_nads: Vec<ServiceNAD>,
}

/// Interface kind rendered into a DPUServiceInterface template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DpuServiceInterfaceTemplateType {
    Physical,
    Pf,
    Vf,
    Patch(DpuServiceInterfacePatch),
}

/// Typed identity of a PF or VF selected for DPF intercept bridging topology.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct DpfInterfaceIdentity {
    pub controller_id: u8,
    pub pf_id: u8,
    pub vf_id: Option<u8>,
}

impl DpfInterfaceIdentity {
    /// Returns the deterministic DPF resource name for this identity.
    pub fn resource_name(self) -> String {
        match self.vf_id {
            Some(vf_id) => format!("c{}pf{}vf{vf_id}", self.controller_id, self.pf_id),
            None => format!("c{}pf{}", self.controller_id, self.pf_id),
        }
    }

    /// Returns the canonical service-local endpoint stem.
    ///
    /// Configured topology may select any hardware controller/PF, but NICo's
    /// HBN, DHCP, and FMDS runtime contract supports one selected PF. Hardware
    /// identity remains in DPF resource names and flavor topology; service
    /// containers consistently expose that selected parent as logical PF0.
    pub fn service_interface_stem(self) -> String {
        match self.vf_id {
            Some(vf_id) => format!("pf0vf{vf_id}"),
            None => "pf0hpf".to_string(),
        }
    }

    /// Returns the semantic generic-BF4 PF identity exposed by `phys_port_name`.
    pub fn bf4_phys_port_name(self) -> String {
        format!("c{}pf{}", self.controller_id, self.pf_id)
    }

    /// Returns the BF3 raw representor name selected by this identity.
    pub fn bf3_raw_netdev_name(self) -> String {
        match self.vf_id {
            Some(vf_id) => format!("pf{}vf{vf_id}", self.pf_id),
            None => format!("pf{}hpf", self.pf_id),
        }
    }
}

/// One normalized intercept-bridging interface consumed by DPF resource generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpfInterceptBridge {
    pub(crate) identity: DpfInterfaceIdentity,
    pub(crate) bridge: String,
    pub(crate) patch_port: String,
}

impl DpfInterceptBridge {
    /// Builds one normalized entry without retaining its legacy configuration key.
    pub fn new(
        identity: DpfInterfaceIdentity,
        bridge: impl Into<String>,
        patch_port: impl Into<String>,
    ) -> Self {
        Self {
            identity,
            bridge: bridge.into(),
            patch_port: patch_port.into(),
        }
    }
}

/// Deterministic, validated intercept-bridging topology shared by BF3 and both BF4 profiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpfInterceptBridging {
    interfaces: Vec<DpfInterceptBridge>,
    num_of_vfs: u32,
}

impl DpfInterceptBridging {
    /// Requires one PF, validates configured identities and rendered names, then sorts by identity.
    pub fn new(
        mut interfaces: Vec<DpfInterceptBridge>,
        num_of_vfs: u32,
    ) -> Result<Self, crate::DpfError> {
        if num_of_vfs > MAX_BLUEFIELD_VFS_PER_PF {
            return Err(crate::DpfError::ConfigError(format!(
                "DPF num_of_vfs must be <= {MAX_BLUEFIELD_VFS_PER_PF}"
            )));
        }

        // Canonical order makes every downstream resource and flavor hash deterministic.
        interfaces.sort_by_key(|interface| interface.identity);

        // FMDS serves one logical PF endpoint, so every configured replacement inventory must
        // include the selected PF. Existing validation then guarantees that PF is unique.
        if !interfaces
            .iter()
            .any(|interface| interface.identity.vf_id.is_none())
        {
            return Err(crate::DpfError::ConfigError(
                "DPF intercept bridging requires exactly one configured PF interface".to_string(),
            ));
        }

        // Track generated names in each namespace while validating every configured entry.
        let mut identities = std::collections::BTreeSet::new();
        let mut resource_names = std::collections::BTreeSet::new();
        let mut hbn_interface_names = std::collections::BTreeSet::new();
        let mut dhcp_interface_names = std::collections::BTreeSet::new();
        let mut fmds_interface_names = std::collections::BTreeSet::new();
        // Seed OVS names created independently of configured topology. Operator-provided bridge
        // and patch names share this OVS namespace and must not reuse any of them.
        let mut ovs_names = BTreeMap::from([
            ("br-sfc".to_string(), "DPF service-chain bridge".to_string()),
            ("br-hbn".to_string(), "DPF HBN bridge".to_string()),
            ("p0".to_string(), "fixed physical interface".to_string()),
            ("p1".to_string(), "fixed physical interface".to_string()),
        ]);

        let selected_parents = interfaces
            .iter()
            .map(|interface| (interface.identity.controller_id, interface.identity.pf_id))
            .collect::<std::collections::BTreeSet<_>>();

        // Runtime service configuration addresses one logical PF. The typed identity still
        // selects which hardware controller/PF becomes that logical PF0.
        if selected_parents.len() > 1 {
            return Err(crate::DpfError::ConfigError(
                "DPF intercept bridging supports one selected controller/PF parent".to_string(),
            ));
        }
        let &(_, selected_pf_id) = selected_parents
            .first()
            .expect("the required PF interface supplies one selected parent");

        for interface in &interfaces {
            let identity = interface.identity;
            let resource_name = identity.resource_name();

            // A duplicate identity would otherwise render the same Kubernetes and service names.
            if !identities.insert(identity) {
                return Err(crate::DpfError::ConfigError(format!(
                    "duplicate DPF intercept-bridging interface identity {resource_name}"
                )));
            }

            // PF selections are independent of the provisioned VF population. Topology VFs are
            // exclusively VM instance endpoints, so their identity is bounded by both hardware
            // provisioning and the instance network model.
            if let Some(vf_id) = identity.vf_id {
                if vf_id > MAX_INSTANCE_VF_ID {
                    return Err(crate::DpfError::ConfigError(format!(
                        "DPF intercept-bridging interface {resource_name} selects VF {vf_id}, but instance networking supports at most VF{MAX_INSTANCE_VF_ID}"
                    )));
                }
                if u32::from(vf_id) >= num_of_vfs {
                    return Err(crate::DpfError::ConfigError(format!(
                        "DPF intercept-bridging interface {resource_name} selects a VF outside num_of_vfs={num_of_vfs}"
                    )));
                }
            }

            validate_linux_netdev_name(&interface.bridge, "bridge", &resource_name)?;
            validate_ovs_patch_name(&interface.patch_port, &resource_name)?;

            // Resource names are derived from typed numeric identity, but retain an explicit
            // collision gate so future naming changes cannot silently alias resources.
            if !resource_names.insert(resource_name.clone()) {
                return Err(crate::DpfError::ConfigError(format!(
                    "generated DPF intercept-bridging resource name {resource_name} is not unique"
                )));
            }

            // Runtime services expose the selected hardware parent as logical PF0. Validate the
            // generated Linux endpoint names separately per service: the same stem may appear in
            // different service namespaces, but every name within one service must fit IFNAMSIZ
            // and remain unique.
            let service_interface_stem = identity.service_interface_stem();
            for (name, names) in [
                (
                    format!("{service_interface_stem}_if"),
                    &mut hbn_interface_names,
                ),
                (
                    format!("d_{service_interface_stem}_if"),
                    &mut dhcp_interface_names,
                ),
            ] {
                if name.len() > 15 || !names.insert(name.clone()) {
                    return Err(crate::DpfError::ConfigError(format!(
                        "generated DPF service interface name {name} is invalid or not unique"
                    )));
                }
            }
            if identity.vf_id.is_none() {
                // Only the selected PF supplies FMDS, so its endpoint has a separate namespace.
                let fmds_name = format!("f_{service_interface_stem}_if");
                if fmds_name.len() > 15 || !fmds_interface_names.insert(fmds_name.clone()) {
                    return Err(crate::DpfError::ConfigError(format!(
                        "generated DPF service interface name {fmds_name} is invalid or not unique"
                    )));
                }
            }

            // DPF creates the local br-sfc side of each Patch pair with this deterministic name.
            // It is an OVS object even though operators configure only the peer-side name, so it
            // must participate in the same collision gate as every explicit bridge and port.
            let local_patch_port = format!("p_brsfc_to_{}", interface.patch_port);
            for (name, purpose) in [
                (&interface.bridge, "intermediate bridge"),
                (&interface.patch_port, "peer patch port"),
                (&local_patch_port, "DPF-generated local patch port"),
            ] {
                if let Some(existing) = ovs_names.insert(
                    name.clone(),
                    format!("{purpose} for DPF intercept-bridging interface {resource_name}"),
                ) {
                    return Err(crate::DpfError::ConfigError(format!(
                        "OVS name {name} for {purpose} on DPF intercept-bridging interface {resource_name} conflicts with {existing}"
                    )));
                }
            }
        }

        // Configured topology replaces the static ServiceInterface inventory, but BF3 still
        // provisions the complete NUM_OF_VFS hardware population. For example, topology may select
        // PF2 and omit VF4 while hardware still creates `pf2vf4`; accepting that name for a bridge
        // or patch port would collide when the representor materializes. Reserve every provisioned
        // raw representor because all of them share OVS's global object namespace.
        if let Some((raw_netdev, existing)) = ovs_names
            .iter()
            .find(|(name, _)| is_provisioned_bf3_raw_netdev(name, selected_pf_id, num_of_vfs))
        {
            return Err(crate::DpfError::ConfigError(format!(
                "expected provisioned BF3 raw netdev {raw_netdev} conflicts with {existing}"
            )));
        }

        Ok(Self {
            interfaces,
            num_of_vfs,
        })
    }

    /// Checks every normalized interface against a controller and PF so startup can validate its
    /// host PF policy.
    ///
    /// # Arguments
    ///
    /// * `self` - Normalized intercept topology whose interfaces are compared without mutation.
    /// * `controller_id` - Required controller ID for every interface in `self`.
    /// * `pf_id` - Required PF ID for every interface in `self`.
    pub fn uses_host_pf(&self, controller_id: u8, pf_id: u8) -> bool {
        self.interfaces.iter().all(|interface| {
            interface.identity.controller_id == controller_id && interface.identity.pf_id == pf_id
        })
    }

    /// Returns the normalized entries in deterministic typed-identity order.
    pub(crate) fn interfaces(&self) -> &[DpfInterceptBridge] {
        &self.interfaces
    }

    /// Returns the VF population against which this topology was validated.
    pub(crate) fn num_of_vfs(&self) -> u32 {
        self.num_of_vfs
    }
}

/// Returns whether an OVS object name aliases a raw BF3 representor provisioned for the PF.
fn is_provisioned_bf3_raw_netdev(name: &str, pf_id: u8, num_of_vfs: u32) -> bool {
    let pf_stem = format!("pf{pf_id}");
    if name == format!("{pf_stem}hpf") {
        return true;
    }

    let vf_stem = format!("{pf_stem}vf");
    name.strip_prefix(&vf_stem)
        .and_then(|suffix| suffix.parse::<u32>().ok())
        .is_some_and(|vf_id| vf_id < num_of_vfs && name == format!("{vf_stem}{vf_id}"))
}

/// Rejects Linux netdev names outside NICo's shell-safe DPF contract.
fn validate_linux_netdev_name(
    name: &str,
    purpose: &str,
    resource_name: &str,
) -> Result<(), crate::DpfError> {
    // Intermediate bridges are Linux netdevs and must fit IFNAMSIZ.
    let valid = (1..=15).contains(&name.len())
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name.bytes().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == b'-'
        });
    if !valid {
        return Err(crate::DpfError::ConfigError(format!(
            "DPF intercept bridging {purpose} name {name:?} for interface {resource_name} must be 1 to 15 lowercase ASCII letters, digits, or hyphens and start with a letter"
        )));
    }
    Ok(())
}

/// Rejects OVS patch-port names outside NICo's shell-safe DPF contract.
fn validate_ovs_patch_name(name: &str, resource_name: &str) -> Result<(), crate::DpfError> {
    // Patch ports are OVSDB objects, not Linux netdev names. The checked-in DPF CRD has no
    // maxLength and demonstrates an autogenerated name longer than 15 characters containing
    // underscores, so do not invent a Linux-netdev length restriction here.
    let valid = !name.is_empty()
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name.bytes().all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, b'-' | b'_')
        });
    if !valid {
        return Err(crate::DpfError::ConfigError(format!(
            "DPF intercept bridging patch port name {name:?} for interface {resource_name} must be non-empty, start with a lowercase ASCII letter, and contain only lowercase ASCII letters, digits, hyphens, or underscores"
        )));
    }
    Ok(())
}

/// Patch-pair data owned by a DPUServiceInterface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpuServiceInterfacePatch {
    pub(crate) peer_bridge: String,
    pub(crate) peer_patch_name: String,
    pub(crate) peer_external_ids: Option<BTreeMap<String, String>>,
    /// Optional MTU for the DPUDeployment service-chain switch terminating this patch.
    pub(crate) service_mtu: Option<i64>,
}

/// Network interface for a DPU service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpuServiceInterfaceTemplateDefinition {
    /// Interface name.
    pub name: String,
    /// Interface Type
    pub iface_type: DpuServiceInterfaceTemplateType,
    /// PF Interface ID
    pub pf_id: i64,
    /// VF Interface ID
    pub vf_id: i64,
    /// Chained service interfaces vector
    pub chained_svc_if: Option<Vec<(String, String)>>,
}

/// Network interface for a DPU service.
#[derive(Debug, Clone)]
pub struct ServiceInterface {
    /// Interface name.
    pub name: String,
    /// Network name.
    pub network: String,
}

/// Service chain switch connecting a physical interface to a service interface.
#[derive(Debug, Clone)]
pub struct ServiceChainSwitch {
    /// Physical interface label (e.g. "p0", "p1", "pf0hpf").
    pub physical_interface: String,
    /// Service name (e.g. "doca-hbn").
    pub service_name: String,
    /// Interface name on the service (e.g. "p0_if").
    pub service_interface: String,
}

impl ServiceDefinition {
    /// Create a service definition with the required helm chart fields.
    pub fn new(
        name: impl Into<String>,
        helm_repo_url: impl Into<String>,
        helm_chart: impl Into<String>,
        helm_version: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            helm_repo_url: helm_repo_url.into(),
            helm_chart: helm_chart.into(),
            helm_version: helm_version.into(),
            ..Default::default()
        }
    }
}

/// Desired definition of a direct, detached DPUService.
///
/// This is deliberately distinct from [`ServiceDefinition`], which produces a
/// DPUServiceTemplate/DPUServiceConfiguration pair for DPUDeployment.
#[derive(Debug, Clone)]
pub struct DetachedDpuServiceDefinition {
    pub name: String,
    pub namespace: String,
    pub labels: BTreeMap<String, String>,
    pub helm_chart: DetachedHelmChart,
    pub deploy_in_cluster: Option<bool>,
    pub security: DetachedDpuServiceSecurity,
    /// Optional DaemonSet settings supplied by the feature using the SDK.
    /// Absence remains absence; the SDK does not impose placement policy.
    pub service_daemon_set: Option<DetachedServiceDaemonSet>,
    /// Optional stable workload identity projected to the DPUService specification.
    pub service_id: Option<String>,
    /// DPUServiceInterface parents DPF attaches to every service pod.
    /// Networked registrations list only their service-side interfaces.
    pub interfaces: Option<Vec<String>>,
}

/// Desired definition of a dynamically managed DPUServiceInterface parent.
/// Keeps generated DPF CR types inside the SDK so controllers can define interfaces
/// without importing codegen modules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedDpuServiceInterfaceDefinition {
    /// Kubernetes resource name.
    pub name: String,
    /// Kubernetes namespace containing the resource.
    pub namespace: String,
    /// Resource labels used for ownership and registration identity.
    pub labels: BTreeMap<String, String>,
    /// Exact labels selecting the DPU nodes where the interface is instantiated.
    pub node_selector_labels: BTreeMap<String, String>,
    /// Labels propagated to each generated interface object.
    pub template_labels: BTreeMap<String, String>,
    /// Immutable interface kind and attachment identity.
    pub interface: DetachedDpuServiceInterface,
}

/// Immutable interface-specific portion of a detached DPUServiceInterface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetachedDpuServiceInterface {
    /// Service-side SF attached to a raw platform NAD.
    Service {
        /// Stable DPF service identity receiving the interface.
        service_id: String,
        /// Interface name presented inside the service pod.
        interface_name: String,
        /// Namespaced network attachment definition used by DPF.
        network: String,
    },
    /// Patch endpoint terminating on one fixed service-VPC bridge.
    Patch {
        /// OVS bridge at the tenant-facing end of this fixed slot.
        peer_bridge: String,
    },
}

/// Desired definition of a dynamically managed DPUServiceChain parent.
/// Ports are interface-label selectors because DPF materializes the matching children per selected
/// DPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedDpuServiceChainDefinition {
    /// Kubernetes resource name.
    pub name: String,
    /// Kubernetes namespace containing the resource.
    pub namespace: String,
    /// Resource labels used for ownership and slot identity.
    pub labels: BTreeMap<String, String>,
    /// Exact labels selecting the DPU nodes where the chain is instantiated.
    pub node_selector_labels: BTreeMap<String, String>,
    /// DPUs excluded even when cached placement labels still select them.
    pub excluded_dpu_ids: Vec<DpuMachineId>,
    /// Durable exclusion version propagated to set and child template annotations.
    /// `None` omits both annotations.
    pub selector_version: Option<ConfigVersion>,
    /// Labels propagated to each generated chain object.
    pub template_labels: BTreeMap<String, String>,
    /// Ordered interface-label selectors forming the chain's ports.
    pub interface_selectors: Vec<BTreeMap<String, String>>,
    /// MTU applied to the generated service-chain switch.
    pub service_mtu: i64,
}

impl DetachedDpuServiceChainDefinition {
    /// Builds the shared registration and attachment chain definition so both controllers require
    /// identical service/ordinal/slot selectors, ports, and MTU.
    ///
    /// Callers must validate the provisioned slot and use current committed exclusions before
    /// publishing or observing the returned definition.
    pub fn for_service_vpc(
        service_id: ExtensionServiceId,
        namespace: &str,
        interface_ordinal: u32,
        slot: u32,
        selector_version: Option<ConfigVersion>,
        excluded_dpu_ids: Vec<DpuMachineId>,
    ) -> Self {
        use model::extension_service::{
            DPF_HELM_CHART_INTERFACE_ORDINAL_LABEL, DPF_HELM_CHART_OWNER_LABEL,
            DPF_HELM_CHART_PLACEMENT_LABEL_VALUE, DPF_HELM_CHART_SERVICE_VPC_SLOT_LABEL,
            DpfHelmChartIdentity,
        };

        let identity = DpfHelmChartIdentity::from_service_id(service_id);
        let labels = BTreeMap::from([
            (
                DPF_HELM_CHART_OWNER_LABEL.to_owned(),
                service_id.to_string(),
            ),
            (
                DPF_HELM_CHART_INTERFACE_ORDINAL_LABEL.to_owned(),
                interface_ordinal.to_string(),
            ),
            (
                DPF_HELM_CHART_SERVICE_VPC_SLOT_LABEL.to_owned(),
                slot.to_string(),
            ),
        ]);
        let generic = BTreeMap::from([(
            identity.placement_label_key.clone(),
            DPF_HELM_CHART_PLACEMENT_LABEL_VALUE.to_owned(),
        )]);
        let local = BTreeMap::from([(
            identity.slot_placement_label_key(interface_ordinal, slot),
            DPF_HELM_CHART_PLACEMENT_LABEL_VALUE.to_owned(),
        )]);
        Self {
            name: identity.slot_chain_name(interface_ordinal, slot),
            namespace: namespace.to_owned(),
            labels: labels.clone(),
            node_selector_labels: local.clone(),
            excluded_dpu_ids,
            selector_version,
            template_labels: labels,
            interface_selectors: vec![generic, local],
            service_mtu: crate::SERVICE_VPC_MTU,
        }
    }
}

pub use model::extension_service::service_vpc::{
    DpuClusterIdentity, ServiceVpcChainIntent, ServiceVpcChainRequestContext,
    ServiceVpcNodeIdentity, ServiceVpcResourceObservation,
};

/// Supplies committed selector desire and a retained Node identity for one chain observation.
#[derive(Debug, Clone)]
pub struct ServiceVpcChainRequest {
    /// Caller-provided identities and versions returned unchanged with the evidence.
    pub request_context: ServiceVpcChainRequestContext,
    /// Canonical registration definition populated from current durable selector desire.
    pub definition: DetachedDpuServiceChainDefinition,
    /// Node identity retained before enabling ServiceChain creation; never recapture it for retirement.
    pub node: ServiceVpcNodeIdentity,
    /// Previously observed cleanup bypass, retained by the caller until administrative recovery.
    pub cleanup_bypass_observed: bool,
}

/// Distinguishes usable chain evidence from pending, stale and failed observations without changing lifecycle state.
#[derive(Debug, Clone)]
pub enum ServiceVpcChainState {
    /// Required resources are absent or have not finished reconciling.
    PendingCreation,
    /// Observed identity, specification or configuration no longer matches the request.
    StaleIdentity,
    /// The current ServiceChain acknowledges the requested configuration on the retained Node.
    Converged,
    /// The requested exclusion has not reached or been acknowledged by the ServiceChainSet.
    ExclusionPending,
    /// A required resource is deleting or relevant ServiceChains still remain during withdrawal.
    Deleting,
    /// Current exclusion acknowledgement is followed by authoritative absence of relevant ServiceChains on the retained Node.
    Isolated,
    /// An incomplete or failed read prevents evidence from being established.
    ReadFailure(
        /// Original read failure shared by requests affected by the same batch failure.
        std::sync::Arc<crate::DpfError>,
    ),
}

/// Carries chain configuration evidence and caller request context for subsequent attachment decisions.
#[derive(Debug, Clone)]
pub struct ServiceVpcChainObservation {
    /// Caller-provided request context copied unchanged from the request.
    pub request_context: ServiceVpcChainRequestContext,
    /// Remote Node identity, when a unique, non-deleting mapping was observed.
    pub node: Option<ServiceVpcNodeIdentity>,
    /// Whether this or an earlier request observed a reconciled resource without its cleanup finalizer.
    /// Callers must retain and resubmit this fact; a later empty list does not clear it.
    pub cleanup_bypass_observed: bool,
    /// Initial management `DPUServiceChain` registration, revalidated before returning `Converged` or `Isolated`.
    pub registration: Option<ServiceVpcResourceObservation>,
    /// Metadata for the remote `ServiceChainSet` with the requested `DPUServiceChain` name.
    /// `Converged` and `Isolated` retain the read preceding the `ServiceChain` list.
    /// Presence alone does not establish successful validation.
    pub set: Option<ServiceVpcResourceObservation>,
    /// Identity, generation, and deletion metadata for relevant remote `ServiceChain` candidates,
    /// ordered by name and UID. Each candidate's `spec.node` is the retained Node name, omitted, or empty.
    /// Stale, deleting, and mismatched candidates are included. Any incomplete candidate identity
    /// leaves this vector empty, so emptiness alone does not prove isolation.
    pub chains: Vec<ServiceVpcResourceObservation>,
    /// Resource version of the complete remote `ServiceChain` list taken after `ServiceChainSet` inspection.
    /// `Retiring` observations require the current exclusion acknowledgement before this read.
    /// `None` means this request did not reach a complete list.
    pub chain_list_resource_version: Option<String>,
    /// Current configuration evidence or the reason it is unavailable.
    pub state: ServiceVpcChainState,
    /// Static diagnostic for a non-`ReadFailure` state, when applicable.
    /// `ReadFailure` retains its original error in `state` instead.
    pub reason: Option<&'static str>,
}

/// Captures one DPUDevice revision so placement can be fenced against withdrawal and replacement.
#[derive(Debug, Clone)]
pub struct DpuDevicePlacementObservation {
    /// Exact DPUDevice identity and revision that may be patched or used as readback evidence.
    pub resource: ServiceVpcResourceObservation,
    /// Complete declared remote Node labels, including labels belonging to other controllers.
    pub node_labels: BTreeMap<String, String>,
    /// Instance and configuration versions stamped by the last NICo placement patch.
    pub config_version: Option<String>,
}

/// Fences a Kubernetes write to the exact observed object and resource version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpfResourcePreconditions {
    /// UID of the exact Kubernetes object that may be changed.
    pub uid: String,
    /// Resource version of the exact observation the write must match.
    pub resource_version: String,
}

/// Supplies UID and resource-version preconditions for deleting an observed resource.
pub type DpfDeletePreconditions = DpfResourcePreconditions;

/// Captures DPUServiceInterface and DPUServiceChain observations for ownership checks,
/// drift detection, and fenced patches or deletions.
#[derive(Debug, Clone, PartialEq)]
pub struct DetachedDpfResourceObservation {
    /// Observed resource name, if present in Kubernetes metadata.
    pub name: Option<String>,
    /// Observed namespace, if present in Kubernetes metadata.
    pub namespace: Option<String>,
    /// Complete observed label set.
    pub labels: BTreeMap<String, String>,
    /// Complete observed spec used to validate immutable DPUServiceInterface fields
    /// and detect mutable interface or chain drift.
    pub spec: serde_json::Value,
    /// Kubernetes UID used to fence deletion and repair.
    pub uid: Option<String>,
    /// Kubernetes resource version used to fence deletion and repair.
    pub resource_version: Option<String>,
    /// Whether Kubernetes has accepted deletion and is waiting for finalizers.
    pub is_deleting: bool,
}

impl DetachedDpfResourceObservation {
    /// Returns deletion preconditions for the exact observed Kubernetes object.
    /// Refusing an object without a UID avoids deleting a same-name replacement after a
    /// reconciliation race.
    pub fn delete_preconditions(&self) -> Result<DpfDeletePreconditions, crate::DpfError> {
        Ok(DpfDeletePreconditions {
            uid: self.uid.clone().ok_or_else(|| {
                crate::DpfError::InvalidState(
                    "observed DPF resource is missing metadata.uid".to_string(),
                )
            })?,
            resource_version: self.resource_version.clone().ok_or_else(|| {
                crate::DpfError::InvalidState(
                    "observed DPF resource is missing metadata.resourceVersion".to_string(),
                )
            })?,
        })
    }
}

/// Security settings for a detached DPUService managed by an SDK caller.
///
/// Keeping the fields together preserves the DPF security boundary and makes
/// presence-gated capabilities explicit at the SDK boundary.
#[derive(Debug, Clone)]
pub struct DetachedDpuServiceSecurity {
    pub privileged: bool,
    pub spiffe: bool,
}

/// Caller-configurable fields on a detached DPUService's generated DaemonSet.
#[derive(Debug, Clone, Default)]
pub struct DetachedServiceDaemonSet {
    /// Exact-match node labels rendered as one NodeSelector term with `In`
    /// expressions when the caller explicitly requests placement.
    pub node_selector_labels: Option<BTreeMap<String, String>>,
    pub annotations: Option<BTreeMap<String, String>>,
    pub labels: Option<BTreeMap<String, String>>,
    pub resources: Option<BTreeMap<String, IntOrString>>,
    pub update_strategy: Option<DetachedServiceDaemonSetUpdateStrategy>,
}

#[derive(Debug, Clone)]
pub struct DetachedServiceDaemonSetUpdateStrategy {
    pub strategy_type: Option<String>,
    pub rolling_update: Option<DetachedServiceDaemonSetRollingUpdate>,
}

#[derive(Debug, Clone)]
pub struct DetachedServiceDaemonSetRollingUpdate {
    pub max_surge: Option<IntOrString>,
    pub max_unavailable: Option<IntOrString>,
}

/// Helm-chart fields required by a [`DetachedDpuServiceDefinition`].
#[derive(Debug, Clone)]
pub struct DetachedHelmChart {
    pub repo_url: String,
    pub chart: String,
    pub version: String,
    pub release_name: String,
    pub values: Option<BTreeMap<String, serde_json::Value>>,
}

/// SDK-owned view of any observed DPUService.
///
/// This can represent a direct service or a DPUDeployment-generated service.
/// Optional fields deliberately preserve what the API returned; callers must
/// validate ownership before treating it as a detached NICo service.
#[derive(Debug, Clone)]
pub struct DpuServiceObservation {
    pub name: Option<String>,
    pub namespace: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub helm_chart: DpuServiceHelmChartObservation,
    pub deploy_in_cluster: Option<bool>,
    pub dpu_cluster_selector_present: bool,
    /// DPUServiceInterface parents attached to every generated service pod.
    pub interfaces: Option<Vec<String>>,
    pub paused: Option<bool>,
    pub security: Option<DpuServiceSecurityObservation>,
    pub service_daemon_set: Option<DpuServiceDaemonSetObservation>,
    pub service_id: Option<String>,
    pub config_ports_present: bool,
    /// Kubernetes UID used to fence replacement deletion.
    pub uid: Option<String>,
    /// Kubernetes resource version used to fence replacement deletion and patching.
    pub resource_version: Option<String>,
    /// Whether Kubernetes has accepted deletion and the CR is retained only
    /// while finalizers remove its dependent resources.
    pub is_deleting: bool,
}

impl DpuServiceObservation {
    /// Returns deletion preconditions for the exact observed DPUService.
    /// Replacement reconciliation must never delete a foreign same-name object created after its
    /// read.
    pub fn delete_preconditions(&self) -> Result<DpfDeletePreconditions, crate::DpfError> {
        Ok(DpfDeletePreconditions {
            uid: self.uid.clone().ok_or_else(|| {
                crate::DpfError::InvalidState(
                    "observed DPUService is missing metadata.uid".to_string(),
                )
            })?,
            resource_version: self.resource_version.clone().ok_or_else(|| {
                crate::DpfError::InvalidState(
                    "observed DPUService is missing metadata.resourceVersion".to_string(),
                )
            })?,
        })
    }
}

/// Security settings observed on a live DPUService.
///
/// Optional privilege state preserves malformed or legacy resources, while
/// the SPIFFE Boolean records whether its presence-gated object exists.
#[derive(Debug, Clone)]
pub struct DpuServiceSecurityObservation {
    pub privileged: Option<bool>,
    pub spiffe: bool,
}

/// SDK-owned view of the DaemonSet settings observed on a DPUService.
#[derive(Debug, Clone)]
pub struct DpuServiceDaemonSetObservation {
    /// Serialized Kubernetes NodeSelector used to reject immutable placement drift.
    pub node_selector: Option<serde_json::Value>,
    /// DaemonSet annotations observed on the DPUService
    pub annotations: Option<BTreeMap<String, String>>,
    /// DaemonSet labels observed on the DPUService
    pub labels: Option<BTreeMap<String, String>>,
    /// Resource quantities observed on the DPUService's DaemonSet settings
    pub resources: Option<BTreeMap<String, IntOrString>>,
    /// Serialized update strategy observed on the DPUService
    pub update_strategy: Option<serde_json::Value>,
}

/// Helm-chart fields as observed on a live DPUService.
#[derive(Debug, Clone)]
pub struct DpuServiceHelmChartObservation {
    pub repo_url: String,
    pub chart: Option<String>,
    pub version: String,
    pub release_name: Option<String>,
    pub values: Option<BTreeMap<String, serde_json::Value>>,
}

/// Deployment type of a DPU — used to route devices to the correct
/// DPUDeployment and select the appropriate DPUFlavor configuration.
///
/// BF4-class DPUs are provisioned from a single `BlueFieldSoftware` CR (the CR
/// itself carries the PSID→PLDM mapping), so there is one BF4 deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DpuDeploymentType {
    Bf3,
    /// BF3 B3240 on a GB200 platform using CPU as Root Complex mode.
    Bf3Gb200,
    Bf4Generic,
    Bf4Astra,
}

/// Information about a DPU device (DPUDevice CR).
#[derive(Debug, Clone)]
pub struct DpuDeviceInfo {
    /// Identifier for this device (e.g. `01-02-03-04-05-06`).
    /// Used as the DPUDevice CR name.
    pub device_id: String,
    /// BMC IP address for the DPU.
    pub dpu_bmc_ip: IpAddr,
    /// BMC IP address for the host.
    pub host_bmc_ip: IpAddr,
    /// Serial number of the DPU.
    pub serial_number: String,
    /// Caller-defined identifier for the DPU machine.
    /// Passed through to the labeler for resource labels.
    pub dpu_machine_id: String,
    /// is _primary dpu?
    pub is_primary: bool,
}

/// Information about a DPU node (host with DPUs).
#[derive(Debug, Clone)]
pub struct DpuNodeInfo {
    /// Identifier for this node (e.g. `01-02-03-04-05-06`).
    /// Used to build the DPUNode CR name via `dpu_node_cr_name()`.
    pub node_id: String,
    /// BMC IP of the host.
    pub host_bmc_ip: IpAddr,
    /// Caller-defined identifier for the host machine.
    /// Passed through to the labeler for resource labels.
    pub host_machine_id: String,
    /// Identifiers of each device attached to this node.
    pub device_ids: Vec<String>,
    /// Deployment type for the DPUs on this node — used to look up deployment-specific labels.
    pub deployment_type: DpuDeploymentType,
}

/// The entry of `status.conditions` whose status changed most recently, whatever that status is,
/// or `None` when DPF has set no condition.
pub(crate) fn latest_condition(status: &DpuStatus) -> Option<Condition> {
    status
        .conditions
        .iter()
        .flatten()
        .max_by_key(|condition| &condition.last_transition_time)
        .cloned()
}

/// A lifecycle phase and any terminal failure details from the same DPU CR observation.
#[derive(Debug, Clone)]
pub struct DpuPhaseObservation {
    /// Actionable lifecycle phase; a deletion timestamp overrides the reported status.
    pub phase: DpuPhase,
    /// The condition DPF changed last, or `None` for a DPU that has none or is being deleted.
    pub latest_condition: Option<Condition>,
    /// Diagnostic context present only for a non-terminating DPU in the `Error` phase.
    pub failure: Option<DpuFailureObservation>,
}

/// Diagnostic context retained when a DPU enters its terminal `Error` phase.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DpuFailureObservation {
    /// DPU custom resource name.
    pub name: Option<String>,
    /// Namespace containing the DPU custom resource.
    pub namespace: Option<String>,
    /// Kubernetes identity distinguishing this DPU from replacements with the same name.
    pub uid: Option<String>,
    /// Kubernetes resource revision that supplied both the phase and diagnostics.
    pub resource_version: Option<String>,
    /// Desired configuration generation of the observed DPU.
    pub generation: Option<i64>,
    /// Raw `svc.dpu.nvidia.com/owned-by-dpudeployment` label value, when present.
    /// DPF encodes the owner as `<namespace>_<name>`; this is not a bare deployment name.
    pub deployment: Option<String>,
    /// Host DPUNode referenced by the DPU specification.
    pub dpu_node_name: String,
    /// DPUDevice referenced by the DPU specification.
    pub dpu_device_name: String,
    /// Desired DPUFlavor name.
    pub dpu_flavor: String,
    /// Desired BFB provisioning source, when configured.
    pub bfb: Option<String>,
    /// Desired BlueFieldSoftware provisioning source, when configured.
    pub blue_field_software: Option<String>,
    /// Complete operator status, including all condition collections and firmware task context.
    pub status: DpuStatus,
}

/// Phase of DPU lifecycle.
///
/// This is a simplified view - the DPF operator has many more internal phases,
/// but callers typically only care about these actionable states.
/// Provisioning sub-phases are represented as Provisioning(detail) so the
/// detailed phase is still visible for debugging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DpuPhase {
    /// DPU is being provisioned by the operator.
    Provisioning(String),
    /// DPU is waiting on node effect (maintenance hold).
    NodeEffect,
    /// Host reboot required before DPU can progress.
    Rebooting,
    /// DPU is ready and operational.
    Ready,
    /// DPU is in an error state.
    Error,
    /// DPU is being deleted.
    Deleting,
}

impl AsRef<str> for DpuPhase {
    fn as_ref(&self) -> &str {
        match self {
            DpuPhase::Provisioning(detail) => detail.as_str(),
            DpuPhase::NodeEffect => "NodeEffect",
            DpuPhase::Rebooting => "Rebooting",
            DpuPhase::Ready => "Ready",
            DpuPhase::Error => "Error",
            DpuPhase::Deleting => "Deleting",
        }
    }
}

impl std::fmt::Display for DpuPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_ref())
    }
}

impl From<DpuStatusPhase> for DpuPhase {
    fn from(phase: DpuStatusPhase) -> Self {
        match phase {
            DpuStatusPhase::Initializing => Self::Provisioning("Initializing".into()),
            DpuStatusPhase::NodeEffect => Self::NodeEffect,
            DpuStatusPhase::Pending => Self::Provisioning("Pending".into()),
            DpuStatusPhase::ConfigFwParameters => Self::Provisioning("ConfigFwParameters".into()),
            DpuStatusPhase::PrepareBfb => Self::Provisioning("PrepareBfb".into()),
            DpuStatusPhase::OsInstalling => Self::Provisioning("OsInstalling".into()),
            DpuStatusPhase::DpuClusterConfig => Self::Provisioning("DpuClusterConfig".into()),
            DpuStatusPhase::HostNetworkConfiguration => {
                Self::Provisioning("HostNetworkConfiguration".into())
            }
            DpuStatusPhase::Ready => Self::Ready,
            DpuStatusPhase::Error => Self::Error,
            DpuStatusPhase::Deleting => Self::Deleting,
            DpuStatusPhase::Rebooting => Self::Rebooting,
            DpuStatusPhase::InitializeInterface => Self::Provisioning("InitializeInterface".into()),
            DpuStatusPhase::CheckingHostRebootRequired => Self::Rebooting,
            DpuStatusPhase::NodeEffectRemoval => Self::NodeEffect,
            DpuStatusPhase::DpuConfig => Self::Provisioning("DpuConfig".into()),
            DpuStatusPhase::PerformArmForceRestart => {
                Self::Provisioning("PerformArmForceRestart".into())
            }
            DpuStatusPhase::BmcForceRestart => Self::Provisioning("BmcForceRestart".into()),
            DpuStatusPhase::UpdateFirmware => Self::Provisioning("UpdateFirmware".into()),
            DpuStatusPhase::ServiceReadiness => Self::Provisioning("ServiceReadiness".into()),
        }
    }
}

/// Event emitted on named DPU resource changes with status and phase present.
///
/// This event fires for every observed DPU update with `metadata.name`, `status`,
/// and `status.phase` present, not only when the phase transitions. Updates
/// missing any of these are skipped. Handlers must be idempotent and tolerate
/// receiving the same phase multiple times.
#[derive(Debug, Clone)]
pub struct DpuEvent {
    /// Name of the DPU resource.
    pub dpu_name: String,
    /// Kubernetes UID of the DPU resource, which tells it from a replacement with the same name.
    pub uid: Option<String>,
    /// DPU device name (DPUDevice CR name; matches operator label dpudevice-name).
    pub device_name: String,
    /// Name of the DPUNode containing this DPU.
    pub node_name: String,
    /// Observed phase.
    pub phase: DpuPhase,
    /// DPF's own `status.phase`, which `phase` folds into fewer values.
    pub status_phase: DpuStatusPhase,
    /// Labels of the DPU resource.
    pub labels: BTreeMap<String, String>,
    /// The entry of `status.conditions` whose status changed most recently, whatever that
    /// status is, or `None` when DPF has set no condition.
    pub latest_condition: Option<Condition>,
}

/// Event emitted when a DPU is in the Rebooting phase.
#[derive(Debug, Clone)]
pub struct RebootRequiredEvent {
    /// Name of the DPU resource.
    pub dpu_name: String,
    /// Name of the DPUNode resource.
    pub node_name: String,
    /// Host BMC IP.
    pub host_bmc_ip: IpAddr,
}

/// Event emitted when a DPU is in the NodeEffect phase.
#[derive(Debug, Clone)]
pub struct MaintenanceEvent {
    /// Name of the DPU resource.
    pub dpu_name: String,
    /// Name of the DPUNode resource.
    pub node_name: String,
}

/// Event emitted when a DPU is in the Ready phase.
#[derive(Debug, Clone)]
pub struct DpuReadyEvent {
    /// Name of the DPU resource.
    pub dpu_name: String,
    /// DPU device name (DPUDevice CR name).
    pub device_name: String,
    /// Name of the DPUNode containing this DPU.
    pub node_name: String,
}

/// Event emitted when a DPU is in the Error phase.
#[derive(Debug, Clone)]
pub struct DpuErrorEvent {
    /// Name of the DPU resource.
    pub dpu_name: String,
    /// DPU device name (DPUDevice CR name).
    pub device_name: String,
    /// Name of the DPUNode containing this DPU.
    pub node_name: String,
}

/// Curated snapshot of the DPF CRs related to a single host. Produced by
/// [`crate::DpfSdk::snapshot_host`]. Designed for ad-hoc inspection (e.g.
/// printing as JSON from an admin CLI), not as a stable wire format.
#[derive(Debug, Clone, serde::Serialize)]
pub struct HostDpfSnapshot {
    pub dpu_node: Option<DpuNodeSummary>,
    pub dpu_devices: Vec<DpuDeviceSummary>,
    pub dpus: Vec<DpuSummary>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DpuNodeSummary {
    pub name: String,
    pub labels: BTreeMap<String, String>,
    pub annotations: BTreeMap<String, String>,
    pub dpu_device_refs: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DpuDeviceSummary {
    pub name: String,
    pub labels: BTreeMap<String, String>,
    pub bmc_ip: Option<String>,
    pub bmc_port: Option<i32>,
    pub serial_number: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DpuSummary {
    pub name: String,
    pub labels: BTreeMap<String, String>,
    pub spec_bfb: String,
    pub spec_dpu_flavor: Option<String>,
    pub spec_dpu_device_name: String,
    pub spec_dpu_node_name: String,
    pub status_phase: Option<String>,
    pub status_bfb_file: Option<String>,
    /// `status.conditions`, verbatim. `phase` alone says where a DPU is, not
    /// why it is stuck there; the conditions carry the reason and message.
    pub status_conditions: Option<Vec<Condition>>,
    /// `status.operationalConditions`, verbatim. Separate from `conditions`:
    /// these describe the DPU's health once provisioned, rather than the
    /// progress of provisioning itself.
    pub status_operational_conditions: Option<Vec<DpuStatusOperationalConditions>>,
    /// `status.agentStatus`, verbatim. What the DPU-side agent reports about
    /// itself, including its own conditions, kubelet version, and reboot state.
    pub status_agent_status: Option<DpuStatusAgentStatus>,
}

/// Service version resolved from a DPUDeployment's services and their DPUServiceTemplate CRs.
/// Used by [`crate::DpfSdk::get_service_versions_for_dpu`] to populate the DPU inventory.
#[derive(Debug, Clone)]
pub struct DpuServiceVersion {
    /// Image case: basename after the final `/` of `helmChart.values.image.repository`.
    /// Helm fallback: `helmChart.source.chart`.
    pub name: String,
    /// Image case: `helmChart.values.image.tag`.
    /// Helm fallback: `helmChart.source.version`.
    pub version: String,
    /// Image case: `helmChart.values.image.repository` up to (not including) the final `/`.
    /// Helm fallback: `helmChart.source.repoURL`.
    pub url: String,
}

/// Helm-chart version observed on a live `DPUServiceTemplate` CR. Used by
/// [`crate::DpfSdk::list_service_template_versions`] so callers (e.g. the
/// admin CLI) can compare configured vs deployed versions.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ServiceTemplateVersion {
    pub cr_name: String,
    pub deployment_service_name: String,
    pub helm_repo_url: String,
    pub helm_chart: Option<String>,
    pub helm_version: String,
    /// Docker image tag extracted from `helm_chart.values.image.tag`, if
    /// present. Empty when the template doesn't pin an image (e.g. dts
    /// relies on the chart default).
    pub docker_image_tag: String,
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;

    /// Provides one normalized intercept-bridging interface for topology validation cases.
    fn intercept_bridge(
        controller_id: u8,
        pf_id: u8,
        vf_id: Option<u8>,
        bridge: &str,
        patch_port: &str,
    ) -> DpfInterceptBridge {
        DpfInterceptBridge::new(
            DpfInterfaceIdentity {
                controller_id,
                pf_id,
                vf_id,
            },
            bridge,
            patch_port,
        )
    }

    /// Verifies all DPF intercept bridging identity, boundary, and rendered-name rejection rules.
    #[test]
    fn dpf_intercept_bridging_validates_identity_and_ovs_contracts() {
        value_scenarios!(
            run = |(interfaces, num_of_vfs)| DpfInterceptBridging::new(interfaces, num_of_vfs).is_ok();
            "empty replacement topology" {
                // FMDS cannot start when a configured replacement inventory omits its PF.
                (vec![], 0) => false,
            }

            "VF-only replacement topology" {
                // A VF cannot supply the single PF endpoint required by FMDS.
                (vec![intercept_bridge(2, 3, Some(4), "br-vf", "p-vf")], 16) => false,
            }

            "PF independent of VF count" {
                // PF selections remain valid even when hardware provisioning creates no VFs.
                (vec![intercept_bridge(2, 3, None, "br-pf", "p-pf")], 0) => true,
            }

            "VF below configured population" {
                // The highest provisioned VF index is accepted.
                (
                    vec![
                        intercept_bridge(2, 3, None, "br-pf", "p-pf"),
                        intercept_bridge(2, 3, Some(15), "br-vf", "p-vf"),
                    ],
                    16,
                ) => true,
            }

            "maximum typed VF endpoint" {
                // Controller/PF identity remains fully typed while VM addressing stops at VF15.
                (
                    vec![
                        intercept_bridge(255, 255, None, "br-pf", "p-pf"),
                        intercept_bridge(255, 255, Some(15), "br-vf", "p-vf"),
                    ],
                    126,
                ) => true,
            }

            "VF at configured population" {
                // VF indices are zero-based, so equality with num_of_vfs is out of range.
                (
                    vec![
                        intercept_bridge(2, 3, None, "br-pf", "p-pf"),
                        intercept_bridge(2, 3, Some(16), "br-vf", "p-vf"),
                    ],
                    16,
                ) => false,
            }

            "VF outside configured population below instance limit" {
                // VF8 is valid for VM addressing but absent from a four-VF hardware population.
                (
                    vec![
                        intercept_bridge(2, 3, None, "br-pf", "p-pf"),
                        intercept_bridge(2, 3, Some(8), "br-vf", "p-vf"),
                    ],
                    4,
                ) => false,
            }

            "VF above instance addressing limit" {
                // Additional hardware VFs are not valid VMaaS topology endpoints.
                (
                    vec![
                        intercept_bridge(2, 3, None, "br-pf", "p-pf"),
                        intercept_bridge(2, 3, Some(16), "br-vf", "p-vf"),
                    ],
                    126,
                ) => false,
            }

            "hardware VF population above platform limit" {
                // BlueField provisioning supports at most 126 hardware VFs per PF.
                (vec![intercept_bridge(2, 3, None, "br-pf", "p-pf")], 127) => false,
            }

            "duplicate typed identity" {
                // Different legacy entries cannot select the same DPF interface twice.
                (
                    vec![
                        intercept_bridge(2, 3, None, "br-pf", "p-pf"),
                        intercept_bridge(2, 3, Some(4), "br-a", "p-a"),
                        intercept_bridge(2, 3, Some(4), "br-b", "p-b"),
                    ],
                    16,
                ) => false,
            }

            "multiple selected parents" {
                // Service runtimes expose one logical PF0, so entries cannot span hardware parents.
                (
                    vec![
                        intercept_bridge(1, 3, None, "br-a", "p-a"),
                        intercept_bridge(2, 3, Some(4), "br-b", "p-b"),
                    ],
                    16,
                ) => false,
            }

            "long OVS patch port" {
                // Patch ports are OVSDB objects and do not inherit Linux's 15-byte netdev limit.
                (
                    vec![intercept_bridge(
                        1,
                        2,
                        None,
                        "br-host",
                        "patch-br-host-to-hbn",
                    )],
                    16,
                ) => true,
            }

            "DPF generated patch-port grammar" {
                // The checked-in CRD documents underscore-containing autogenerated patch names.
                (
                    vec![intercept_bridge(
                        1,
                        2,
                        None,
                        "br-host",
                        "p_brovn_to_brsfc_7aea60f7",
                    )],
                    16,
                ) => true,
            }

            "duplicate bridge" {
                // One intermediate bridge cannot own two independently managed Patch peers.
                (
                    vec![
                        intercept_bridge(1, 2, None, "br-pf", "p-pf"),
                        intercept_bridge(1, 2, Some(3), "br-shared", "p-a"),
                        intercept_bridge(1, 2, Some(4), "br-shared", "p-b"),
                    ],
                    16,
                ) => false,
            }

            "bridge and patch collision" {
                // Bridge and port names share OVS's global object namespace in this topology.
                (
                    vec![
                        intercept_bridge(1, 2, None, "br-pf", "p-pf"),
                        intercept_bridge(1, 2, Some(3), "br-a", "p-shared"),
                        intercept_bridge(1, 2, Some(4), "p-shared", "p-b"),
                    ],
                    16,
                ) => false,
            }

            "DPF-generated local patch collision" {
                // DPF derives the br-sfc-side port from the configured peer patch name.
                (
                    vec![
                        intercept_bridge(1, 2, None, "br-pf", "x"),
                        intercept_bridge(1, 2, Some(3), "br-vf", "p_brsfc_to_x"),
                    ],
                    16,
                ) => false,
            }

            "omitted provisioned VF representor collision" {
                // NUM_OF_VFS materializes VF4 even when the sparse inventory does not select it.
                (vec![intercept_bridge(1, 2, None, "pf2vf4", "p-pf")], 16) => false,
            }

            "reserved DPF bridge" {
                // An intermediate bridge must not alias DPF's service-chain bridge.
                (vec![intercept_bridge(1, 2, None, "br-sfc", "p-a")], 16) => false,
            }

            "unsafe shell character" {
                // Restrictive validation prevents shell interpolation and OVS ambiguity.
                (vec![intercept_bridge(1, 2, None, "br_bad", "p-a")], 16) => false,
            }

            "uppercase name" {
                // The installed cross-surface contract uses lowercase names only.
                (vec![intercept_bridge(1, 2, None, "Br-bad", "p-a")], 16) => false,
            }

            "unsafe patch-port character" {
                // Patch names are rendered into shell-safe flavor data and cannot contain quotes.
                (vec![intercept_bridge(1, 2, None, "br-host", "p'bad")], 16) => false,
            }

            "name exceeds Linux netdev limit" {
                // Linux-backed OVS ports and bridges must fit the 15-character interface name.
                (vec![intercept_bridge(1, 2, None, "abcdefghijklmnop", "p-a")], 16) => false,
            }
        );

        // A valid-range VM VF must reach the hardware-population gate rather than the VF15 gate.
        assert!(matches!(
            DpfInterceptBridging::new(
                vec![
                    intercept_bridge(2, 3, None, "br-pf", "p-pf"),
                    intercept_bridge(2, 3, Some(8), "br-vf", "p-vf"),
                ],
                4,
            ),
            Err(crate::DpfError::ConfigError(message))
                if message
                    == "DPF intercept-bridging interface c2pf3vf8 selects a VF outside num_of_vfs=4"
        ));
    }

    /// Verifies normalization order and generated names depend only on typed identity.
    #[test]
    fn dpf_intercept_bridging_sorts_by_typed_identity() {
        // Supply entries in reverse identity order.
        let topology = DpfInterceptBridging::new(
            vec![
                intercept_bridge(2, 1, Some(3), "br-b", "p-b"),
                intercept_bridge(2, 1, None, "br-a", "p-a"),
            ],
            16,
        )
        .expect("valid topology must normalize");

        // Stable names and sorting prevent needless immutable flavor hash churn.
        assert_eq!(
            topology
                .interfaces()
                .iter()
                .map(|interface| interface.identity.resource_name())
                .collect::<Vec<_>>(),
            ["c2pf1", "c2pf1vf3"]
        );
    }

    /// `DpuPhase::from(DpuStatusPhase)` is a total conversion; every operator
    /// status phase maps to exactly one simplified `DpuPhase`. This folds the
    /// old `test_dpu_phase_from_status` and enumerates all 17 source variants,
    /// including each provisioning sub-phase that collapses into
    /// `Provisioning(detail)`.
    #[test]
    fn dpu_phase_from_status_maps_every_variant() {
        value_scenarios!(
            run = DpuPhase::from;
            "Initializing -> Provisioning" {
                DpuStatusPhase::Initializing => DpuPhase::Provisioning("Initializing".into()),
            }

            "Pending -> Provisioning" {
                DpuStatusPhase::Pending => DpuPhase::Provisioning("Pending".into()),
            }

            "ConfigFwParameters -> Provisioning" {
                DpuStatusPhase::ConfigFwParameters => DpuPhase::Provisioning("ConfigFwParameters".into()),
            }

            "PrepareBfb -> Provisioning" {
                DpuStatusPhase::PrepareBfb => DpuPhase::Provisioning("PrepareBfb".into()),
            }

            "OsInstalling -> Provisioning" {
                DpuStatusPhase::OsInstalling => DpuPhase::Provisioning("OsInstalling".into()),
            }

            "DpuClusterConfig -> Provisioning" {
                DpuStatusPhase::DpuClusterConfig => DpuPhase::Provisioning("DpuClusterConfig".into()),
            }

            "HostNetworkConfiguration -> Provisioning" {
                DpuStatusPhase::HostNetworkConfiguration => DpuPhase::Provisioning("HostNetworkConfiguration".into()),
            }

            "InitializeInterface -> Provisioning" {
                DpuStatusPhase::InitializeInterface => DpuPhase::Provisioning("InitializeInterface".into()),
            }

            "DpuConfig -> Provisioning" {
                DpuStatusPhase::DpuConfig => DpuPhase::Provisioning("DpuConfig".into()),
            }

            "PerformArmForceRestart -> Provisioning" {
                DpuStatusPhase::PerformArmForceRestart => DpuPhase::Provisioning("PerformArmForceRestart".into()),
            }

            "BmcForceRestart -> Provisioning" {
                DpuStatusPhase::BmcForceRestart => DpuPhase::Provisioning("BmcForceRestart".into()),
            }

            "NodeEffect -> NodeEffect" {
                DpuStatusPhase::NodeEffect => DpuPhase::NodeEffect,
            }

            "NodeEffectRemoval -> NodeEffect" {
                DpuStatusPhase::NodeEffectRemoval => DpuPhase::NodeEffect,
            }

            "Rebooting -> Rebooting" {
                DpuStatusPhase::Rebooting => DpuPhase::Rebooting,
            }

            "CheckingHostRebootRequired -> Rebooting" {
                DpuStatusPhase::CheckingHostRebootRequired => DpuPhase::Rebooting,
            }

            "Ready -> Ready" {
                DpuStatusPhase::Ready => DpuPhase::Ready,
            }

            "Error -> Error" {
                DpuStatusPhase::Error => DpuPhase::Error,
            }

            "Deleting -> Deleting" {
                DpuStatusPhase::Deleting => DpuPhase::Deleting,
            }
        );
    }

    /// `AsRef<str>` for `DpuPhase` renders each variant to its canonical name;
    /// a provisioning phase renders its detail string verbatim. Covers all six
    /// `DpuPhase` variants, including an empty-detail provisioning phase.
    ///
    /// `Display` delegates to `AsRef<str>`, so each row also asserts that
    /// `to_string()` agrees with `as_ref()` before yielding the rendered name —
    /// folding in the former `dpu_phase_display_matches_as_ref`.
    #[test]
    fn dpu_phase_as_ref_renders_each_variant() {
        value_scenarios!(
            run = |phase: DpuPhase| {
                let as_ref = phase.as_ref().to_string();
                assert_eq!(phase.to_string(), as_ref, "Display must match AsRef");
                as_ref
            };
            "provisioning renders its detail" {
                DpuPhase::Provisioning("OsInstalling".into()) => "OsInstalling".to_string(),
            }

            "provisioning with empty detail renders empty" {
                DpuPhase::Provisioning(String::new()) => String::new(),
            }

            "node effect" {
                DpuPhase::NodeEffect => "NodeEffect".to_string(),
            }

            "rebooting" {
                DpuPhase::Rebooting => "Rebooting".to_string(),
            }

            "ready" {
                DpuPhase::Ready => "Ready".to_string(),
            }

            "error" {
                DpuPhase::Error => "Error".to_string(),
            }

            "deleting" {
                DpuPhase::Deleting => "Deleting".to_string(),
            }
        );
    }

    /// `InitDpfResourcesConfig::default()` seeds the documented defaults: an
    /// empty BFB URL and inventories, the `dpu-deployment` name, the crate
    /// default flavor, 16 VFs, 30 reserved SFs, no intercept-bridging topology,
    /// and no proxy. Probe each field independently.
    #[test]
    fn init_dpf_resources_config_default_fields() {
        value_scenarios!(
            run = |()| InitDpfResourcesConfig::default().bfb_url.is_empty();
            "bfb url is empty" {
                () => true,
            }
        );
        value_scenarios!(
            run = |()| InitDpfResourcesConfig::default().deployment_name;
            "deployment name" {
                () => "dpu-deployment".to_string(),
            }
        );
        value_scenarios!(
            run = |()| InitDpfResourcesConfig::default().flavor_name;
            "flavor name uses crate default" {
                () => crate::flavor::DEFAULT_FLAVOR_NAME.to_string(),
            }
        );
        value_scenarios!(
            run = |()| InitDpfResourcesConfig::default().services.len();
            "services is empty" {
                () => 0usize,
            }
        );
        value_scenarios!(
            run = |()| {
                let config = InitDpfResourcesConfig::default();
                (
                    config.num_of_vfs,
                    config.pf_total_sf_reserved,
                    config.service_vpc_slots.is_empty(),
                    config.deployment_scoped_service_interfaces,
                    config.intercept_bridging.is_none(),
                    config.interfaces.is_empty(),
                )
            };
            "interface projection defaults" {
                // Existing SDK callers retain the historical static 16-VF behavior.
                () => (
                    DEFAULT_DPU_NUM_OF_VFS,
                    DEFAULT_PF_TOTAL_SF_RESERVED,
                    true,
                    false,
                    true,
                    true,
                ),
            }
        );
        value_scenarios!(
            run = |()| InitDpfResourcesConfig::default().proxy.is_none();
            "proxy is none" {
                () => true,
            }
        );
        value_scenarios!(
            run = |()| InitDpfResourcesConfig::default().enable_delay_host_init;
            "host initialization delay is disabled" {
                () => false,
            }
        );
    }
}
