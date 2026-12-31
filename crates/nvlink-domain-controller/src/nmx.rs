/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! NMX-C cluster configuration for a Domain.
//!
//! A switch-scoped request still configures the entire declared fabric.

use carbide_rack::firmware_update::load_switch_firmware_inventory;
use carbide_secrets::credentials::{CredentialKey, CredentialManager};
use carbide_uuid::switch::SwitchId;
use component_manager::component_manager::ComponentManager;
use component_manager::config::{
    SwitchMtlsService, effective_switch_mtls_services, switch_mtls_services_as_i32,
};
use component_manager::error::ComponentManagerError;
use component_manager::nv_switch_manager::{
    ScaleUpFabricManagerJobStatus, SwitchCertificateEndpoint,
};
use db::{TransactionVending as _, switch as db_switch};
use model::component_manager::ConfigureSwitchCertificateState;
use model::nvlink_domain::NvLinkDomainSnapshot;
use model::rack::{
    ConfigureNmxClusterState, FirmwareUpgradeDeviceInfo, MaintenanceActivity, RackMaintenanceState,
};
use model::rack_type::RackProfile;
use state_controller::CheckApplied;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::fabric_manager::{
    fabric_switch_ids, observed_primary_switch, persist_fabric_manager_statuses,
    switch_endpoint_from_firmware_device, validate_switch_inventory_for_nmx_cluster,
};
use crate::firmware::{Outcome, domain_profile, error, generic, transition};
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
    let Some(switch_ids) = fabric_switch_ids(state, ctx.services).await? else {
        return Ok(StateHandlerOutcome::wait(
            "waiting for declared domain members before NMX-C configuration".into(),
        ));
    };
    if switch_ids.is_empty() {
        return Ok(completed("domain has no member switches"));
    }
    let Some(component_manager) = ctx.services.component_manager.clone() else {
        return Ok(error("component manager not configured"));
    };
    let profile = domain_profile(&state.domain, ctx.services).await?;
    let nmx = Nmx {
        state,
        switch_ids: &switch_ids,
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

enum EndpointError {
    Retry(StateHandlerError),
    Invalid(String),
}

/// Resolve the entire batch before sending any certificate request.
async fn certificate_endpoints(
    db_pool: &sqlx::PgPool,
    credential_manager: &dyn CredentialManager,
    switch_ids: &[SwitchId],
) -> Result<Vec<SwitchCertificateEndpoint>, EndpointError> {
    let rows = db_switch::find_switch_certificate_endpoint_candidates_by_ids(db_pool, switch_ids)
        .await
        .map_err(|e| EndpointError::Retry(StateHandlerError::from(e)))?;
    if rows.len() != switch_ids.len() {
        return Err(EndpointError::Retry(generic(
            "switch membership changed while loading certificate endpoints",
        )));
    }
    let mut endpoints = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(bmc_mac) = row.bmc_mac else {
            return Err(EndpointError::Invalid(format!(
                "switch {} is missing its persisted BMC MAC identity for ConfigureSwitchCertificate",
                row.switch_id
            )));
        };
        let (Some(nvos_mac), Some(nvos_ip)) = (row.nvos_mac, row.nvos_ip) else {
            return Err(EndpointError::Invalid(format!(
                "switch {} has no usable NVOS endpoint for ConfigureSwitchCertificate",
                row.switch_id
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
                    row.switch_id
                )))
            })?
            .ok_or_else(|| {
                EndpointError::Invalid(format!(
                    "switch {} is missing NVOS credentials for ConfigureSwitchCertificate",
                    row.switch_id
                ))
            })?;
        endpoints.push(SwitchCertificateEndpoint {
            bmc_mac,
            nvos_ip,
            nvos_mac,
            nvos_credentials,
            nvos_host_name: row.nvos_hostname,
        });
    }
    Ok(endpoints)
}

