/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! NMX-C cluster configuration for a Domain.
//!
//! The backend configures one rack's complete switch fabric per request, so this
//! step supports Domains whose member switches are all in one rack, such as the
//! default NVL72 Domain. A Domain spanning several racks or sharing a rack with
//! another Domain is not supported yet.

use carbide_rack::firmware_update::{
    RackSwitchFirmwareInventory, load_rack_switch_firmware_inventory,
};
use carbide_rack_controller::fabric_manager::{
    observed_primary_switch, persist_fabric_manager_statuses, persist_primary_switch,
    switch_endpoint_from_firmware_device, validate_switch_inventory_for_nmx_cluster,
};
use carbide_secrets::credentials::{CredentialKey, CredentialManager};
use carbide_uuid::rack::RackId;
use carbide_uuid::switch::SwitchId;
use component_manager::component_manager::ComponentManager;
use component_manager::config::{
    SwitchMtlsService, effective_switch_mtls_services, switch_mtls_services_as_i32,
};
use component_manager::error::ComponentManagerError;
use component_manager::nv_switch_manager::{
    ScaleUpFabricManagerJobStatus, SwitchCertificateEndpoint,
};
use db::{TransactionVending as _, rack as db_rack, switch as db_switch};
use model::component_manager::ConfigureSwitchCertificateState;
use model::nvlink_domain::NvLinkDomainSnapshot;
use model::rack::{
    ConfigureNmxClusterState, MaintenanceActivity, MaintenanceScope, RackMaintenanceState,
};
use model::rack_type::RackProfile;
use state_controller::CheckApplied;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::firmware::{Outcome, error, generic, member_targets, transition};
use crate::maintenance::domain_scope;
use crate::{NvLinkDomainStateHandlerContext, NvLinkDomainStateHandlerServices};

