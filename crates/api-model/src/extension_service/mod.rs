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

pub mod service_vpc;

use std::collections::BTreeMap;

use carbide_uuid::extension_service::ExtensionServiceId;
use carbide_uuid::machine::DpuMachineId;
use chrono::prelude::*;
use config_version::{ConfigVersion, Versioned};
use mac_address::MacAddress;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgRow;
use sqlx::{FromRow, Row};

use super::tenant::TenantOrganizationId;
use crate::controller_outcome::PersistentStateHandlerOutcome;

/// The prefix used for the stable DPF resource and Helm release owned by an
/// extension service.
pub const DPF_HELM_CHART_NAME_PREFIX: &str = "extsvc-";
/// The NICo label namespace used for extension-service resources and placement.
pub const DPF_HELM_CHART_LABEL_PREFIX: &str = "nico/";
/// The label placed on a DPUService to identify its owning extension service.
pub const DPF_HELM_CHART_OWNER_LABEL: &str = "nico/extension-service-id";
/// The interface ordinal propagated to DPF registration resources and their children.
pub const DPF_HELM_CHART_INTERFACE_ORDINAL_LABEL: &str = "nico/extension-service-interface-ordinal";
/// The fixed service-VPC slot propagated to slot-specific registration resources.
pub const DPF_HELM_CHART_SERVICE_VPC_SLOT_LABEL: &str = "nico/extension-service-vpc-slot";
/// The value used to enable a UUID-derived DPU placement label.
pub const DPF_HELM_CHART_PLACEMENT_LABEL_VALUE: &str = "enabled";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ExtensionServiceType {
    KubernetesPod,
    DpfHelmChart,
}

/// Address family required by one service-facing VPC interface.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ServiceVpcAddressFamily {
    /// The service interface uses IPv4.
    Ipv4,
    /// The service interface uses IPv6.
    Ipv6,
}

/// Network requirement declared by an extension service.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceVpcInterfaceRequirement {
    /// Address family used by this interface.
    pub address_family: ServiceVpcAddressFamily,
}

/// Retains desired DPU exclusions across attachment cleanup and DPF chain recreation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, sqlx::FromRow)]
pub struct ExtensionServiceChainSelector {
    /// Extension service whose chain uses these exclusions.
    pub service_id: ExtensionServiceId,
    /// Zero-based service interface position.
    #[sqlx(try_from = "i32")]
    pub interface_ordinal: u32,
    /// Fixed service-VPC slot selected by the chain.
    #[sqlx(try_from = "i32")]
    pub slot: u32,
    /// DPUs excluded from this chain; ordering has no meaning.
    pub excluded_dpu_ids: Vec<DpuMachineId>,
    /// Configuration version advanced whenever exclusion membership changes.
    pub version: ConfigVersion,
}

/// Stable MAC assignment shared by every attachment of one service interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionServiceInterfaceMac {
    /// Service that owns this MAC assignment.
    pub service_id: ExtensionServiceId,
    /// Zero-based position in the service's interface requirements.
    pub interface_ordinal: u32,
    /// MAC reused for this service interface on every attached DPU.
    pub mac_address: MacAddress,
}

impl ExtensionServiceInterfaceMac {
    /// Derives one collision-attempt candidate while keeping MAC identity stable across retries.
    /// Domain separation prevents another UUID-derived identifier from accidentally sharing this
    /// space.
    pub fn candidate(service_id: ExtensionServiceId, interface_ordinal: u32, attempt: u32) -> Self {
        // Hash the complete identity and attempt so collision recovery remains deterministic after
        // restart.
        let service_uuid: uuid::Uuid = service_id.into();
        let digest = Sha256::new()
            .chain_update(b"nico-extension-service-interface-mac-v1")
            .chain_update(service_uuid.as_bytes())
            .chain_update(interface_ordinal.to_be_bytes())
            .chain_update(attempt.to_be_bytes())
            .finalize();
        let mut bytes = [
            digest[0], digest[1], digest[2], digest[3], digest[4], digest[5],
        ];

        // Ethernet bit zero is multicast and bit one marks a locally administered address.
        bytes[0] = (bytes[0] & 0xfe) | 0x02;
        Self {
            service_id,
            interface_ordinal,
            mac_address: MacAddress::new(bytes),
        }
    }
}

impl std::fmt::Display for ExtensionServiceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExtensionServiceType::KubernetesPod => write!(f, "kubernetes_pod"),
            ExtensionServiceType::DpfHelmChart => write!(f, "dpf_helm_chart"),
        }
    }
}

#[derive(thiserror::Error, Debug, Clone)]
#[error("extension service type \"{0}\" is not valid")]
pub struct InvalidExtensionServiceTypeError(String);

impl std::str::FromStr for ExtensionServiceType {
    type Err = InvalidExtensionServiceTypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "kubernetes_pod" => Ok(ExtensionServiceType::KubernetesPod),
            "dpf_helm_chart" => Ok(ExtensionServiceType::DpfHelmChart),
            _ => Err(InvalidExtensionServiceTypeError(s.to_string())),
        }
    }
}

/// Immutable placement policy for a Helm registration.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum DpuTarget {
    /// The authoritative primary physical DPU attached to the host.
    Primary,
    /// DPUs used by the instance network configuration, including legacy fallbacks.
    AllActive,
    /// Every physical attached DPU, irrespective of networking and health.
    All,
}

/// Controls whether the service deploys at creation or through instance attachment.
/// This choice cannot change after creation because it determines which DPUs run the service.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum ExtensionServiceDeploymentType {
    /// The service deploys to selected DPUs when attached to an instance.
    #[default]
    DemandDriven,
    /// Creation requests deployment to all DPUs managed by DPF, without instance attachment.
    Baseline,
}