struct Nmx<'a> {
    state: &'a mut NvLinkDomainSnapshot,
    switch_ids: &'a [SwitchId],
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
            "domain rack profile is missing or unknown; cannot {purpose} on domain {}",
            self.state.domain.id
        ))
    }

    /// Validates prerequisites and submits switch certificates. Failures before
    /// dispatch retry; other submission errors fail the Domain because no job
    /// proves whether the backend accepted the batch.
    async fn start(self) -> Outcome {
        let endpoints = match certificate_endpoints(
            &self.services.db_pool,
            self.services.credential_manager.as_ref(),
            self.switch_ids,
        )
        .await
        {
            Ok(endpoints) => endpoints,
            Err(EndpointError::Retry(e)) => return Err(e),
            Err(EndpointError::Invalid(cause)) => return Ok(error(cause)),
        };
        let Some(profile) = self.profile else {
            return Ok(self.profile_error("configure switch certificates"));
        };
        if profile.rack_hardware_topology.is_none() {
            return Ok(error(format!(
                "domain {} rack profile does not define rack_hardware_topology",
                self.state.domain.id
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
                "unable to prepare domain switch certificate configuration: {e}"
            ))),
            Err(ComponentManagerError::SwitchCertificateSubmission { summary, failure }) => {
                Ok(error(format!(
                    "switch certificate submission failed: {summary}; RMS job ID: {}",
                    failure.job_id.as_deref().unwrap_or("unavailable")
                )))
            }
            Err(e) => Ok(error(format!(
                "Unable to submit domain switch certificate configuration: {e}"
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

    /// Loads every domain switch; the backend contract requires the complete fabric.
    async fn fabric_inventory(
        &self,
        operation: &str,
    ) -> Result<Vec<FirmwareUpgradeDeviceInfo>, StateHandlerError> {
        let inventory = load_switch_firmware_inventory(
            &self.services.db_pool,
            self.services.credential_manager.as_ref(),
            self.switch_ids,
        )
        .await
        .map_err(|e| {
            generic(format!(
                "failed to load domain switch firmware inventory for {operation}: {e}"
            ))
        })?;
        let resolved = inventory
            .iter()
            .map(|switch| switch.node_id.as_str())
            .collect::<std::collections::HashSet<_>>();
        let missing = self
            .switch_ids
            .iter()
            .map(ToString::to_string)
            .filter(|id| !resolved.contains(id.as_str()))
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(generic(format!(
                "failed to load complete domain switch inventory for {operation}: missing endpoint info for switches: {}",
                missing.join(", ")
            )));
        }
        Ok(inventory)
    }

    /// Submits the complete Domain fabric to the idempotent backend API.
    async fn configure_fabric_manager(self) -> Outcome {
        let inventory = self
            .fabric_inventory("ConfigureScaleUpFabricManager")
            .await?;
        if let Err(cause) = validate_switch_inventory_for_nmx_cluster(&inventory) {
            return Ok(error(cause));
        }
        let Some(profile) = self.profile else {
            return Ok(self.profile_error("resolve rack_hardware_topology"));
        };
        let Some(topology) = profile.rack_hardware_topology else {
            return Ok(error(format!(
                "domain {} rack profile does not define rack_hardware_topology",
                self.state.domain.id
            )));
        };
        let endpoints = match inventory
            .iter()
            .map(switch_endpoint_from_firmware_device)
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(endpoints) => endpoints,
            Err(cause) => return Ok(error(cause)),
        };
        tracing::info!(
            domain_id = %self.state.domain.id,
            topology_type = %topology,
            switch_count = inventory.len(),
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
        if let Err(cause) = validate_switch_inventory_for_nmx_cluster(&inventory) {
            return Ok(error(cause));
        }
        if self.profile.is_none() {
            return Ok(self.profile_error("verify RMS ScaleUp Fabric status"));
        }
        let endpoints = match inventory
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
        let primary = match observed_primary_switch(&inventory, &response) {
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
        db::nvlink_domain::lifecycle::lock_controller_state(&mut txn, self.state)
            .await?
            .check_applied()?;
        if let Err(cause) = persist_fabric_manager_statuses(&mut txn, &inventory, &statuses).await {
            return Ok(error(cause));
        }
        let updated =
            db_switch::set_primary_switch_for_members(&mut txn, self.switch_ids, primary).await?;
        if usize::try_from(updated) != Ok(self.switch_ids.len()) {
            return Err(generic(
                "switch membership changed while persisting the fabric primary",
            ));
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
            &[primary],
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