pub(crate) async fn handle_configure_nmx_cluster(
    state: &mut NvLinkDomainSnapshot,
    nmx_state: &ConfigureNmxClusterState,
    ctx: &mut StateHandlerContext<'_, NvLinkDomainStateHandlerContext>,
) -> Outcome {
    let scope = domain_scope(state);
    if !scope.should_run(&MaintenanceActivity::ConfigureNmxCluster)
        || (!scope.is_full_rack() && scope.switch_ids.is_empty())
    {
        return Ok(completed(
            "maintenance scope selects no NMX-C configuration",
        ));
    }
    let rack = match fabric_rack(state, ctx.services).await? {
        FabricRack::Waiting => {
            return Ok(StateHandlerOutcome::wait(
                "waiting for declared domain members before NMX-C configuration".into(),
            ));
        }
        FabricRack::None => return Ok(completed("domain has no member switches")),
        FabricRack::Several(racks) => {
            return Ok(error(format!(
                "ConfigureNmxCluster supports Domains whose switches are in one rack; member switches span racks [{}]",
                racks
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        FabricRack::One(rack_id) => rack_id,
    };
    let Some(component_manager) = ctx.services.component_manager.clone() else {
        return Ok(error("component manager not configured"));
    };
    let profile = rack_profile(&rack, ctx.services).await?;
    let nmx = Nmx {
        state,
        rack_id: &rack,
        profile: profile.as_ref(),
        component_manager: &component_manager,
        services: ctx.services,
    };
    match nmx_state {
        ConfigureNmxClusterState::Start => nmx.start().await,
        ConfigureNmxClusterState::WaitForSwitchCertificateJob { job_id } => {
            nmx.wait_for_certificate_job(job_id, true).await
        }
        ConfigureNmxClusterState::WaitForScaleUpFabricManagerJob { job_id } => {
            nmx.wait_for_fabric_manager_job(job_id).await
        }
        ConfigureNmxClusterState::WaitForPrimarySwitchCertificateJob { job_id } => {
            nmx.wait_for_certificate_job(job_id, false).await
        }
        retired @ (ConfigureNmxClusterState::ConfigureCertificates {}
        | ConfigureNmxClusterState::DisableScaleUpFabricState
        | ConfigureNmxClusterState::ConfigureScaleUpFabricManager
        | ConfigureNmxClusterState::WaitForFabricStatus) => Ok(error(format!(
            "domain is persisted in ConfigureNmxCluster({retired}), a sub-state this version does not run"
        ))),
    }
}

fn completed(reason: &str) -> StateHandlerOutcome<model::nvlink_domain::NvLinkDomainState> {
    tracing::info!(reason, "Skipping domain ConfigureNmxCluster");
    transition(RackMaintenanceState::Completed)
}

fn configure(
    state: ConfigureNmxClusterState,
) -> StateHandlerOutcome<model::nvlink_domain::NvLinkDomainState> {
    transition(RackMaintenanceState::ConfigureNmxCluster {
        configure_nmx_cluster: state,
    })
}

enum FabricRack {
    Waiting,
    None,
    One(RackId),
    Several(Vec<RackId>),
}

/// The rack holding every member switch of the Domain.
async fn fabric_rack(
    state: &NvLinkDomainSnapshot,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<FabricRack, StateHandlerError> {
    let Some(targets) = member_targets(state, &MaintenanceScope::default(), services).await? else {
        return Ok(FabricRack::Waiting);
    };
    let mut racks = targets
        .into_iter()
        .filter(|(_, rack)| !rack.switch_ids.is_empty())
        .map(|(rack_id, _)| rack_id)
        .collect::<Vec<_>>();
    Ok(match racks.len() {
        0 => FabricRack::None,
        1 => FabricRack::One(racks.pop().expect("one rack")),
        _ => FabricRack::Several(racks),
    })
}

async fn rack_profile(
    rack_id: &RackId,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<Option<RackProfile>, StateHandlerError> {
    let rack = db_rack::find_by(
        &services.db_pool,
        db::ObjectColumnFilter::One(db_rack::IdColumn, rack_id),
    )
    .await?
    .pop();
    Ok(rack
        .and_then(|rack| rack.rack_profile_id)
        .and_then(|profile_id| services.rack_profiles.get(profile_id.as_str()).cloned()))
}

enum EndpointError {
    Retry(StateHandlerError),
    Invalid(String),
}

/// NVOS-only certificate endpoints for the rack's switches, optionally limited
/// to one switch.
async fn certificate_endpoints(
    db_pool: &sqlx::PgPool,
    credential_manager: &dyn CredentialManager,
    rack_id: &RackId,
    target_switch_id: Option<SwitchId>,
) -> Result<Vec<SwitchCertificateEndpoint>, EndpointError> {
    let rows = db_switch::find_switch_certificate_endpoint_candidates_by_rack_id(db_pool, rack_id)
        .await
        .map_err(|e| EndpointError::Retry(StateHandlerError::from(e)))?;
    let mut endpoints = Vec::new();
    for switch_rows in rows.chunk_by(|left, right| left.switch_id == right.switch_id) {
        let Some(first) = switch_rows.first() else {
            continue;
        };
        if target_switch_id.is_some_and(|switch_id| first.switch_id != switch_id) {
            continue;
        }
        let Some(bmc_mac) = first.bmc_mac else {
            return Err(EndpointError::Invalid(format!(
                "switch {} is missing its persisted BMC MAC identity for ConfigureSwitchCertificate",
                first.switch_id
            )));
        };
        let Some((nvos_mac, nvos_ip, nvos_host_name)) = switch_rows
            .iter()
            .find_map(|row| Some((row.nvos_mac?, row.nvos_ip?, row.nvos_hostname.clone())))
        else {
            return Err(EndpointError::Invalid(format!(
                "switch {} has no usable NVOS endpoint for ConfigureSwitchCertificate",
                first.switch_id
            )));
        };
        let nvos_credentials = credential_manager
            .get_credentials(&CredentialKey::SwitchNvosAdmin {
                bmc_mac_address: bmc_mac,
            })
            .await
            .map_err(|e| {
                EndpointError::Retry(generic(format!(
                    "failed to load NVOS credentials for switch {}: {e}",
                    first.switch_id
                )))
            })?
            .ok_or_else(|| {
                EndpointError::Invalid(format!(
                    "switch {} is missing NVOS credentials for ConfigureSwitchCertificate",
                    first.switch_id
                ))
            })?;
        endpoints.push(SwitchCertificateEndpoint {
            bmc_mac,
            nvos_ip,
            nvos_mac,
            nvos_credentials,
            nvos_host_name,
        });
    }
    Ok(endpoints)
}

struct Nmx<'a> {
    state: &'a mut NvLinkDomainSnapshot,
    rack_id: &'a RackId,
    profile: Option<&'a RackProfile>,
    component_manager: &'a ComponentManager,
    services: &'a NvLinkDomainStateHandlerServices,
}

impl Nmx<'_> {
    fn profile_error(
        &self,
        purpose: &str,
    ) -> StateHandlerOutcome<model::nvlink_domain::NvLinkDomainState> {
        error(format!(
            "rack {} profile is missing or unknown; cannot {purpose}",
            self.rack_id
        ))
    }

    /// Validates prerequisites and submits switch certificates. Failures before
    /// dispatch retry; other submission errors fail the Domain because no job
    /// proves whether the backend accepted the batch.
    async fn start(self) -> Outcome {
        let endpoints = match certificate_endpoints(
            &self.services.db_pool,
            self.services.credential_manager.as_ref(),
            self.rack_id,
            None,
        )
        .await
        {
            Ok(endpoints) => endpoints,
            Err(EndpointError::Retry(e)) => return Err(e),
            Err(EndpointError::Invalid(cause)) => return Ok(error(cause)),
        };
        if endpoints.is_empty() {
            return Ok(completed("rack has no switches in inventory"));
        }
        let Some(profile) = self.profile else {
            return Ok(self.profile_error("configure switch certificates"));
        };
        if profile.rack_hardware_topology.is_none() {
            return Ok(error(format!(
                "rack {} profile does not define rack_hardware_topology",
                self.rack_id
            )));
        }
        let mut services = switch_mtls_services_as_i32(&[SwitchMtlsService::NvueApi]);
        if self
            .services
            .switch_mtls_services
            .contains(&SwitchMtlsService::ScaleUpFabricTelemetryInterface)
        {
            services.extend(switch_mtls_services_as_i32(&[
                SwitchMtlsService::ScaleUpFabricTelemetryInterface,
            ]));
        }
        match self
            .component_manager
            .batch_configure_switch_certificate(&endpoints, None, Some(&services))
            .await
        {
            Ok(job_id) => Ok(configure(
                ConfigureNmxClusterState::WaitForSwitchCertificateJob { job_id },
            )),
            Err(ComponentManagerError::RejectedBeforeDispatch(e)) => Err(generic(format!(
                "unable to prepare rack switch certificate configuration: {e}"
            ))),
            Err(ComponentManagerError::SwitchCertificateSubmission { summary, failure }) => {
                Ok(error(format!(
                    "switch certificate submission failed: {summary}; RMS job ID: {}",
                    failure.job_id.as_deref().unwrap_or("unavailable")
                )))
            }
            Err(e) => Ok(error(format!(
                "Unable to submit rack switch certificate configuration: {e}"
            ))),
        }
    }

    /// Polls a certificate batch. The first batch continues to fabric manager
    /// configuration; the primary telemetry batch completes the activity.
    async fn wait_for_certificate_job(self, job_id: &str, submit_fabric_manager: bool) -> Outcome {
        let status = match self
            .component_manager
            .get_configure_switch_certificate_job_status(job_id)
            .await
        {
            Ok(status) => status,
            Err(e @ ComponentManagerError::NotFound(_)) => return Ok(error(e.to_string())),
            Err(e) => {
                return Ok(StateHandlerOutcome::wait(format!(
                    "Unable to poll switch certificate job {job_id}: {e}"
                )));
            }
        };
        match status.state {
            ConfigureSwitchCertificateState::Started
            | ConfigureSwitchCertificateState::InProgress => Ok(StateHandlerOutcome::wait(
                format!("Switch certificate job {job_id} is {}", status.state),
            )),
            ConfigureSwitchCertificateState::Completed if submit_fabric_manager => {
                self.configure_fabric_manager().await
            }
            ConfigureSwitchCertificateState::Completed => {
                Ok(transition(RackMaintenanceState::Completed))
            }
            ConfigureSwitchCertificateState::Failed => Ok(error(status.error.map_or_else(
                || format!("Switch certificate job {job_id} failed"),
                |e| format!("Switch certificate job {job_id} failed: {e}"),
            ))),
        }
    }

    /// Loads every rack switch; the backend contract requires the complete fabric.
    async fn fabric_inventory(
        &self,
        operation: &str,
    ) -> Result<RackSwitchFirmwareInventory, StateHandlerError> {
        let inventory = load_rack_switch_firmware_inventory(
            &self.services.db_pool,
            self.services.credential_manager.as_ref(),
            self.rack_id,
        )
        .await
        .map_err(|e| {
            generic(format!(
                "failed to load rack switch firmware inventory for {operation}: {e}"
            ))
        })?;
        let resolved = inventory
            .switches
            .iter()
            .map(|switch| switch.node_id.as_str())
            .collect::<std::collections::HashSet<_>>();
        let missing = inventory
            .switch_ids
            .iter()
            .map(ToString::to_string)
            .filter(|id| !resolved.contains(id.as_str()))
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(generic(format!(
                "failed to load complete rack switch inventory for {operation}: missing endpoint info for switches: {}",
                missing.join(", ")
            )));
        }
        Ok(inventory)
    }

    /// Submits the complete rack fabric to the idempotent backend API.
    async fn configure_fabric_manager(self) -> Outcome {
        let inventory = self
            .fabric_inventory("ConfigureScaleUpFabricManager")
            .await?;
        if inventory.switches.is_empty() {
            return Ok(completed("rack has no switches in inventory"));
        }
        if let Err(cause) = validate_switch_inventory_for_nmx_cluster(&inventory.switches) {
            return Ok(error(cause));
        }
        let Some(profile) = self.profile else {
            return Ok(self.profile_error("resolve rack_hardware_topology"));
        };
        let Some(topology) = profile.rack_hardware_topology else {
            return Ok(error(format!(
                "rack {} profile does not define rack_hardware_topology",
                self.rack_id
            )));
        };
        let endpoints = match inventory
            .switches
            .iter()
            .map(switch_endpoint_from_firmware_device)
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(endpoints) => endpoints,
            Err(cause) => return Ok(error(cause)),
        };
        tracing::info!(
            domain_id = %self.state.domain.id,
            rack_id = %self.rack_id,
            topology_type = %topology,
            switch_count = inventory.switches.len(),
            "Submitting domain NMX cluster configuration"
        );
        match self
            .component_manager
            .configure_scale_up_fabric_manager(&endpoints, topology)
            .await
        {
            Ok(job_id) => Ok(configure(
                ConfigureNmxClusterState::WaitForScaleUpFabricManagerJob { job_id },
            )),
            Err(e @ ComponentManagerError::Unsupported(_)) => Ok(error(e.to_string())),
            // The desired-state call is idempotent, so retry any other failure.
            Err(e) => Ok(StateHandlerOutcome::wait(format!(
                "Unable to submit RMS v2 NMX cluster configuration: {e}"
            ))),
        }
    }

    async fn wait_for_fabric_manager_job(self, job_id: &str) -> Outcome {
        let job = match self
            .component_manager
            .get_scale_up_fabric_manager_job_status(job_id)
            .await
        {
            Ok(job) => job,
            Err(e @ ComponentManagerError::Unsupported(_)) => return Ok(error(e.to_string())),
            Err(e) => {
                return Ok(StateHandlerOutcome::wait(format!(
                    "Unable to poll ConfigureScaleUpFabricManager job {job_id}: {e}"
                )));
            }
        };
        match job {
            // A lost job is resubmitted through the idempotent desired-state call.
            None => self.configure_fabric_manager().await,
            Some(ScaleUpFabricManagerJobStatus::Pending { description }) => {
                Ok(StateHandlerOutcome::wait(format!(
                    "ConfigureScaleUpFabricManager job {job_id} is {description}"
                )))
            }
            Some(ScaleUpFabricManagerJobStatus::Completed) => self.verify_fabric_manager().await,
            Some(ScaleUpFabricManagerJobStatus::Failed { error: e }) => Ok(error(e.map_or_else(
                || format!("ConfigureScaleUpFabricManager job {job_id} failed"),
                |e| format!("ConfigureScaleUpFabricManager job {job_id} failed: {e}"),
            ))),
            Some(ScaleUpFabricManagerJobStatus::Unknown { execution_state }) => Ok(error(format!(
                "ConfigureScaleUpFabricManager job {job_id} returned invalid execution state {execution_state}"
            ))),
        }
    }

    /// Persists the backend-selected primary and per-switch Fabric Manager
    /// status together, then binds telemetry to the primary when configured.
    async fn verify_fabric_manager(self) -> Outcome {
        let inventory = self.fabric_inventory("GetScaleUpFabricStatusV2").await?;
        if inventory.switches.is_empty() {
            return Ok(completed("rack has no switches in inventory"));
        }
        if let Err(cause) = validate_switch_inventory_for_nmx_cluster(&inventory.switches) {
            return Ok(error(cause));
        }
        if self.profile.is_none() {
            return Ok(self.profile_error("verify RMS ScaleUp Fabric status"));
        }
        let endpoints = match inventory
            .switches
            .iter()
            .map(switch_endpoint_from_firmware_device)
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(endpoints) => endpoints,
            Err(cause) => return Ok(error(cause)),
        };
        let response = match self
            .component_manager
            .get_scale_up_fabric_status(&endpoints)
            .await
        {
            Ok(response) => response,
            Err(e @ ComponentManagerError::Unsupported(_)) => return Ok(error(e.to_string())),
            Err(e) => {
                return Ok(StateHandlerOutcome::wait(format!(
                    "Unable to verify RMS v2 primary switch: {e}"
                )));
            }
        };
        let primary = match observed_primary_switch(&inventory.switches, &response) {
            Ok(primary) => primary,
            Err(cause) => return Ok(StateHandlerOutcome::wait(cause)),
        };
        let statuses = match self
            .component_manager
            .batch_get_scale_up_fabric_service_status(&endpoints)
            .await
        {
            Ok(statuses) => statuses,
            Err(e @ ComponentManagerError::Unsupported(_)) => return Ok(error(e.to_string())),
            Err(e) => return Ok(StateHandlerOutcome::wait(e.to_string())),
        };

        let mut txn = self.services.db_pool.txn_begin().await?;
        db::nvlink_domain::lifecycle::lock_snapshot(&mut txn, self.state)
            .await?
            .check_applied()?;
        if let Err(cause) =
            persist_fabric_manager_statuses(&mut txn, self.rack_id, &inventory.switches, &statuses)
                .await
        {
            return Ok(error(cause));
        }
        if let Err(cause) =
            persist_primary_switch(&mut txn, self.rack_id, &primary.to_string()).await
        {
            return Ok(error(cause));
        }
        if !effective_switch_mtls_services(&self.services.switch_mtls_services)
            .contains(&SwitchMtlsService::ScaleUpFabricTelemetry)
        {
            return Ok(transition(RackMaintenanceState::Completed).with_txn(txn));
        }
        txn.commit().await?;
        self.bind_primary_telemetry(primary).await
    }

    async fn bind_primary_telemetry(self, primary: SwitchId) -> Outcome {
        let endpoints = match certificate_endpoints(
            &self.services.db_pool,
            self.services.credential_manager.as_ref(),
            self.rack_id,
            Some(primary),
        )
        .await
        {
            Ok(endpoints) => endpoints,
            Err(EndpointError::Retry(e)) => return Err(e),
            Err(EndpointError::Invalid(cause)) => return Ok(error(cause)),
        };
        let Some(endpoint) = endpoints.into_iter().next() else {
            return Ok(error(format!(
                "RMS-selected primary switch {primary} has no certificate endpoint"
            )));
        };
        let services = switch_mtls_services_as_i32(&[SwitchMtlsService::ScaleUpFabricTelemetry]);
        match self
            .component_manager
            .batch_configure_switch_certificate(&[endpoint], None, Some(&services))
            .await
        {
            Ok(job_id) => Ok(configure(
                ConfigureNmxClusterState::WaitForPrimarySwitchCertificateJob { job_id },
            )),
            Err(ComponentManagerError::RejectedBeforeDispatch(e)) => Err(generic(format!(
                "unable to prepare primary switch certificate configuration: {e}"
            ))),
            Err(ComponentManagerError::SwitchCertificateSubmission { summary, failure }) => {
                Ok(error(format!(
                    "switch certificate submission failed: {summary}; RMS job ID: {}",
                    failure.job_id.as_deref().unwrap_or("unavailable")
                )))
            }
            Err(e) => Ok(error(format!(
                "Unable to submit primary switch certificate configuration: {e}"
            ))),
        }
    }
}