impl std::fmt::Display for ExtensionServiceDeploymentType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DemandDriven => write!(f, "demand_driven"),
            Self::Baseline => write!(f, "baseline"),
        }
    }
}

impl DpuTarget {
    /// Resolves a deterministic target set, rejecting incomplete primary inventory.
    pub fn resolve(
        self,
        attached: &[carbide_uuid::machine::DpuMachineId],
        primary: Option<carbide_uuid::machine::DpuMachineId>,
        used: &[carbide_uuid::machine::DpuMachineId],
    ) -> Result<Vec<carbide_uuid::machine::DpuMachineId>, &'static str> {
        let mut targets = match self {
            Self::All => attached.to_vec(),
            Self::AllActive => {
                if used.iter().any(|id| !attached.contains(id)) {
                    return Err("used DPU is absent from attached inventory");
                }
                used.to_vec()
            }
            Self::Primary => vec![
                primary
                    .filter(|id| attached.contains(id))
                    .ok_or("primary DPU is missing or absent from attached inventory")?,
            ],
        };
        targets.sort_unstable();
        targets.dedup();
        if targets.is_empty() {
            return Err("active Helm service has no resolved DPU targets");
        }
        Ok(targets)
    }
}

fn read_dpu_target(
    row: &PgRow,
    service_type: &ExtensionServiceType,
    deployment_type: ExtensionServiceDeploymentType,
) -> Result<Option<DpuTarget>, sqlx::Error> {
    let target = row.try_get("dpu_target")?;
    match (service_type, deployment_type, target) {
        (
            ExtensionServiceType::DpfHelmChart,
            ExtensionServiceDeploymentType::DemandDriven,
            Some(_),
        )
        | (ExtensionServiceType::DpfHelmChart, ExtensionServiceDeploymentType::Baseline, None)
        | (
            ExtensionServiceType::KubernetesPod,
            ExtensionServiceDeploymentType::DemandDriven,
            None,
        ) => Ok(target),
        _ => Err(sqlx::Error::Protocol(
            "inconsistent extension service type, deployment type, or DPU target".into(),
        )),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionService {
    pub id: ExtensionServiceId,
    pub service_type: ExtensionServiceType,
    /// Whether the service deploys at creation or through instance attachment; immutable
    #[serde(default)]
    pub deployment_type: ExtensionServiceDeploymentType,
    /// Which DPUs on an instance's host run a demand-driven Helm service; immutable.
    /// Absent for baseline services, which deploy to all DPUs, and Kubernetes Pod services.
    pub dpu_target: Option<DpuTarget>,
    pub name: String,
    pub tenant_organization_id: TenantOrganizationId,
    pub description: String,
    /// Service-facing interface requirements in ordinal order.
    #[serde(default)]
    pub service_vpc_interfaces: Vec<ServiceVpcInterfaceRequirement>,
    pub version_ctr: i32, // Version counter for the extension service, always incremented
    /// Controller-owned registration status. Kubernetes Pod services are
    /// synchronously ready, while DPF Helm services reconcile this lifecycle
    /// asynchronously.
    #[serde(skip, default)]
    pub status: ExtensionServiceStatus,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    pub deleted: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct ExtensionServiceStatus {
    /// This version is independent of [`ExtensionService::version_ctr`]: it
    /// prevents a stale asynchronous controller iteration from overwriting a
    /// newer desired lifecycle request.
    pub controller_state: Versioned<ExtensionServiceLifecycleState>,
    pub controller_state_outcome: Option<PersistentStateHandlerOutcome>,
}

impl Default for ExtensionServiceStatus {
    fn default() -> Self {
        Self {
            controller_state: Versioned::new(
                ExtensionServiceLifecycleState::Ready,
                ConfigVersion::initial(),
            ),
            controller_state_outcome: None,
        }
    }
}

impl<'r> sqlx::FromRow<'r, PgRow> for ExtensionService {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let service_type_str: String = row.try_get("type")?;
        let service_type = service_type_str
            .parse::<ExtensionServiceType>()
            .map_err(|e| sqlx::Error::ColumnDecode {
                index: "type".to_string(),
                source: Box::new(e),
            })?;

        let tenant_organization_id: String = row.try_get("tenant_organization_id")?;
        let controller_state: sqlx::types::Json<ExtensionServiceLifecycleState> =
            row.try_get("controller_state")?;
        let controller_state_outcome: Option<sqlx::types::Json<PersistentStateHandlerOutcome>> =
            row.try_get("controller_state_outcome")?;

        let deployment_type: ExtensionServiceDeploymentType = row.try_get("deployment_type")?;
        let dpu_target = read_dpu_target(row, &service_type, deployment_type)?;

        Ok(ExtensionService {
            id: row.try_get("id")?,
            service_type,
            deployment_type,
            dpu_target,
            name: row.try_get("name")?,
            tenant_organization_id: tenant_organization_id
                .parse::<TenantOrganizationId>()
                .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
            description: row.try_get("description")?,
            service_vpc_interfaces: row
                .try_get::<sqlx::types::Json<Vec<ServiceVpcInterfaceRequirement>>, _>(
                    "service_vpc_interfaces",
                )?
                .0,
            version_ctr: row.try_get::<i32, _>("version_ctr")?,
            status: ExtensionServiceStatus {
                controller_state: Versioned::new(
                    controller_state.0,
                    row.try_get("controller_state_version")?,
                ),
                controller_state_outcome: controller_state_outcome.map(|outcome| outcome.0),
            },
            created: row.try_get("created")?,
            updated: row.try_get("updated")?,
            deleted: row.try_get("deleted")?,
        })
    }
}

/// A service version's definition and metadata, with fields named for `extension_service_versions` columns.
/// The unmapped `dpf_service_id` column reserves a case-insensitive DPF identity during creation.
#[derive(Debug, Clone, Serialize, Deserialize, carbide_macros::DbTable)]
#[db_table(name = "extension_service_versions")]
pub struct ExtensionServiceVersionInfo {
    pub service_id: ExtensionServiceId,
    pub version: ConfigVersion,
    pub created: DateTime<Utc>,
    pub data: String,
    pub observability: Option<ExtensionServiceObservability>,
    pub has_credential: bool,
    pub deleted: Option<DateTime<Utc>>,
}

impl<'r> sqlx::FromRow<'r, PgRow> for ExtensionServiceVersionInfo {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let obvs: Option<sqlx::types::Json<ExtensionServiceObservability>> =
            row.try_get("observability")?;

        Ok(ExtensionServiceVersionInfo {
            service_id: row.try_get("service_id")?,
            version: row.try_get("version")?,
            data: row.try_get("data")?,
            has_credential: row.try_get("has_credential")?,
            created: row.try_get("created")?,
            deleted: row.try_get("deleted")?,
            observability: obvs.map(|o| o.0),
        })
    }
}

/// A snapshot of the extension service information from DB that matches rpc::ExtensionService message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionServiceSnapshot {
    pub service_id: ExtensionServiceId,
    pub service_type: ExtensionServiceType,
    /// Whether the service deploys at creation or through instance attachment; cannot be changed.
    #[serde(default)]
    pub deployment_type: ExtensionServiceDeploymentType,
    /// Which DPUs on an instance's host run a demand-driven Helm service; cannot be changed.
    /// Absent for baseline services, which deploy to all DPUs, and Kubernetes Pod services.
    pub dpu_target: Option<DpuTarget>,
    pub service_name: String,
    pub tenant_organization_id: TenantOrganizationId,
    pub version_ctr: i32,
    pub latest_version: Option<ExtensionServiceVersionInfo>,
    /// Complete non-deleted inventory, ordered by version number and then
    /// creation time, both descending.
    pub active_versions: Vec<ConfigVersion>,
    pub description: String,
    /// Service-facing interface requirements in ordinal order.
    pub service_vpc_interfaces: Vec<ServiceVpcInterfaceRequirement>,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    pub deleted: Option<DateTime<Utc>>,
    /// Lifecycle state for the extension service registration.
    pub lifecycle_state: ExtensionServiceLifecycleState,
    pub lifecycle_state_version: ConfigVersion,
    pub lifecycle_state_outcome: Option<PersistentStateHandlerOutcome>,
}

impl<'r> FromRow<'r, PgRow> for ExtensionServiceSnapshot {
    /// Returns [`sqlx::Error::ColumnDecode`] naming `active_versions` when any
    /// entry is malformed, rather than returning a partial list.
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        let service_id: ExtensionServiceId = row.try_get("service_id")?;
        let service_type_str: String = row.try_get("service_type")?;
        let service_type = service_type_str
            .parse::<ExtensionServiceType>()
            .map_err(|e| sqlx::Error::ColumnDecode {
                index: "service_type".to_string(),
                source: Box::new(e),
            })?;
        let service_name: String = row.try_get("service_name")?;
        let tenant_organization_id_str: String = row.try_get("tenant_organization_id")?;
        let tenant_organization_id: TenantOrganizationId = tenant_organization_id_str
            .parse::<TenantOrganizationId>()
            .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
        let version_ctr: i32 = row.try_get("version_ctr")?;
        let description: String = row.try_get("description")?;
        let service_vpc_interfaces = row
            .try_get::<sqlx::types::Json<Vec<ServiceVpcInterfaceRequirement>>, _>(
                "service_vpc_interfaces",
            )?
            .0;
        let created: DateTime<Utc> = row.try_get("created")?;
        let updated: DateTime<Utc> = row.try_get("updated")?;
        let deleted: Option<DateTime<Utc>> = row.try_get("deleted")?;
        let lifecycle_state: Option<sqlx::types::Json<ExtensionServiceLifecycleState>> =
            row.try_get("controller_state")?;
        let lifecycle_state_version: ConfigVersion = row.try_get("controller_state_version")?;
        let lifecycle_state_outcome: Option<sqlx::types::Json<PersistentStateHandlerOutcome>> =
            row.try_get("controller_state_outcome")?;

        let active_versions_str: Vec<String> = row.try_get("active_versions")?;
        let active_versions: Vec<ConfigVersion> = active_versions_str
            .iter()
            .map(|s| s.parse())
            .collect::<Result<_, _>>()
            .map_err(|e| sqlx::Error::ColumnDecode {
                index: "active_versions".to_string(),
                source: Box::new(e),
            })?;

        let latest_version = row.try_get("latest_version")?;
        let latest_data = row.try_get("latest_data")?;
        let latest_has_credential = row.try_get("latest_has_credential")?;
        let latest_created = row.try_get("latest_created")?;

        let latest_observability: Option<sqlx::types::Json<ExtensionServiceObservability>> =
            row.try_get("latest_observability")?;

        let latest_service_version = match (
            latest_version,
            latest_data,
            latest_has_credential,
            latest_created,
        ) {
            (Some(version), Some(data), Some(has_credential), Some(created)) => {
                Some(ExtensionServiceVersionInfo {
                    service_id,
                    version,
                    data,
                    observability: latest_observability.map(|o| o.0),
                    has_credential,
                    created,
                    deleted: None,
                })
            }
            _ => None,
        };
        let lifecycle_state = lifecycle_state
            .map(|state| state.0)
            .ok_or_else(|| sqlx::Error::ColumnNotFound("controller_state".to_string()))?;

        let deployment_type: ExtensionServiceDeploymentType = row.try_get("deployment_type")?;
        let dpu_target = read_dpu_target(row, &service_type, deployment_type)?;

        Ok(ExtensionServiceSnapshot {
            service_id,
            service_type,
            deployment_type,
            dpu_target,
            service_name,
            tenant_organization_id,
            version_ctr,
            latest_version: latest_service_version,
            active_versions,
            description,
            service_vpc_interfaces,
            created,
            updated,
            deleted,
            lifecycle_state,
            lifecycle_state_version,
            lifecycle_state_outcome: lifecycle_state_outcome.map(|outcome| outcome.0),
        })
    }
}

/// Observability configuration options for an extension service version.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExtensionServiceObservabilityConfigTypePrometheus {
    pub scrape_interval_seconds: u32,
    pub endpoint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExtensionServiceObservabilityConfigTypeLogging {
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ExtensionServiceObservabilityConfigType {
    Prometheus(ExtensionServiceObservabilityConfigTypePrometheus),
    Logging(ExtensionServiceObservabilityConfigTypeLogging),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExtensionServiceObservabilityConfig {
    pub name: Option<String>,
    pub config: ExtensionServiceObservabilityConfigType,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExtensionServiceObservability {
    pub configs: Vec<ExtensionServiceObservabilityConfig>,
}

/// Immutable identity derived from an extension-service UUID for its DPF
/// resources and placement label.
///
/// `extsvc-` plus a canonical UUID is 43 characters.  That fits DPF's
/// 63-character DPUService name limit, Kubernetes' 63-character label-name
/// limit, and Helm's 53-character release-name limit without truncation or a
/// collision-prone hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpfHelmChartIdentity {
    pub dpu_service_name: String,
    pub helm_release_name: String,
    pub placement_label_key: String,
}

impl DpfHelmChartIdentity {
    /// Derives collision-free Kubernetes and Helm identities from the complete service UUID.
    /// Keeping one canonical derivation prevents API, controller, and activation naming drift.
    pub fn from_service_id(service_id: ExtensionServiceId) -> Self {
        let dpu_service_name = format!("{DPF_HELM_CHART_NAME_PREFIX}{service_id}");
        Self {
            placement_label_key: format!("{DPF_HELM_CHART_LABEL_PREFIX}{dpu_service_name}"),
            helm_release_name: dpu_service_name.clone(),
            dpu_service_name,
        }
    }

    /// Returns the service-side DPUServiceInterface name for one declared ordinal.
    /// The UUID-bearing parent keeps this pod-local interface identity globally unique.
    pub fn service_interface_name(&self, interface_ordinal: u32) -> String {
        format!("{}-if{interface_ordinal}-svc", self.dpu_service_name)
    }

    /// Returns a slot-specific patch-interface name for one service interface.
    /// Sharing this formula with activation avoids selecting a different dormant parent.
    pub fn slot_patch_interface_name(&self, interface_ordinal: u32, slot: u32) -> String {
        format!(
            "{}-if{interface_ordinal}-slot{slot}-patch",
            self.dpu_service_name
        )
    }

    /// Returns a slot-specific chain name for one service interface.
    /// Its deterministic identity lets reconciliation distinguish replacement from adoption.
    pub fn slot_chain_name(&self, interface_ordinal: u32, slot: u32) -> String {
        format!(
            "{}-if{interface_ordinal}-slot{slot}-chain",
            self.dpu_service_name
        )
    }

    /// Returns the activation label selecting one service interface and fixed slot.
    /// Registration requires this label while leaving it absent from every DPU until activation.
    pub fn slot_placement_label_key(&self, interface_ordinal: u32, slot: u32) -> String {
        format!(
            "{DPF_HELM_CHART_LABEL_PREFIX}{}-if{interface_ordinal}-slot{slot}",
            self.dpu_service_name
        )
    }
}

/// Tenant-provided Helm chart data for a DPF Helm chart extension service.
///
/// This is intentionally the NICo API contract rather than a representation of
/// the DPUService CR.  NICo owns the remaining DPUService fields, including
/// the release name and placement selector.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DpfHelmChartServiceData {
    #[serde(rename = "repoURL")]
    pub repo_url: String,
    #[serde(rename = "chartName")]
    pub chart_name: String,
    #[serde(rename = "chartVersion")]
    pub chart_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "serviceID")]
    pub service_id: Option<String>,
    /// If not provided, uses `dpf-operator-system`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "deployInCluster"
    )]
    pub deploy_in_cluster: Option<bool>,
    pub security: DpfHelmChartServiceSecurity,
    /// Optional chart-specific values. When absent, no `helmChart.values`
    /// field is sent to DPF.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "serviceDaemonSet"
    )]
    pub service_daemon_set: Option<DpfHelmChartServiceDaemonSet>,
}

/// Security settings projected onto the DPF DPUService.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DpfHelmChartServiceSecurity {
    pub privileged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spiffe: Option<DpfHelmChartServiceSpiffe>,
}

/// Enables SPIFFE workload identity when present in extension-service data.
///
/// DPF currently has no SPIFFE configs, so the empty object is used as a
/// presence-gated opt-in.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DpfHelmChartServiceSpiffe {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DpfHelmChartServiceDaemonSet {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<BTreeMap<String, DpfHelmChartIntOrString>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "updateStrategy"
    )]
    pub update_strategy: Option<DpfHelmChartDaemonSetUpdateStrategy>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DpfHelmChartDaemonSetUpdateStrategy {
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "type")]
    pub strategy_type: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "rollingUpdate"
    )]
    pub rolling_update: Option<DpfHelmChartDaemonSetRollingUpdate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DpfHelmChartDaemonSetRollingUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "maxSurge")]
    pub max_surge: Option<DpfHelmChartIntOrString>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "maxUnavailable"
    )]
    pub max_unavailable: Option<DpfHelmChartIntOrString>,
}

/// Preserves the integer-or-string wire representation used by DPF fields
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum DpfHelmChartIntOrString {
    Int(i32),
    String(String),
}

#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum DpfHelmChartServiceDataError {
    #[error("invalid DPF helm chart data JSON: {0}")]
    Json(String),
    #[error("{0} must not be empty")]
    MissingField(&'static str),
    #[error("serviceID must not contain NUL characters")]
    InvalidServiceIdNul,
    /// Rejects malformed namespace names before they can be used in Kubernetes requests.
    #[error(
        "namespace must be at most 63 lowercase letters, digits, or hyphens, beginning and ending with a letter or digit"
    )]
    InvalidNamespace,
    #[error("repoURL must begin with oci:// or https://")]
    InvalidRepositoryUrl,
    #[error(
        "deployInCluster must be explicitly set to false for DPF helm chart extension services"
    )]
    InvalidDeployInCluster,
    #[error("tenant values may not set NICo-owned field serviceDaemonSet.nodeSelector")]
    ReservedNodeSelector,
    /// Rejects invalid SF requests during Service VPC resource construction to avoid replacing
    /// malformed caller quantities with a derived minimum.
    #[error(
        // xtask:allow-error-case (Kubernetes is a proper noun)
        "serviceDaemonSet.resources[\"nvidia.com/bf_sf\"] must be a nonnegative whole-number Kubernetes quantity within the signed 64-bit range"
    )]
    InvalidSfQuantity,
}

impl DpfHelmChartServiceData {
    /// Parses the complete Helm-service definition accepted by the NICo API.
    pub fn parse(data: &str) -> Result<Self, DpfHelmChartServiceDataError> {
        let parsed: Self = serde_json::from_str(data)
            .map_err(|error| DpfHelmChartServiceDataError::Json(error.to_string()))?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Parses the DPUService namespace only for deletion
    pub fn parse_namespace(data: &str) -> Result<Option<String>, DpfHelmChartServiceDataError> {
        #[derive(Deserialize)]
        struct Namespace {
            namespace: Option<String>,
        }

        // Deserialize only the field needed to locate the Kubernetes resource.
        let Namespace { namespace } = serde_json::from_str(data)
            .map_err(|error| DpfHelmChartServiceDataError::Json(error.to_string()))?;
        Self::validate_namespace(namespace.as_deref())?;
        Ok(namespace)
    }

    /// Produces a stable, normalized encoding suitable for durable desired
    /// state. `values` remains absent when the caller omitted it.
    pub fn normalized_json(&self) -> Result<String, DpfHelmChartServiceDataError> {
        serde_json::to_string(self)
            .map_err(|error| DpfHelmChartServiceDataError::Json(error.to_string()))
    }

    /// Parses a complete definition and returns the canonical JSON encoding
    /// that later persistence paths must store as desired state.
    pub fn parse_normalized(data: &str) -> Result<String, DpfHelmChartServiceDataError> {
        Self::parse(data)?.normalized_json()
    }

    fn validate(&self) -> Result<(), DpfHelmChartServiceDataError> {
        if self.repo_url.is_empty() {
            return Err(DpfHelmChartServiceDataError::MissingField("repoURL"));
        }
        if !(self.repo_url.starts_with("oci://") || self.repo_url.starts_with("https://")) {
            return Err(DpfHelmChartServiceDataError::InvalidRepositoryUrl);
        }
        if self.chart_name.is_empty() {
            return Err(DpfHelmChartServiceDataError::MissingField("chartName"));
        }
        if self.chart_version.is_empty() {
            return Err(DpfHelmChartServiceDataError::MissingField("chartVersion"));
        }
        // serviceID is required
        if matches!(self.service_id.as_deref(), None | Some("")) {
            return Err(DpfHelmChartServiceDataError::MissingField("serviceID"));
        }
        if self.service_id.as_ref().is_some_and(|id| id.contains('\0')) {
            return Err(DpfHelmChartServiceDataError::InvalidServiceIdNul);
        }
        Self::validate_namespace(self.namespace.as_deref())?;
        // Currently only allow deploy_in_cluster to be false so extension service
        // only gets deployed in DPU clusters
        if self.deploy_in_cluster != Some(false) {
            return Err(DpfHelmChartServiceDataError::InvalidDeployInCluster);
        }
        if self.values.as_ref().is_some_and(|values| {
            values
                .get("serviceDaemonSet")
                .and_then(serde_json::Value::as_object)
                .is_some_and(|service_daemon_set| service_daemon_set.contains_key("nodeSelector"))
        }) {
            return Err(DpfHelmChartServiceDataError::ReservedNodeSelector);
        }
        Ok(())
    }

    /// Applies the same Kubernetes namespace validation during registration and cleanup
    /// so both paths address the same resource.
    fn validate_namespace(namespace: Option<&str>) -> Result<(), DpfHelmChartServiceDataError> {
        let Some(namespace) = namespace else {
            return Ok(());
        };

        // Validate the provided name before it becomes part of a Kubernetes request.
        let is_valid_namespace = !namespace.is_empty()
            && namespace.len() <= 63
            && namespace
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !namespace.starts_with('-')
            && !namespace.ends_with('-');
        if !is_valid_namespace {
            return Err(DpfHelmChartServiceDataError::InvalidNamespace);
        }
        Ok(())
    }
}

/// Durable lifecycle state for an extension service managed by a state controller.
///
/// The responsible state controller alone advances this value after it has
/// reconciled the service's external resources.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum ExtensionServiceLifecycleState {
    Creating,
    /// `active` was written before this state was renamed. Retain its input
    /// alias so historical backups remain readable; new records use `ready`.
    #[serde(rename = "ready", alias = "active")]
    Ready,
    Updating,
    Deleting,
    Deleted,
    Failed,
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use carbide_test_support::Outcome::*;
    use carbide_test_support::scenarios;

    use super::*;

    #[crate::sqlx_test]
    async fn snapshot_service_type_error_identifies_column(pool: sqlx::PgPool) {
        // Use a projected row because the table constraint rejects unknown service types.
        let row = sqlx::query(
            "SELECT
                $1::uuid AS service_id,
                'virtual_machine'::text AS service_type",
        )
        .bind(ExtensionServiceId::new())
        .fetch_one(&pool)
        .await
        .expect("fetch snapshot row with an invalid service type");

        let error = ExtensionServiceSnapshot::from_row(&row)
            .expect_err("an unknown service type must fail decoding");
        let sqlx::Error::ColumnDecode { index, source } = error else {
            panic!("expected ColumnDecode, got {error:?}");
        };
        assert_eq!(index, "service_type");
        assert!(
            source.is::<InvalidExtensionServiceTypeError>(),
            "{source:?}"
        );
    }

    // ExtensionServiceType parses case-insensitively from its wire form, and an
    // unknown string is rejected.
    #[test]
    fn extension_service_type_from_str() {
        scenarios!(
            run = |s| ExtensionServiceType::from_str(s).map_err(drop);
            "canonical kubernetes_pod" {
                "kubernetes_pod" => Yields(ExtensionServiceType::KubernetesPod),
            }

            "mixed case is normalized" {
                "Kubernetes_Pod" => Yields(ExtensionServiceType::KubernetesPod),
                "DPF_HELM_CHART" => Yields(ExtensionServiceType::DpfHelmChart),
            }

            "unknown type is rejected" {
                "virtual_machine" => Fails,
            }
        );
    }

    // Display is the inverse of from_str: each variant's wire form parses back to it.
    #[test]
    fn extension_service_type_display_round_trips() {
        scenarios!(
            run = |t| ExtensionServiceType::from_str(&t.to_string()).map_err(drop);
            "kubernetes_pod" {
                ExtensionServiceType::KubernetesPod => Yields(ExtensionServiceType::KubernetesPod),
            }

            "dpf_helm_chart" {
                ExtensionServiceType::DpfHelmChart => Yields(ExtensionServiceType::DpfHelmChart),
            }
        );
    }

    #[test]
    fn dpf_helm_chart_data_accepts_omitted_values() {
        let input = r#"{
                "chartVersion":"1.2.3",
                "serviceID":"tenant-service-v1",
                "deployInCluster":false,
                "security":{"privileged":false},
                "repoURL":"oci://registry.example.com/charts",
                "chartName":"tenant-service"
            }"#;
        let data = DpfHelmChartServiceData::parse(input).unwrap();

        assert_eq!(data.values, None);
        assert_eq!(
            data.normalized_json().unwrap(),
            r#"{"repoURL":"oci://registry.example.com/charts","chartName":"tenant-service","chartVersion":"1.2.3","serviceID":"tenant-service-v1","deployInCluster":false,"security":{"privileged":false}}"#
        );
        assert_eq!(
            DpfHelmChartServiceData::parse_normalized(input).unwrap(),
            data.normalized_json().unwrap()
        );
    }

    /// Ensures decoded NUL in Helm values remains valid because only the
    /// separately stored service identity is constrained by PostgreSQL text.
    #[test]
    fn dpf_helm_chart_data_accepts_nul_in_values() {
        // Parse a valid identity with an escaped NUL inside arbitrary chart values.
        let input = r#"{
            "repoURL":"oci://registry.example.com/charts",
            "chartName":"tenant-service",
            "chartVersion":"1.2.3",
            "serviceID":"tenant-service-v1",
            "deployInCluster":false,
            "security":{"privileged":false},
            "values":{"payload":"\u0000"}
        }"#;
        let parsed = DpfHelmChartServiceData::parse(input).expect("NUL in values is allowed");

        // Preserve the decoded value through normalization without treating it as an ID.
        let normalized = parsed.normalized_json().expect("normalize chart data");
        let reparsed = DpfHelmChartServiceData::parse(&normalized).expect("parse normalized data");
        assert_eq!(reparsed.values, parsed.values);
    }

    #[test]
    fn dpf_helm_chart_data_rejects_invalid_or_nico_owned_fields() {
        let required = r#"{
            "repoURL":"https://charts.example.com",
            "chartName":"tenant-service",
            "chartVersion":"1.2.3",
            "serviceID":"tenant-service-v1",
            "deployInCluster":false,
            "security":{"privileged":true},
            "values": %VALUES%
        }"#;

        assert!(matches!(
            DpfHelmChartServiceData::parse(&required.replace("%VALUES%", "[]")),
            Err(DpfHelmChartServiceDataError::Json(_))
        ));

        // A missing workload identity is invalid even when every other required field is present.
        let missing_service_id = required
            .replace("            \"serviceID\":\"tenant-service-v1\",\n", "")
            .replace("%VALUES%", "{}");
        assert_eq!(
            DpfHelmChartServiceData::parse(&missing_service_id),
            Err(DpfHelmChartServiceDataError::MissingField("serviceID"))
        );
        assert_eq!(
            DpfHelmChartServiceData::parse(
                &required.replace("%VALUES%", r#"{"serviceDaemonSet":{"nodeSelector":{}}}"#)
            ),
            Err(DpfHelmChartServiceDataError::ReservedNodeSelector)
        );

        // The deployment location must be explicit
        let missing_deploy_in_cluster = required
            .replace("            \"deployInCluster\":false,\n", "")
            .replace("%VALUES%", "{}");
        assert_eq!(
            DpfHelmChartServiceData::parse(&missing_deploy_in_cluster),
            Err(DpfHelmChartServiceDataError::InvalidDeployInCluster)
        );

        // For now, only support deployInCluster=false
        let host_cluster = required
            .replace("\"deployInCluster\":false", "\"deployInCluster\":true")
            .replace("%VALUES%", "{}");
        assert_eq!(
            DpfHelmChartServiceData::parse(&host_cluster),
            Err(DpfHelmChartServiceDataError::InvalidDeployInCluster)
        );
    }

    /// Verifies the namespace fits Kubernetes DNS-label syntax and survives normalization so that
    /// reconciliation can use the stored name directly in namespaced requests.
    #[test]
    fn dpf_helm_chart_data_validates_namespace() {
        // Start with otherwise valid Helm data so only the namespace changes the outcome.
        let input = serde_json::json!({
            "repoURL": "oci://registry.example.com/charts",
            "chartName": "tenant-service",
            "chartVersion": "1.2.3",
            "serviceID": "tenant-service-v1",
            "deployInCluster": false,
            "security": {"privileged": false},
        });
        scenarios!(
            run = |namespace: String| {
                let mut input = input.clone();
                input["namespace"] = serde_json::Value::String(namespace);
                let normalized = DpfHelmChartServiceData::parse_normalized(&input.to_string())?;
                Ok(DpfHelmChartServiceData::parse(&normalized)?.namespace)
            };
            "valid namespace" {
                // The chosen namespace must be retained in durable chart data.
                "tenant-workloads".to_owned() => Yields(Some("tenant-workloads".to_owned())),
                // A DNS label can start with a digit and reach the Kubernetes length limit.
                "1".repeat(63) => Yields(Some("1".repeat(63))),
            }

            "invalid namespace" {
                // An explicit empty value must fail instead of selecting the default namespace.
                String::new() => FailsWith(DpfHelmChartServiceDataError::InvalidNamespace),
                // A path separator must never become part of the namespaced request path.
                "tenant/workloads".to_owned() => FailsWith(DpfHelmChartServiceDataError::InvalidNamespace),
                // A trailing hyphen violates the label boundary even when the interior is valid.
                "workloads-".to_owned() => FailsWith(DpfHelmChartServiceDataError::InvalidNamespace),
                // Kubernetes rejects labels above its maximum length.
                "a".repeat(64) => FailsWith(DpfHelmChartServiceDataError::InvalidNamespace),
            }
        );
    }

    #[test]
    fn dpf_helm_chart_data_validates_and_round_trips_service_daemon_set() {
        let input = r#"{
            "repoURL":"https://charts.example.com",
            "chartName":"tenant-service",
            "chartVersion":"1.2.3",
            "serviceID":"weka-dpu-client-v2",
            "deployInCluster":false,
            "security":{"privileged":true,"spiffe":{}},
            "values":{"serviceDaemonSet":{"labels":{"chart-path":"preserved"}}},
            "serviceDaemonSet":{
                "labels":{"app.kubernetes.io/name":"storage-client","svc.dpu.nvidia.com/custom-flows":"enabled"},
                "annotations":{"example.com/owner":"storage"},
                "resources":{"nvidia.com/bf_sf":1,"memory":"500Mi"},
                "updateStrategy":{"type":"RollingUpdate","rollingUpdate":{"maxSurge":"25%","maxUnavailable":0}}
            }
        }"#;

        let parsed = DpfHelmChartServiceData::parse(input).unwrap();

        // Preserve caller-selected DPUService service ID
        assert_eq!(parsed.service_id.as_deref(), Some("weka-dpu-client-v2"));
        assert_eq!(parsed.deploy_in_cluster, Some(false));
        assert_eq!(parsed.security.spiffe, Some(DpfHelmChartServiceSpiffe {}));
        let daemon_set = parsed.service_daemon_set.as_ref().unwrap();
        assert_eq!(
            daemon_set.resources.as_ref().unwrap()["nvidia.com/bf_sf"],
            DpfHelmChartIntOrString::Int(1)
        );
        assert_eq!(
            daemon_set.resources.as_ref().unwrap()["memory"],
            DpfHelmChartIntOrString::String("500Mi".to_owned())
        );
        assert_eq!(
            daemon_set
                .update_strategy
                .as_ref()
                .unwrap()
                .strategy_type
                .as_deref(),
            Some("RollingUpdate")
        );
        assert_eq!(
            DpfHelmChartServiceData::parse(&parsed.normalized_json().unwrap()).unwrap(),
            parsed
        );
    }

    #[test]
    fn dpf_helm_chart_identity_uses_the_complete_service_uuid() {
        let service_id = ExtensionServiceId::from(
            uuid::Uuid::parse_str("f91aaea9-c117-4d6b-b744-635702317750").unwrap(),
        );

        let identity = DpfHelmChartIdentity::from_service_id(service_id);

        assert_eq!(
            identity.dpu_service_name,
            "extsvc-f91aaea9-c117-4d6b-b744-635702317750"
        );
        assert_eq!(identity.helm_release_name, identity.dpu_service_name);
        assert_eq!(
            identity.placement_label_key,
            "nico/extsvc-f91aaea9-c117-4d6b-b744-635702317750"
        );
        assert!(identity.dpu_service_name.len() <= 53);
        assert!(
            identity
                .placement_label_key
                .split_once('/')
                .unwrap()
                .1
                .len()
                <= 63
        );
    }

    /// Verifies every registration resource derives from the same untruncated UUID identity.
    /// This protects deterministic reconciliation from name collisions across services and slots.
    #[test]
    fn dpf_helm_chart_identity_derives_service_vpc_resource_names() {
        // A fixed UUID makes every expected Kubernetes identity reviewable and stable.
        let service_id = ExtensionServiceId::from(
            uuid::Uuid::parse_str("f91aaea9-c117-4d6b-b744-635702317750").unwrap(),
        );

        // Project ordinal and slot identities from the one canonical service identity.
        let identity = DpfHelmChartIdentity::from_service_id(service_id);

        // Names and the activation selector must retain both dimensions.
        assert_eq!(
            identity.service_interface_name(0),
            "extsvc-f91aaea9-c117-4d6b-b744-635702317750-if0-svc"
        );
        assert_eq!(
            identity.slot_patch_interface_name(0, 2),
            "extsvc-f91aaea9-c117-4d6b-b744-635702317750-if0-slot2-patch"
        );
        assert_eq!(
            identity.slot_chain_name(0, 2),
            "extsvc-f91aaea9-c117-4d6b-b744-635702317750-if0-slot2-chain"
        );
        assert_eq!(
            identity.slot_placement_label_key(0, 2),
            "nico/extsvc-f91aaea9-c117-4d6b-b744-635702317750-if0-slot2"
        );
    }

    /// Verifies repeated fixed inputs are stable, the next attempt differs, and every candidate is
    /// locally administered and unicast, protecting collision recovery from candidate reuse and
    /// invalid Ethernet bits.
    #[test]
    fn extension_service_interface_mac_candidates_preserve_ethernet_identity_contract() {
        // Use a UUID whose raw digest lacks the local bit so the assertion requires normalization.
        let service_id = ExtensionServiceId::from(
            uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap(),
        );

        // Repeat one attempt to verify stable output, then increment the attempt to require a
        // different collision candidate.
        let first = ExtensionServiceInterfaceMac::candidate(service_id, 0, 0);
        let repeated = ExtensionServiceInterfaceMac::candidate(service_id, 0, 0);
        let retry = ExtensionServiceInterfaceMac::candidate(service_id, 0, 1);
        assert_eq!(first, repeated);
        assert_ne!(first.mac_address, retry.mac_address);

        // The low bits encode unicast (zero) and locally administered (one).
        let first_octet = first.mac_address.bytes()[0];
        assert_eq!(first_octet & 0x01, 0);
        assert_eq!(first_octet & 0x02, 0x02);
    }

    #[test]
    fn dpf_helm_chart_lifecycle_states_have_a_stable_database_shape() {
        for (state, json) in [
            (
                ExtensionServiceLifecycleState::Creating,
                r#"{"state":"creating"}"#,
            ),
            (
                ExtensionServiceLifecycleState::Ready,
                r#"{"state":"ready"}"#,
            ),
            (
                ExtensionServiceLifecycleState::Updating,
                r#"{"state":"updating"}"#,
            ),
            (
                ExtensionServiceLifecycleState::Deleting,
                r#"{"state":"deleting"}"#,
            ),
            (
                ExtensionServiceLifecycleState::Deleted,
                r#"{"state":"deleted"}"#,
            ),
            (
                ExtensionServiceLifecycleState::Failed,
                r#"{"state":"failed"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&state).unwrap(), json);
            assert_eq!(
                serde_json::from_str::<ExtensionServiceLifecycleState>(json).unwrap(),
                state
            );
        }
    }

    // The observability config tree round-trips through JSON for each variant,
    // exercising the nested enum and its Prometheus / Logging payloads.
    #[test]
    fn observability_config_json_round_trip() {
        let prometheus = ExtensionServiceObservability {
            configs: vec![ExtensionServiceObservabilityConfig {
                name: Some("metrics".to_string()),
                config: ExtensionServiceObservabilityConfigType::Prometheus(
                    ExtensionServiceObservabilityConfigTypePrometheus {
                        scrape_interval_seconds: 30,
                        endpoint: "/metrics".to_string(),
                    },
                ),
            }],
        };
        let logging = ExtensionServiceObservability {
            configs: vec![ExtensionServiceObservabilityConfig {
                name: None,
                config: ExtensionServiceObservabilityConfigType::Logging(
                    ExtensionServiceObservabilityConfigTypeLogging {
                        path: "/var/log/svc.log".to_string(),
                    },
                ),
            }],
        };
        scenarios!(
            run = |obs| {
                let json = serde_json::to_string(&obs).map_err(drop)?;
                serde_json::from_str::<ExtensionServiceObservability>(&json).map_err(drop)
            };
            "prometheus config" {
                prometheus.clone() => Yields(prometheus),
            }

            "logging config" {
                logging.clone() => Yields(logging),
            }
        );
    }
}
