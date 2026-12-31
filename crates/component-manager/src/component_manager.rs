// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bmc_runtime::DriverConnector;
use carbide_rack::firmware_object::rack_maintenance_access_token_key;
use carbide_redfish::libredfish::RedfishClientPool;
use carbide_secrets::credentials::{CredentialManager, Credentials};
use carbide_uuid::machine::HostMachineId;
use carbide_uuid::nvlink::NvLinkDomainId;
use carbide_uuid::rack::RackId;
use carbide_uuid::switch::SwitchId;
use db::{TransactionVending, WithTransaction};
use librms::RmsApi;
use model::machine::{HostMachine, MachineMaintenanceOperation};
use model::nvlink_domain::{NvLinkDomainSnapshot, NvLinkDomainState};
use model::rack::{MaintenanceActivity, MaintenanceScope};
use model::rack_type::{RackHardwareTopology, RackProfileConfig};
use model::switch::SwitchMaintenanceOperation;
use sqlx::PgPool;

use crate::compute_tray_manager::{Backend as ComputeBackend, ComputeTrayManager};
use crate::config::ComponentManagerConfig;
use crate::core_component_manager::CoreComponentManager;
use crate::error::ComponentManagerError;
use crate::nv_switch_manager::{
    Backend as NvSwitchBackend, ConfigureSwitchCertificateJobStatus, NvSwitchManager,
    ScaleUpFabricManagerJobStatus, ScaleUpFabricServiceStatuses, ScaleUpFabricStatus,
    SwitchCertificateEndpoint, SwitchEndpoint, SwitchFactoryResetJobStatus,
    SwitchFactoryResetState, SwitchMtlsDisableJobStatus, SwitchPasswordRotationState,
};
use crate::power_shelf_manager::{Backend as PowerShelfBackend, PowerShelfManager};
use crate::rms::{RmsSwitchSystemImageStatusApi, validate_rms_backend_rack_profiles};

/// Holds the configured backend implementations for each component type.
#[derive(Debug, Clone)]
pub struct ComponentManager {
    // The HAL configured for nv-switch power and f/w control
    pub nv_switch: Arc<dyn NvSwitchManager>,
    // The HAL configured for powershelf power and f/w control
    pub power_shelf: Arc<dyn PowerShelfManager>,
    // The HAL configured for compute power and f/w control
    pub compute_tray: Arc<dyn ComputeTrayManager>,
    // if true, the component management interface will route through the state controller for switch power and f/w control.
    // the expectation is that the state controller will then call the configured HAL for switches (RMS or NSM)
    // if false, the component management interface will directly dispatch to the configured HAL for switches, bypassing the state controller
    pub nv_switch_use_state_controller: bool,
    // if true, the component management interface will route through the state controller for powershelf power and f/w control.
    // the expectation is that the state controller will then call the configured HAL for powershelves (RMS or PSM)
    // if false, the component management interface will directly dispatch to the configured HAL for powershelves, bypassing the state controller
    pub power_shelf_use_state_controller: bool,
    // if true, the component management interface will route through the state controller for compute tray power and f/w control.
    // the expectation is that the state controller will then call the configured HAL for compute tray
    // if false, the component management interface will directly dispatch to the configured HAL for compute trays, bypassing the state controller
    pub compute_tray_use_state_controller: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchMaintenanceRequestResult {
    pub switch_id: SwitchId,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineMaintenanceRequestResult {
    pub machine_id: HostMachineId,
    pub error: Option<String>,
}

/// Which rack states a maintenance caller is willing to schedule from.
///
/// Automatic maintenance uses [`RequireReady`](Self::RequireReady), while the
/// operator-facing API retains its existing ability to recover racks in
/// `Error` via [`AllowErrorRecovery`](Self::AllowErrorRecovery).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RackMaintenanceEligibility {
    RequireReady,
    AllowErrorRecovery,
}

/// The complete, non-error result of attempting to schedule rack maintenance.
///
/// Keeping contention and eligibility as outcomes (rather than string errors)
/// lets periodic callers retry without marking certificate rotation failed,
/// while operator-facing callers can map the same result to their public API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RackMaintenanceRequestOutcome {
    /// This call persisted the requested scope.
    Scheduled,
    /// The exact same scope is already pending. This is an idempotent retry.
    AlreadyPending,
    /// A different maintenance request is pending and was left untouched.
    Busy,
    /// No request is pending, but the Domain's current state is not eligible.
    Deferred { state: NvLinkDomainState },
}

/// Credential to persist if this call wins the rack-maintenance scheduling
/// race. It is written after the scheduling transaction commits, so no
/// database lock is held during the external credential-store operation. The
/// Domain does not start the request until the tokens are stored.
pub struct RackMaintenanceAccessToken<'a> {
    pub credential_manager: &'a dyn CredentialManager,
    pub token: String,
}

/// Atomically request maintenance of the NVLink Domain containing a rack.
///
/// Maintenance runs in the Domain state controller. A rack outside any Domain,
/// or shared by several Domains, cannot be maintained through this path. The
/// Domain row is locked before inspecting its state and existing request, and
/// remains locked through the config write. Exact retries are idempotent;
/// unrelated pending work is never overwritten. Existing work is checked
/// before state eligibility so a retry can still observe `AlreadyPending`
/// after the Domain controller has started.
///
/// This is a free function because the API supports rack maintenance even when
/// no `ComponentManager` backend is configured.
pub async fn request_rack_maintenance_via_state_controller(
    transactions: &(impl TransactionVending + Sync),
    rack_id: &RackId,
    scope: MaintenanceScope,
    eligibility: RackMaintenanceEligibility,
    maintenance_access_token: Option<RackMaintenanceAccessToken<'_>>,
) -> Result<RackMaintenanceRequestOutcome, ComponentManagerError> {
    request_racks_maintenance_via_state_controller(
        transactions,
        std::slice::from_ref(rack_id),
        scope,
        eligibility,
        maintenance_access_token,
    )
    .await
}

/// Atomically request maintenance of the one NVLink Domain containing every
/// rack in `rack_ids`, as a single request covering devices across those
/// racks.
///
/// Racks in different Domains are rejected, so a request never partially
/// succeeds. Otherwise this behaves as
/// [`request_rack_maintenance_via_state_controller`].
pub async fn request_racks_maintenance_via_state_controller(
    transactions: &(impl TransactionVending + Sync),
    rack_ids: &[RackId],
    scope: MaintenanceScope,
    eligibility: RackMaintenanceEligibility,
    maintenance_access_token: Option<RackMaintenanceAccessToken<'_>>,
) -> Result<RackMaintenanceRequestOutcome, ComponentManagerError> {
    let mut requested_rack_ids = rack_ids.to_vec();
    requested_rack_ids.sort();
    requested_rack_ids.dedup();
    if requested_rack_ids.is_empty() {
        return Err(ComponentManagerError::InvalidArgument(
            "maintenance requires at least one rack".into(),
        ));
    }
    let stores_token = maintenance_access_token.is_some();

    let result = transactions
        .with_txn(|txn| {
            Box::pin(async move {
                let domain_id = nvlink_domain_for_racks(txn.as_mut(), &requested_rack_ids).await?;
                let mut domain = lock_nvlink_domain(txn.as_mut(), &domain_id).await?;
                // Deletion can commit between the lookup and the lock.
                if domain.deleted.is_some() {
                    return Err(ComponentManagerError::RejectedBeforeDispatch(format!(
                        "NVLink Domain {domain_id} is being deleted"
                    )));
                }

                if let Some(existing_scope) = domain.config.maintenance_requested.as_ref() {
                    if !existing_scope.same_request(&scope) {
                        return Ok((RackMaintenanceRequestOutcome::Busy, None));
                    }
                    // An exact retry stores tokens an earlier attempt did not.
                    // `same_request` ignores the token, so if attempts overlap,
                    // the last write wins and a job may use either operator
                    // token for this same request.
                    let accepted = if stores_token && domain.config.maintenance_credentials_pending
                    {
                        let member_racks = domain_member_racks(txn.as_mut(), &domain).await?;
                        Some((domain_id, existing_scope.clone(), member_racks))
                    } else {
                        None
                    };
                    return Ok((RackMaintenanceRequestOutcome::AlreadyPending, accepted));
                }

                let state = domain.controller_state.value.clone();
                let eligible = match eligibility {
                    RackMaintenanceEligibility::RequireReady => state == NvLinkDomainState::Ready,
                    RackMaintenanceEligibility::AllowErrorRecovery => {
                        matches!(
                            &state,
                            NvLinkDomainState::Ready | NvLinkDomainState::Error { .. }
                        )
                    }
                };
                if !eligible {
                    return Ok((RackMaintenanceRequestOutcome::Deferred { state }, None));
                }
                // Checked at submission only: a Domain declared afterward on one of
                // these racks is not excluded while this request runs.
                let member_racks = domain_member_racks(txn.as_mut(), &domain).await?;
                reject_shared_member_racks(txn.as_mut(), &domain_id, &member_racks).await?;

                let reset_firmware_upgrade_jobs =
                    scope.should_run(&MaintenanceActivity::FirmwareUpgrade {
                        firmware_version: None,
                        components: vec![],
                        force_update: false,
                    });
                let reset_nvos_jobs = (scope.is_full_rack() || !scope.switch_ids.is_empty())
                    && (reset_firmware_upgrade_jobs
                        || scope.should_run(&MaintenanceActivity::NvosUpdate {
                            config_json: String::new(),
                        }));
                let mut accepted_scope = scope;
                accepted_scope.requested_at = Some(chrono::Utc::now());
                accepted_scope.requested_rack_ids = requested_rack_ids;
                domain.config.maintenance_requested = Some(accepted_scope.clone());
                domain.config.maintenance_credentials_pending = stores_token;
                db::nvlink_domain::lifecycle::request_config(
                    txn.as_mut(),
                    &domain_id,
                    domain.config.version,
                    &domain.config,
                )
                .await
                .map_err(internal)?;

                // Earlier jobs must not be reported as this request's progress.
                if reset_firmware_upgrade_jobs {
                    db::nvlink_domain::lifecycle::update_firmware_upgrade_jobs(
                        txn.as_mut(),
                        &domain_id,
                        &Default::default(),
                    )
                    .await
                    .map_err(internal)?;
                }
                if reset_nvos_jobs {
                    db::nvlink_domain::lifecycle::update_nvos_update_jobs(
                        txn.as_mut(),
                        &domain_id,
                        &Default::default(),
                    )
                    .await
                    .map_err(internal)?;
                }

                Ok((
                    RackMaintenanceRequestOutcome::Scheduled,
                    Some((domain_id, accepted_scope, member_racks)),
                ))
            })
        })
        .await;

    let (outcome, accepted) = match result {
        Ok(Ok(accepted)) => accepted,
        Ok(Err(error)) => return Err(error),
        Err(error) => return Err(ComponentManagerError::Internal(error.to_string())),
    };

    if let Some((domain_id, accepted_scope, member_racks)) = accepted.as_ref()
        && let Some(RackMaintenanceAccessToken {
            credential_manager,
            token,
        }) = maintenance_access_token
    {
        // The Domain submits one backend job per member rack, each with the
        // token stored under that rack's key.
        for member_rack_id in member_racks {
            let Err(error) = credential_manager
                .set_credentials(
                    &rack_maintenance_access_token_key(member_rack_id),
                    &Credentials::UsernamePassword {
                        username: "access_token".into(),
                        password: token.clone(),
                    },
                )
                .await
            else {
                continue;
            };
            let recovery = recover_domain_maintenance_after_credential_failure(
                transactions,
                domain_id,
                accepted_scope,
            )
            .await;
            return Err(ComponentManagerError::Internal(match recovery {
                Ok(recovery) => format!(
                    "failed to store rack maintenance access token: {error}; recovery: {recovery:?}"
                ),
                Err(recovery_error) => format!(
                    "failed to store rack maintenance access token: {error}; failed to recover maintenance request: {recovery_error}"
                ),
            }));
        }
        if release_stored_credentials(transactions, domain_id, accepted_scope).await? {
            for member_rack_id in member_racks {
                if let Err(error) = credential_manager
                    .delete_credentials(&rack_maintenance_access_token_key(member_rack_id))
                    .await
                {
                    tracing::warn!(
                        %domain_id,
                        rack_id = %member_rack_id,
                        %error,
                        "Failed to delete an access token stored for a deleted NVLink Domain",
                    );
                }
            }
        }
    }

    Ok(outcome)
}

/// Racks the Domain declares positions in; each needs its own access token.
async fn domain_member_racks(
    txn: &mut sqlx::PgConnection,
    domain: &NvLinkDomainSnapshot,
) -> Result<Vec<RackId>, ComponentManagerError> {
    db::nvlink_domain::members::declared_rack_ids(txn, &domain.domain)
        .await
        .map_err(internal)
}

/// Rejects maintenance of a Domain when another Domain also declares one of
/// its racks: both would maintain that rack and share its access-token key.
async fn reject_shared_member_racks(
    txn: &mut sqlx::PgConnection,
    domain_id: &NvLinkDomainId,
    member_racks: &[RackId],
) -> Result<(), ComponentManagerError> {
    let owners = db::nvlink_domain::members::domain_ids_by_rack(txn)
        .await
        .map_err(internal)?;
    let shared = member_racks
        .iter()
        .filter(|rack_id| {
            owners
                .get(*rack_id)
                .is_some_and(|ids| ids.iter().any(|id| id != domain_id))
        })
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if shared.is_empty() {
        return Ok(());
    }
    Err(ComponentManagerError::RejectedBeforeDispatch(format!(
        "NVLink Domain {domain_id} shares racks [{}] with other NVLink Domains; rack maintenance supports a rack in one Domain",
        shared.join(", ")
    )))
}

/// Lets the Domain start `scope` now that its access tokens are stored. A
/// request that changed or ended meanwhile is left alone. Returns whether the
/// Domain was deleted meanwhile, so its cleanup may have run before the
/// tokens were written.
async fn release_stored_credentials(
    transactions: &(impl TransactionVending + Sync),
    domain_id: &NvLinkDomainId,
    scope: &MaintenanceScope,
) -> Result<bool, ComponentManagerError> {
    let scope = scope.clone();
    transactions
        .with_txn(|txn| {
            Box::pin(async move {
                let mut domain = match lock_nvlink_domain(txn.as_mut(), domain_id).await {
                    Ok(domain) => domain,
                    Err(ComponentManagerError::NotFound(_)) => return Ok(true),
                    Err(error) => return Err(error),
                };
                if domain.deleted.is_some() {
                    return Ok(true);
                }
                if !domain.config.maintenance_credentials_pending
                    || domain.config.maintenance_requested.as_ref() != Some(&scope)
                {
                    return Ok(false);
                }
                domain.config.maintenance_credentials_pending = false;
                db::nvlink_domain::lifecycle::request_config(
                    txn.as_mut(),
                    domain_id,
                    domain.config.version,
                    &domain.config,
                )
                .await
                .map_err(internal)?;
                Ok(false)
            })
        })
        .await
        .map_err(|error| ComponentManagerError::Internal(error.to_string()))?
}

fn internal(error: impl std::fmt::Display) -> ComponentManagerError {
    ComponentManagerError::Internal(error.to_string())
}

/// The single NVLink Domain that declares positions in `rack_id`, which owns
/// the rack's maintenance.
pub async fn nvlink_domain_for_rack(
    txn: &mut sqlx::PgConnection,
    rack_id: &RackId,
) -> Result<NvLinkDomainId, ComponentManagerError> {
    // Holding the rack row keeps it from being deleted while maintenance is requested.
    if !db::rack::lock_for_update(&mut *txn, rack_id)
        .await
        .map_err(internal)?
    {
        return Err(ComponentManagerError::NotFound(format!(
            "rack {rack_id} not found"
        )));
    }
    let domain_ids = db::nvlink_domain::members::domain_ids_for_rack(txn, rack_id)
        .await
        .map_err(internal)?;
    match domain_ids.as_slice() {
        [domain_id] => Ok(domain_id.clone()),
        [] => Err(ComponentManagerError::RejectedBeforeDispatch(format!(
            "rack {rack_id} is not in an NVLink Domain; maintain its trays individually"
        ))),
        _ => Err(ComponentManagerError::RejectedBeforeDispatch(format!(
            "rack {rack_id} is shared by NVLink Domains [{}]; rack maintenance supports a rack in one Domain",
            domain_ids
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// The single NVLink Domain that owns every rack in `rack_ids`. Racks are
/// locked in the given order, so callers pass them sorted.
async fn nvlink_domain_for_racks(
    txn: &mut sqlx::PgConnection,
    rack_ids: &[RackId],
) -> Result<NvLinkDomainId, ComponentManagerError> {
    let mut domains: Vec<(NvLinkDomainId, Vec<&RackId>)> = Vec::new();
    for rack_id in rack_ids {
        let domain_id = nvlink_domain_for_rack(txn, rack_id).await?;
        match domains.iter_mut().find(|(id, _)| *id == domain_id) {
            Some((_, racks)) => racks.push(rack_id),
            None => domains.push((domain_id, vec![rack_id])),
        }
    }
    match <[_; 1]>::try_from(domains) {
        Ok([(domain_id, _)]) => Ok(domain_id),
        Err(domains) => Err(ComponentManagerError::RejectedBeforeDispatch(format!(
            "racks belong to different NVLink Domains ({}); request maintenance of one Domain at a time",
            domains
                .iter()
                .map(|(domain_id, racks)| format!(
                    "{domain_id}: [{}]",
                    racks
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
                .collect::<Vec<_>>()
                .join("; ")
        ))),
    }
}

/// Locks an NVLink Domain row and loads its snapshot.
pub async fn lock_nvlink_domain(
    txn: &mut sqlx::PgConnection,
    domain_id: &NvLinkDomainId,
) -> Result<NvLinkDomainSnapshot, ComponentManagerError> {
    let not_found =
        || ComponentManagerError::NotFound(format!("NVLink Domain {domain_id} not found"));
    if !db::nvlink_domain::lifecycle::lock_for_update(txn, domain_id)
        .await
        .map_err(internal)?
    {
        return Err(not_found());
    }
    db::nvlink_domain::lifecycle::find_snapshot(txn, domain_id)
        .await
        .map_err(internal)?
        .ok_or_else(not_found)
}

#[derive(Debug)]
enum DomainMaintenanceCredentialRecovery {
    Cleared,
    RequestChanged,
    /// Another attempt already stored every token and released the request.
    CredentialsStored,
    ExecutionStarted,
    DomainNotFound,
}

async fn recover_domain_maintenance_after_credential_failure(
    transactions: &(impl TransactionVending + Sync),
    domain_id: &NvLinkDomainId,
    scheduled_scope: &MaintenanceScope,
) -> Result<DomainMaintenanceCredentialRecovery, ComponentManagerError> {
    let scheduled_scope = scheduled_scope.clone();
    let result = transactions
        .with_txn(|txn| {
            Box::pin(async move {
                let mut domain = match lock_nvlink_domain(txn.as_mut(), domain_id).await {
                    Ok(domain) => domain,
                    Err(ComponentManagerError::NotFound(_)) => {
                        return Ok(DomainMaintenanceCredentialRecovery::DomainNotFound);
                    }
                    Err(error) => return Err(error),
                };
                if domain.config.maintenance_requested.as_ref() != Some(&scheduled_scope) {
                    return Ok(DomainMaintenanceCredentialRecovery::RequestChanged);
                }
                // A late failure must not withdraw a request an overlapping
                // retry already released.
                if !domain.config.maintenance_credentials_pending {
                    return Ok(DomainMaintenanceCredentialRecovery::CredentialsStored);
                }
                let state = &domain.controller_state.value;
                if !matches!(
                    state,
                    NvLinkDomainState::Ready | NvLinkDomainState::Error { .. }
                ) {
                    // Once execution starts, the Domain fails on the missing token
                    // and clears the request itself.
                    tracing::warn!(
                        %domain_id,
                        ?state,
                        "Domain maintenance started before credential storage failed; leaving cleanup to the Domain state controller",
                    );
                    return Ok(DomainMaintenanceCredentialRecovery::ExecutionStarted);
                }
                domain.config.maintenance_requested = None;
                domain.config.maintenance_credentials_pending = false;
                db::nvlink_domain::lifecycle::request_config(
                    txn.as_mut(),
                    domain_id,
                    domain.config.version,
                    &domain.config,
                )
                .await
                .map_err(internal)?;
                Ok(DomainMaintenanceCredentialRecovery::Cleared)
            })
        })
        .await;

    match result {
        Ok(Ok(recovery)) => Ok(recovery),
        Ok(Err(error)) => Err(error),
        Err(error) => Err(ComponentManagerError::Internal(error.to_string())),
    }
}

impl ComponentManager {
    pub async fn request_switch_maintenance_via_state_controller(
        &self,
        transactions: &(impl TransactionVending + Sync),
        switch_ids: &[SwitchId],
        operation: SwitchMaintenanceOperation,
        initiator: &str,
    ) -> Result<Vec<SwitchMaintenanceRequestResult>, ComponentManagerError> {
        if !self.nv_switch_use_state_controller {
            return Err(ComponentManagerError::InvalidArgument(
                "nv_switch_use_state_controller is disabled; switch maintenance through the state controller is unavailable"
                    .to_string(),
            ));
        }

        let switch_ids = switch_ids.to_vec();
        let initiator = initiator.to_string();
        transactions
            .with_txn(|txn| {
                Box::pin(async move {
                    let existing = db::switch::find_by(
                        txn.as_mut(),
                        db::ObjectColumnFilter::List(db::switch::IdColumn, &switch_ids),
                    )
                    .await
                    .map_err(|error| ComponentManagerError::Internal(error.to_string()))?;

                    let by_id: HashMap<SwitchId, model::switch::Switch> =
                        existing.into_iter().map(|sw| (sw.id, sw)).collect();
                    let mut results = Vec::with_capacity(switch_ids.len());

                    for switch_id in &switch_ids {
                        let Some(switch) = by_id.get(switch_id) else {
                            results.push(SwitchMaintenanceRequestResult {
                                switch_id: *switch_id,
                                error: Some(format!("switch {switch_id} not found")),
                            });
                            continue;
                        };

                        if switch.is_marked_as_deleted() {
                            results.push(SwitchMaintenanceRequestResult {
                                switch_id: *switch_id,
                                error: Some(format!("switch {switch_id} is marked for deletion")),
                            });
                            continue;
                        }

                        db::switch::set_switch_maintenance_requested(
                            txn, *switch_id, &initiator, operation,
                        )
                        .await
                        .map_err(|error| ComponentManagerError::Internal(error.to_string()))?;

                        results.push(SwitchMaintenanceRequestResult {
                            switch_id: *switch_id,
                            error: None,
                        });
                    }

                    Ok(results)
                })
            })
            .await
            .map_err(|error| ComponentManagerError::Internal(error.to_string()))?
    }

    pub async fn request_machine_maintenance_via_state_controller(
        &self,
        transactions: &(impl TransactionVending + Sync),
        machine_ids: &[HostMachineId],
        operation: MachineMaintenanceOperation,
        initiator: &str,
    ) -> Result<Vec<MachineMaintenanceRequestResult>, ComponentManagerError> {
        if !self.compute_tray_use_state_controller {
            return Err(ComponentManagerError::InvalidArgument(
                "compute_tray_use_state_controller is disabled; machine maintenance through the state controller is unavailable"
                    .to_string(),
            ));
        }

        let machine_ids = machine_ids.to_vec();
        let initiator = initiator.to_string();
        transactions
            .with_txn(|txn| {
                Box::pin(async move {
                    let existing = db::machine::find(
                        txn.as_mut(),
                        db::ObjectFilter::List(&machine_ids),
                        model::machine::machine_search_config::MachineSearchConfig::default(),
                    )
                    .await
                    .map_err(|error| ComponentManagerError::Internal(error.to_string()))?;

                    let by_id: HashMap<HostMachineId, HostMachine> = existing
                        .into_iter()
                        .map(|machine| (machine.id, machine))
                        .collect();
                    let mut results = Vec::with_capacity(machine_ids.len());

                    for machine_id in &machine_ids {
                        let Some(machine) = by_id.get(machine_id) else {
                            results.push(MachineMaintenanceRequestResult {
                                machine_id: *machine_id,
                                error: Some(format!("machine {machine_id} not found")),
                            });
                            continue;
                        };

                        if matches!(
                            machine.state.value,
                            model::machine::ManagedHostState::ForceDeletion
                        ) {
                            results.push(MachineMaintenanceRequestResult {
                                machine_id: *machine_id,
                                error: Some(format!(
                                    "machine {machine_id} is marked for forced deletion"
                                )),
                            });
                            continue;
                        }

                        db::machine::set_machine_maintenance_requested(
                            txn,
                            *machine_id,
                            &initiator,
                            operation.clone(),
                        )
                        .await
                        .map_err(|error| ComponentManagerError::Internal(error.to_string()))?;

                        results.push(MachineMaintenanceRequestResult {
                            machine_id: *machine_id,
                            error: None,
                        });
                    }

                    Ok(results)
                })
            })
            .await
            .map_err(|error| ComponentManagerError::Internal(error.to_string()))?
    }

    pub async fn configure_switch_certificate(
        &self,
        endpoint: &SwitchEndpoint,
        domain_name: Option<&str>,
        services: Option<&[i32]>,
    ) -> Result<String, ComponentManagerError> {
        self.nv_switch
            .configure_switch_certificate(endpoint, domain_name, services)
            .await
    }

    /// Delegates asynchronous certificate configuration for all switches to
    /// [`NvSwitchManager::batch_configure_switch_certificate`].
    ///
    /// # Errors
    ///
    /// Returns the selected backend's error unchanged.
    pub async fn batch_configure_switch_certificate(
        &self,
        endpoints: &[SwitchCertificateEndpoint],
        domain_name: Option<&str>,
        services: Option<&[i32]>,
    ) -> Result<String, ComponentManagerError> {
        self.nv_switch
            .batch_configure_switch_certificate(endpoints, domain_name, services)
            .await
    }

    /// Delegates certificate batch status reads to
    /// [`NvSwitchManager::get_configure_switch_certificate_job_status`].
    ///
    /// # Errors
    ///
    /// Returns the selected backend's error unchanged. A
    /// [`ComponentManagerError::NotFound`] result means the submitted job can no
    /// longer be observed.
    pub async fn get_configure_switch_certificate_job_status(
        &self,
        job_id: &str,
    ) -> Result<ConfigureSwitchCertificateJobStatus, ComponentManagerError> {
        self.nv_switch
            .get_configure_switch_certificate_job_status(job_id)
            .await
    }

    /// Delegates asynchronous mTLS removal to
    /// [`NvSwitchManager::batch_disable_switch_mtls`].
    ///
    /// # Errors
    ///
    /// Returns the selected backend's error unchanged. Only
    /// [`ComponentManagerError::Unsupported`] and
    /// [`ComponentManagerError::RejectedBeforeDispatch`] establish that no work was
    /// dispatched.
    pub async fn batch_disable_switch_mtls(
        &self,
        endpoints: &[SwitchEndpoint],
        services: &[i32],
    ) -> Result<String, ComponentManagerError> {
        self.nv_switch
            .batch_disable_switch_mtls(endpoints, services)
            .await
    }

    /// Delegates mTLS-disable job status reads to
    /// [`NvSwitchManager::get_disable_switch_mtls_job_status`].
    ///
    /// # Errors
    ///
    /// Returns the selected backend's error unchanged.
    pub async fn get_disable_switch_mtls_job_status(
        &self,
        job_id: &str,
    ) -> Result<SwitchMtlsDisableJobStatus, ComponentManagerError> {
        self.nv_switch
            .get_disable_switch_mtls_job_status(job_id)
            .await
    }

    /// Submits a destructive, asynchronous switch factory-default reset through the
    /// selected backend.
    ///
    /// Returns an available parent job ID when at least one target succeeded or
    /// may have been dispatched, including when recording its reference failed.
    /// If every target was rejected before dispatch, returns the submission error.
    /// It does not wait for reboot or default-login recovery. Pass the returned job
    /// ID to [`Self::wait_for_switch_factory_reset_job`] to wait for the terminal
    /// result. An ambiguous submission error does not prove that resubmission is safe.
    pub async fn batch_reset_switch_factory_default(
        &self,
        endpoints: &[SwitchEndpoint],
        tls_server_domain: Option<&str>,
    ) -> Result<String, ComponentManagerError> {
        let responses = self
            .nv_switch
            .batch_reset_switch_factory_default(endpoints, tls_server_domain)
            .await?;
        let mut submission_error = None;
        for response in responses {
            let may_have_dispatched = response.result.success
                || matches!(
                    &response.result.error,
                    Some(ComponentManagerError::OperationOutcomeUnknown(_))
                );
            if may_have_dispatched
                && let Some(job_id) = response.parent_job_id.filter(|id| !id.trim().is_empty())
            {
                return Ok(job_id);
            }
            if let Some(error) = response.result.error
                && (submission_error.is_none()
                    || matches!(error, ComponentManagerError::OperationOutcomeUnknown(_)))
            {
                submission_error = Some(error);
            }
        }
        Err(submission_error.unwrap_or_else(|| {
            ComponentManagerError::OperationOutcomeUnknown(
                "switch factory-reset submission returned no job reference".into(),
            )
        }))
    }

    /// Waits for a submitted switch factory-reset operation and every target switch to
    /// reach a terminal state. The first observation starts immediately.
    ///
    /// `poll_interval` and `timeout` must be nonzero. The timeout is an absolute budget
    /// that includes status calls and sleeps. Transient backend failures and unknown
    /// observations are retried within that budget. Completed and failed operations
    /// both return `Ok` with their terminal backend-neutral status; callers must inspect
    /// [`SwitchFactoryResetJobStatus::state`]. Other observation errors return
    /// immediately. A timeout or cancelled wait does not cancel the backend job, which
    /// may still be running and must not be resubmitted automatically.
    pub async fn wait_for_switch_factory_reset_job(
        &self,
        job_id: &str,
        poll_interval: Duration,
        timeout: Duration,
    ) -> Result<SwitchFactoryResetJobStatus, ComponentManagerError> {
        if job_id.trim().is_empty() {
            return Err(ComponentManagerError::InvalidArgument(
                "switch factory-reset job ID must be non-empty".to_string(),
            ));
        }

        if poll_interval.is_zero() {
            return Err(ComponentManagerError::InvalidArgument(
                "switch factory-reset poll interval must be nonzero".to_string(),
            ));
        }

        if timeout.is_zero() {
            return Err(ComponentManagerError::InvalidArgument(
                "switch factory-reset timeout must be nonzero".to_string(),
            ));
        }

        let poll = async {
            loop {
                match self
                    .nv_switch
                    .get_switch_factory_reset_job_status(job_id)
                    .await
                {
                    Ok(status)
                        if matches!(
                            status.state,
                            SwitchFactoryResetState::Completed | SwitchFactoryResetState::Failed
                        ) =>
                    {
                        return Ok(status);
                    }
                    Ok(_) => {}
                    Err(ComponentManagerError::Unavailable(error)) => {
                        tracing::debug!(
                            job_id,
                            error = %error,
                            "Transient switch factory-reset job polling failure; retrying"
                        );
                    }
                    Err(ComponentManagerError::OperationOutcomeUnknown(error)) => {
                        tracing::debug!(
                            job_id,
                            error = %error,
                            "Switch factory-reset job outcome is not observable yet; retrying"
                        );
                    }
                    Err(error) => return Err(error),
                }

                tokio::time::sleep(poll_interval).await;
            }
        };

        tokio::time::timeout(timeout, poll).await.map_err(|_| {
            ComponentManagerError::OperationOutcomeUnknown(format!(
                "timed out waiting for switch factory-reset job {job_id}; the reset may still be running"
            ))
        })?
    }

    /// Submits ScaleUp Fabric Manager configuration through the switch backend
    /// and returns its non-empty, opaque job ID. A submission without a durable
    /// job ID returns [`ComponentManagerError::OperationOutcomeUnknown`].
    pub async fn configure_scale_up_fabric_manager(
        &self,
        endpoints: &[SwitchEndpoint],
        topology: RackHardwareTopology,
    ) -> Result<String, ComponentManagerError> {
        self.nv_switch
            .configure_scale_up_fabric_manager(endpoints, topology)
            .await
    }

    /// Returns the latest configuration job observation from the switch backend.
    ///
    /// Returns `None` when the backend cannot find the requested job.
    pub async fn get_scale_up_fabric_manager_job_status(
        &self,
        job_id: &str,
    ) -> Result<Option<ScaleUpFabricManagerJobStatus>, ComponentManagerError> {
        self.nv_switch
            .get_scale_up_fabric_manager_job_status(job_id)
            .await
    }

    /// Routes observed ScaleUp Fabric status reads through the switch backend.
    pub async fn get_scale_up_fabric_status(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<ScaleUpFabricStatus, ComponentManagerError> {
        self.nv_switch.get_scale_up_fabric_status(endpoints).await
    }

    /// Routes per-switch Fabric Manager status reads through the switch backend.
    pub async fn batch_get_scale_up_fabric_service_status(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<ScaleUpFabricServiceStatuses, ComponentManagerError> {
        self.nv_switch
            .batch_get_scale_up_fabric_service_status(endpoints)
            .await
    }

    /// Converges an NVOS password through the configured switch backend.
    pub async fn ensure_switch_password_rotation(
        &self,
        endpoint: &SwitchEndpoint,
        next_password: &str,
    ) -> Result<String, ComponentManagerError> {
        self.nv_switch
            .ensure_password_rotation(endpoint, next_password)
            .await
    }

    /// Returns the latest backend state for an NVOS password-rotation job.
    pub async fn get_switch_password_rotation_job_status(
        &self,
        job_id: &str,
    ) -> Result<SwitchPasswordRotationState, ComponentManagerError> {
        self.nv_switch
            .get_password_rotation_job_status(job_id)
            .await
    }

    pub fn new(
        nv_switch: Arc<dyn NvSwitchManager>,
        power_shelf: Arc<dyn PowerShelfManager>,
        compute_tray: Arc<dyn ComputeTrayManager>,
        nv_switch_use_state_controller: bool,
        power_shelf_use_state_controller: bool,
        compute_tray_use_state_controller: bool,
    ) -> Self {
        Self {
            nv_switch,
            power_shelf,
            compute_tray,
            nv_switch_use_state_controller,
            power_shelf_use_state_controller,
            compute_tray_use_state_controller,
        }
    }
}

/// Build `ComponentManager` from configuration.
///
/// The factory inspects the configured nv-switch, power-shelf, and compute-tray
/// backend selectors to decide which concrete implementations to instantiate.
/// Unknown backend names are rejected at config-deserialization time by the
/// backend enums. When any backend uses RMS, `rack_profiles` must contain the
/// product-family and vendor data required to build RMS node descriptors before
/// startup continues. Both Core and RMS compute backends require a Redfish pool
/// supporting direct authentication; RMS uses it to delegate compute AC cycles.
/// Backend Events use `instrumentation`; retain its provider until backends stop.
#[expect(
    clippy::too_many_arguments,
    reason = "the backend factory keeps the site runtime dependencies explicit"
)]
pub async fn build_component_manager(
    config: &ComponentManagerConfig,
    rack_profiles: RackProfileConfig,
    rms_client: Option<Arc<dyn RmsApi>>,
    rms_switch_system_image_client: Option<Arc<dyn RmsSwitchSystemImageStatusApi>>,
    db: Option<PgPool>,
    redfish_pool: Option<Arc<dyn RedfishClientPool>>,
    driver_connector: Option<Arc<DriverConnector>>,
    instrumentation: carbide_instrument::Instrumentation,
) -> Result<ComponentManager, ComponentManagerError> {
    validate_rms_backend_rack_profiles(config, &rack_profiles)?;

    let rack_profiles = Arc::new(rack_profiles);

    let core_component_manager = redfish_pool
        .map(|pool| {
            let mut manager = CoreComponentManager::new(pool);
            if driver_connector.is_some() {
                let db = db.clone().ok_or_else(|| {
                    ComponentManagerError::InvalidArgument(
                        "bmc_backend is 'drivers' but database pool is not configured".into(),
                    )
                })?;
                manager = manager.with_driver_connector(driver_connector, db);
            }
            Ok::<_, ComponentManagerError>(Arc::new(manager))
        })
        .transpose()?;

    let nv_switch: Arc<dyn NvSwitchManager> = match config.nv_switch_backend {
        NvSwitchBackend::Nsm => {
            let endpoint = config.nsm.as_ref().ok_or_else(|| {
                ComponentManagerError::InvalidArgument(
                    "nv_switch_backend is 'nsm' but [component_manager.nsm] config is missing"
                        .into(),
                )
            })?;
            Arc::new(
                crate::nsm::NsmSwitchBackend::connect(
                    &endpoint.url,
                    endpoint.tls.as_ref(),
                    instrumentation.clone(),
                )
                .await?,
            )
        }
        NvSwitchBackend::Rms => {
            let client = rms_client.clone().ok_or_else(|| {
                ComponentManagerError::InvalidArgument(
                    "nv_switch_backend is 'rms' but RMS client is not configured".into(),
                )
            })?;
            let db = db.clone().ok_or_else(|| {
                ComponentManagerError::InvalidArgument(
                    "nv_switch_backend is 'rms' but database pool is not configured".into(),
                )
            })?;
            Arc::new(
                crate::rms::RmsBackend::new(
                    client,
                    rms_switch_system_image_client.clone(),
                    db,
                    rack_profiles.clone(),
                    config.nvos_password_rotation_enabled,
                    instrumentation.clone(),
                )
                .with_core_component_manager(core_component_manager.clone()),
            )
        }
        NvSwitchBackend::Mock => Arc::new(crate::mock::MockNvSwitchManager::default()),
    };

    let power_shelf: Arc<dyn PowerShelfManager> = match config.power_shelf_backend {
        PowerShelfBackend::Psm => {
            let endpoint = config.psm.as_ref().ok_or_else(|| {
                ComponentManagerError::InvalidArgument(
                    "power_shelf_backend is 'psm' but [component_manager.psm] config is missing"
                        .into(),
                )
            })?;
            Arc::new(
                crate::psm::PsmPowerShelfBackend::connect(
                    &endpoint.url,
                    endpoint.tls.as_ref(),
                    instrumentation.clone(),
                )
                .await?,
            )
        }
        PowerShelfBackend::Rms => {
            let client = rms_client.clone().ok_or_else(|| {
                ComponentManagerError::InvalidArgument(
                    "power_shelf_backend is 'rms' but RMS client is not configured".into(),
                )
            })?;
            let db = db.clone().ok_or_else(|| {
                ComponentManagerError::InvalidArgument(
                    "power_shelf_backend is 'rms' but database pool is not configured".into(),
                )
            })?;
            Arc::new(
                crate::rms::RmsBackend::new(
                    client,
                    rms_switch_system_image_client.clone(),
                    db,
                    rack_profiles.clone(),
                    config.nvos_password_rotation_enabled,
                    instrumentation.clone(),
                )
                .with_core_component_manager(core_component_manager.clone()),
            )
        }
        PowerShelfBackend::Mock => Arc::new(crate::mock::MockPowerShelfManager),
    };

    let compute_tray: Arc<dyn ComputeTrayManager> = match config.compute_tray_backend {
        ComputeBackend::Rms => {
            let client = rms_client.clone().ok_or_else(|| {
                ComponentManagerError::InvalidArgument(
                    "compute_tray_backend is 'rms' but RMS client is not configured".into(),
                )
            })?;
            let db = db.clone().ok_or_else(|| {
                ComponentManagerError::InvalidArgument(
                    "compute_tray_backend is 'rms' but database pool is not configured".into(),
                )
            })?;
            let core = core_component_manager.clone().ok_or_else(|| {
                ComponentManagerError::InvalidArgument(
                    "compute_tray_backend is 'rms' but Redfish client pool is not configured"
                        .into(),
                )
            })?;
            Arc::new(
                crate::rms::RmsBackend::new(
                    client,
                    rms_switch_system_image_client.clone(),
                    db,
                    rack_profiles.clone(),
                    config.nvos_password_rotation_enabled,
                    instrumentation,
                )
                .with_core_component_manager(Some(core)),
            )
        }
        ComputeBackend::Core => core_component_manager.clone().ok_or_else(|| {
            ComponentManagerError::InvalidArgument(
                "compute_tray_backend is 'core' but Redfish client pool is not configured".into(),
            )
        })?,
        ComputeBackend::Mock => Arc::new(crate::mock::MockComputeTrayManager),
    };

    Ok(ComponentManager::new(
        nv_switch,
        power_shelf,
        compute_tray,
        config.nv_switch_use_state_controller,
        config.power_shelf_use_state_controller,
        config.compute_tray_use_state_controller,
    ))
}

#[cfg(test)]
mod tests {
    use api_test_helper::mock_rms::MockRmsApi;
    use async_trait::async_trait;
    use carbide_secrets::SecretsError;
    use carbide_secrets::credentials::{CredentialKey, CredentialReader, CredentialWriter};
    use carbide_secrets::test_support::credentials::TestCredentialManager;
    use carbide_uuid::rack::RackId;
    use model::rack::{FirmwareUpgradeJob, MaintenanceActivity, MaintenanceScope, RackConfig};
    use model::rack_type::{
        RackCapabilitiesSet, RackCapabilityCompute, RackCapabilityPowerShelf, RackCapabilitySwitch,
        RackHardwareTopology, RackProductFamily, RackProfile,
    };

    use super::*;
    use crate::config::ComponentManagerConfig;
    use crate::mock::{MockComputeTrayManager, MockNvSwitchManager, MockPowerShelfManager};

    struct FailingCredentialManager;

    #[async_trait]
    impl CredentialReader for FailingCredentialManager {
        async fn get_credentials(
            &self,
            _key: &CredentialKey,
        ) -> Result<Option<Credentials>, SecretsError> {
            Ok(None)
        }
    }

    #[async_trait]
    impl CredentialWriter for FailingCredentialManager {
        async fn get_credentials_from_writer(
            &self,
            _key: &CredentialKey,
        ) -> Result<Option<Credentials>, SecretsError> {
            Ok(None)
        }

        async fn set_credentials(
            &self,
            _key: &CredentialKey,
            _credentials: &Credentials,
        ) -> Result<(), SecretsError> {
            Err(SecretsError::GenericError(
                std::io::Error::other("test credential write failure").into(),
            ))
        }

        async fn create_credentials(
            &self,
            _key: &CredentialKey,
            _credentials: &Credentials,
        ) -> Result<(), SecretsError> {
            unreachable!("test only exercises set_credentials")
        }

        async fn delete_credentials(&self, _key: &CredentialKey) -> Result<(), SecretsError> {
            Ok(())
        }
    }

    impl CredentialManager for FailingCredentialManager {}

    fn component_manager_with_mock_switch(mock: &MockNvSwitchManager) -> ComponentManager {
        ComponentManager::new(
            Arc::new(mock.clone()),
            Arc::new(MockPowerShelfManager),
            Arc::new(MockComputeTrayManager),
            false,
            false,
            false,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_switch_factory_reset_polls_until_completed() {
        let job_id = "factory-reset-job-1";

        let mock = MockNvSwitchManager::default().with_factory_reset_job_status_responses([
            Ok(SwitchFactoryResetJobStatus {
                state: SwitchFactoryResetState::Pending,
                error: None,
            }),
            Ok(SwitchFactoryResetJobStatus {
                state: SwitchFactoryResetState::Completed,
                error: None,
            }),
        ]);

        let manager = component_manager_with_mock_switch(&mock);

        let response = manager
            .wait_for_switch_factory_reset_job(
                job_id,
                Duration::from_secs(1),
                Duration::from_secs(10),
            )
            .await
            .expect("factory-reset jobs should complete");

        assert_eq!(response.state, SwitchFactoryResetState::Completed);

        assert_eq!(
            mock.factory_reset_job_status_calls(),
            vec![job_id.to_string(), job_id.to_string()]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_switch_factory_reset_reports_child_failure() {
        let job_id = "factory-reset-job-1";

        let mock = MockNvSwitchManager::default().with_factory_reset_job_status_responses([Ok(
            SwitchFactoryResetJobStatus {
                state: SwitchFactoryResetState::Failed,
                error: Some(
                    "switch factory-reset job factory-reset-child-1 for node switch-1 failed: default login never became reachable"
                        .to_string(),
                ),
            },
        )]);

        let manager = component_manager_with_mock_switch(&mock);

        let status = manager
            .wait_for_switch_factory_reset_job(
                job_id,
                Duration::from_secs(1),
                Duration::from_secs(10),
            )
            .await
            .expect("a failed factory-reset job should return its terminal status");

        assert_eq!(status.state, SwitchFactoryResetState::Failed);

        assert!(status.error.as_deref().is_some_and(|message| {
            message.contains("factory-reset-child-1")
                && message.contains("switch-1")
                && message.contains("default login never became reachable")
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_switch_factory_reset_retries_transient_observation_failure() {
        let job_id = "factory-reset-job-1";

        let mock = MockNvSwitchManager::default().with_factory_reset_job_status_responses([
            Err(ComponentManagerError::Unavailable(
                "switch backend temporarily unavailable".to_string(),
            )),
            Ok(SwitchFactoryResetJobStatus {
                state: SwitchFactoryResetState::Completed,
                error: None,
            }),
        ]);

        let manager = component_manager_with_mock_switch(&mock);

        manager
            .wait_for_switch_factory_reset_job(
                job_id,
                Duration::from_secs(1),
                Duration::from_secs(10),
            )
            .await
            .expect("transient polling errors should be retried");

        assert_eq!(mock.factory_reset_job_status_calls().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_switch_factory_reset_retries_unknown_observation() {
        let job_id = "factory-reset-job-1";

        let mock = MockNvSwitchManager::default().with_factory_reset_job_status_responses([
            Err(ComponentManagerError::OperationOutcomeUnknown(
                "the parent job is not observable yet".to_string(),
            )),
            Ok(SwitchFactoryResetJobStatus {
                state: SwitchFactoryResetState::Completed,
                error: None,
            }),
        ]);

        let manager = component_manager_with_mock_switch(&mock);

        manager
            .wait_for_switch_factory_reset_job(
                job_id,
                Duration::from_secs(1),
                Duration::from_secs(10),
            )
            .await
            .expect("an unknown observation should be retried while the job ID is durable");

        assert_eq!(mock.factory_reset_job_status_calls().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_switch_factory_reset_timeout_preserves_unknown_outcome() {
        let job_id = "factory-reset-job-1";

        let mock = MockNvSwitchManager::default().with_factory_reset_job_status_responses([Ok(
            SwitchFactoryResetJobStatus {
                state: SwitchFactoryResetState::Pending,
                error: None,
            },
        )]);

        let manager = component_manager_with_mock_switch(&mock);

        let error = manager
            .wait_for_switch_factory_reset_job(
                job_id,
                Duration::from_secs(5),
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            ComponentManagerError::OperationOutcomeUnknown(message)
                if message.contains("may still be running")
        ));

        assert_eq!(mock.factory_reset_job_status_calls().len(), 1);
    }

    #[tokio::test]
    async fn wait_for_switch_factory_reset_validates_inputs_before_polling() {
        let mock = MockNvSwitchManager::default();
        let manager = component_manager_with_mock_switch(&mock);

        let cases = [
            ("", Duration::from_secs(1), Duration::from_secs(1)),
            (
                "factory-reset-job-1",
                Duration::ZERO,
                Duration::from_secs(1),
            ),
            (
                "factory-reset-job-1",
                Duration::from_secs(1),
                Duration::ZERO,
            ),
        ];

        for (job_id, poll_interval, timeout) in cases {
            assert!(matches!(
                manager
                    .wait_for_switch_factory_reset_job(job_id, poll_interval, timeout)
                    .await,
                Err(ComponentManagerError::InvalidArgument(_))
            ));
        }

        assert!(mock.factory_reset_job_status_calls().is_empty());
    }

    /// Creates `rack_count` racks in a new rack group and a Domain declaring a
    /// compute position in each, moved to `state`.
    async fn create_domain_in_state(
        pool: &PgPool,
        rack_count: usize,
        state: NvLinkDomainState,
    ) -> (NvLinkDomainId, Vec<RackId>) {
        let group_id = uuid::Uuid::new_v4().to_string();
        let rack_ids = (0..rack_count)
            .map(|_| RackId::new(uuid::Uuid::new_v4().to_string()))
            .collect::<Vec<_>>();
        let mut txn = pool.txn_begin().await.unwrap();
        for rack_id in &rack_ids {
            db::rack::create(txn.as_mut(), rack_id, None, &RackConfig::default(), None)
                .await
                .unwrap();
        }
        let racks = rack_ids
            .iter()
            .map(|rack_id| serde_json::json!({"rack_id": rack_id, "members": []}))
            .collect::<Vec<_>>();
        sqlx::query(
            "INSERT INTO expected_rack_groups (rack_group_id, topology, racks) VALUES ($1, 'topology', $2)",
        )
        .bind(&group_id)
        .bind(serde_json::Value::Array(racks))
        .execute(txn.as_mut())
        .await
        .unwrap();
        txn.commit().await.unwrap();
        let domain_id = create_domain(pool, &group_id, rack_count, 1, state).await;
        (domain_id, rack_ids)
    }

    async fn create_domain(
        pool: &PgPool,
        group_id: &str,
        rack_count: usize,
        slot_index: u32,
        state: NvLinkDomainState,
    ) -> NvLinkDomainId {
        let domain = model::nvlink_domain::NvLinkDomain {
            id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
            rack_group_id: group_id.parse().unwrap(),
            name: None,
            members: (0..rack_count)
                .map(|rack_index| model::nvlink_domain::NvLinkDomainMember {
                    rack_index: rack_index.try_into().unwrap(),
                    slot_index,
                    component_type: model::nvlink_domain::NvLinkDomainMemberType::Compute,
                })
                .collect(),
        };
        let mut txn = pool.txn_begin().await.unwrap();
        db::nvlink_domain::lifecycle::create(&mut txn, &domain)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        if state != NvLinkDomainState::Created {
            set_domain_state(pool, &domain.id, state).await;
        }
        domain.id
    }

    async fn set_domain_state(pool: &PgPool, domain_id: &NvLinkDomainId, state: NvLinkDomainState) {
        let version = load_domain(pool, domain_id).await.controller_state.version;
        let mut txn = pool.txn_begin().await.unwrap();
        assert_eq!(
            db::nvlink_domain::lifecycle::try_update_controller_state(
                txn.as_mut(),
                domain_id,
                version,
                version.increment(),
                &state,
            )
            .await
            .unwrap(),
            db::ConditionalWrite::Applied(())
        );
        txn.commit().await.unwrap();
    }

    async fn load_domain(pool: &PgPool, domain_id: &NvLinkDomainId) -> NvLinkDomainSnapshot {
        db::nvlink_domain::lifecycle::find_snapshot(pool, domain_id)
            .await
            .unwrap()
            .unwrap()
    }

    fn nmx_scope() -> MaintenanceScope {
        MaintenanceScope {
            activities: vec![MaintenanceActivity::ConfigureNmxCluster],
            ..Default::default()
        }
    }

    fn firmware_scope(firmware_version: &str) -> MaintenanceScope {
        MaintenanceScope {
            activities: vec![MaintenanceActivity::FirmwareUpgrade {
                firmware_version: Some(firmware_version.into()),
                components: vec![],
                force_update: false,
            }],
            ..Default::default()
        }
    }

    #[carbide_macros::sqlx_test]
    async fn rack_maintenance_scheduler_is_atomic_and_idempotent(pool: PgPool) {
        let (domain_id, racks) = create_domain_in_state(&pool, 1, NvLinkDomainState::Ready).await;
        let ready_rack = &racks[0];
        let scope = nmx_scope();
        let config_version = load_domain(&pool, &domain_id).await.config.version;

        assert_eq!(
            request_rack_maintenance_via_state_controller(
                &pool,
                ready_rack,
                scope.clone(),
                RackMaintenanceEligibility::RequireReady,
                None,
            )
            .await
            .unwrap(),
            RackMaintenanceRequestOutcome::Scheduled,
        );
        let domain = load_domain(&pool, &domain_id).await;
        assert_eq!(
            domain.config.version.version_nr(),
            config_version.version_nr() + 1,
            "an accepted request invalidates in-flight controller iterations",
        );
        let scheduled = domain
            .config
            .maintenance_requested
            .clone()
            .expect("the accepted request is persisted on the Domain");
        let requested_at = scheduled
            .requested_at
            .expect("acceptance stamps the request time");
        assert_eq!(
            scheduled,
            MaintenanceScope {
                requested_at: Some(requested_at),
                requested_rack_ids: vec![ready_rack.clone()],
                ..scope.clone()
            },
        );

        // Exact retries are idempotent, including after the Domain state has
        // moved on. A different request is busy and cannot replace it.
        set_domain_state(&pool, &domain_id, NvLinkDomainState::Discovering).await;
        assert_eq!(
            request_rack_maintenance_via_state_controller(
                &pool,
                ready_rack,
                scope.clone(),
                RackMaintenanceEligibility::RequireReady,
                None,
            )
            .await
            .unwrap(),
            RackMaintenanceRequestOutcome::AlreadyPending,
        );
        let unrelated_scope = MaintenanceScope {
            activities: vec![MaintenanceActivity::PowerSequence],
            ..Default::default()
        };
        assert_eq!(
            request_rack_maintenance_via_state_controller(
                &pool,
                ready_rack,
                unrelated_scope,
                RackMaintenanceEligibility::RequireReady,
                None,
            )
            .await
            .unwrap(),
            RackMaintenanceRequestOutcome::Busy,
        );
        assert_eq!(
            load_domain(&pool, &domain_id)
                .await
                .config
                .maintenance_requested,
            Some(scheduled),
            "the pending request, timestamp included, survives both retries",
        );

        // Automatic callers defer non-Ready Domains; operator callers may
        // explicitly opt into recovering a Domain from Error.
        let error_state = NvLinkDomainState::Error {
            cause: "test".into(),
        };
        let (_, error_racks) = create_domain_in_state(&pool, 1, error_state.clone()).await;
        assert_eq!(
            request_rack_maintenance_via_state_controller(
                &pool,
                &error_racks[0],
                nmx_scope(),
                RackMaintenanceEligibility::RequireReady,
                None,
            )
            .await
            .unwrap(),
            RackMaintenanceRequestOutcome::Deferred { state: error_state },
        );
        assert_eq!(
            request_rack_maintenance_via_state_controller(
                &pool,
                &error_racks[0],
                nmx_scope(),
                RackMaintenanceEligibility::AllowErrorRecovery,
                None,
            )
            .await
            .unwrap(),
            RackMaintenanceRequestOutcome::Scheduled,
        );

        // Two different requests racing for an empty slot serialize on the
        // Domain row: one wins and the other observes Busy. The winner's token
        // is stored for every member rack, since each gets its own backend job.
        let (race_domain, race_racks) =
            create_domain_in_state(&pool, 2, NvLinkDomainState::Ready).await;
        let credential_manager = TestCredentialManager::default();
        let (first, second) = tokio::join!(
            request_rack_maintenance_via_state_controller(
                &pool,
                &race_racks[0],
                firmware_scope(r#"{"Id":"first"}"#),
                RackMaintenanceEligibility::RequireReady,
                Some(RackMaintenanceAccessToken {
                    credential_manager: &credential_manager,
                    token: "first-token".into(),
                }),
            ),
            request_rack_maintenance_via_state_controller(
                &pool,
                &race_racks[1],
                firmware_scope(r#"{"Id":"second"}"#),
                RackMaintenanceEligibility::RequireReady,
                Some(RackMaintenanceAccessToken {
                    credential_manager: &credential_manager,
                    token: "second-token".into(),
                }),
            ),
        );
        let winning_token = match (first.unwrap(), second.unwrap()) {
            (RackMaintenanceRequestOutcome::Scheduled, RackMaintenanceRequestOutcome::Busy) => {
                "first-token"
            }
            (RackMaintenanceRequestOutcome::Busy, RackMaintenanceRequestOutcome::Scheduled) => {
                "second-token"
            }
            unexpected => panic!("expected one Scheduled and one Busy outcome, got {unexpected:?}"),
        };
        for rack_id in &race_racks {
            assert_eq!(
                credential_manager
                    .get_credentials(&CredentialKey::RackMaintenanceAccessToken {
                        rack_id: rack_id.clone(),
                    })
                    .await
                    .unwrap(),
                Some(Credentials::UsernamePassword {
                    username: "access_token".into(),
                    password: winning_token.into(),
                }),
                "member rack {rack_id} has the winning token",
            );
        }
        // With every token stored, the Domain may start the request.
        assert!(
            !load_domain(&pool, &race_domain)
                .await
                .config
                .maintenance_credentials_pending
        );

        // An attempt that committed its request but stopped before storing
        // tokens is completed by an exact retry.
        let (retry_domain, retry_racks) =
            create_domain_in_state(&pool, 1, NvLinkDomainState::Ready).await;
        let retry_scope = firmware_scope(r#"{"Id":"retry"}"#);
        let mut txn = pool.txn_begin().await.unwrap();
        let mut stranded = lock_nvlink_domain(txn.as_mut(), &retry_domain)
            .await
            .unwrap();
        stranded.config.maintenance_requested = Some(retry_scope.clone());
        stranded.config.maintenance_credentials_pending = true;
        db::nvlink_domain::lifecycle::request_config(
            txn.as_mut(),
            &retry_domain,
            stranded.config.version,
            &stranded.config,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        let retry_credentials = TestCredentialManager::default();
        assert_eq!(
            request_rack_maintenance_via_state_controller(
                &pool,
                &retry_racks[0],
                retry_scope,
                RackMaintenanceEligibility::RequireReady,
                Some(RackMaintenanceAccessToken {
                    credential_manager: &retry_credentials,
                    token: "retry-token".into(),
                }),
            )
            .await
            .unwrap(),
            RackMaintenanceRequestOutcome::AlreadyPending,
        );
        assert!(
            retry_credentials
                .get_credentials(&CredentialKey::RackMaintenanceAccessToken {
                    rack_id: retry_racks[0].clone(),
                })
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            !load_domain(&pool, &retry_domain)
                .await
                .config
                .maintenance_credentials_pending
        );

        // Earlier Domain jobs are cleared in the same transaction that
        // accepts a firmware maintenance request.
        let (firmware_domain, firmware_racks) =
            create_domain_in_state(&pool, 1, NvLinkDomainState::Ready).await;
        let mut txn = pool.txn_begin().await.unwrap();
        db::nvlink_domain::lifecycle::update_firmware_upgrade_jobs(
            txn.as_mut(),
            &firmware_domain,
            &[(
                firmware_racks[0].clone(),
                FirmwareUpgradeJob {
                    job_id: Some("stale-job".into()),
                    ..Default::default()
                },
            )]
            .into(),
        )
        .await
        .unwrap();
        db::nvlink_domain::lifecycle::update_nvos_update_jobs(
            txn.as_mut(),
            &firmware_domain,
            &[(
                firmware_racks[0].clone(),
                model::rack::NvosUpdateJob {
                    status: Some("failed".into()),
                    ..Default::default()
                },
            )]
            .into(),
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        assert_eq!(
            request_rack_maintenance_via_state_controller(
                &pool,
                &firmware_racks[0],
                firmware_scope("{}"),
                RackMaintenanceEligibility::RequireReady,
                None,
            )
            .await
            .unwrap(),
            RackMaintenanceRequestOutcome::Scheduled,
        );
        let firmware_domain = load_domain(&pool, &firmware_domain).await;
        assert!(firmware_domain.firmware_upgrade_jobs.is_empty());
        assert!(firmware_domain.nvos_update_jobs.is_empty());

        // Soft-deleted racks cannot accept new maintenance work.
        let (_, deleted_racks) = create_domain_in_state(&pool, 1, NvLinkDomainState::Ready).await;
        let mut txn = pool.txn_begin().await.unwrap();
        db::rack::mark_as_deleted(&deleted_racks[0], txn.as_mut())
            .await
            .unwrap();
        txn.commit().await.unwrap();
        assert!(matches!(
            request_rack_maintenance_via_state_controller(
                &pool,
                &deleted_racks[0],
                nmx_scope(),
                RackMaintenanceEligibility::RequireReady,
                None,
            )
            .await,
            Err(ComponentManagerError::NotFound(_)),
        ));

        // Credential storage happens after commit, and the Domain waits for it.
        // If storage fails, the compensating transaction removes the request.
        let (credential_domain, credential_racks) =
            create_domain_in_state(&pool, 1, NvLinkDomainState::Ready).await;
        let error = request_rack_maintenance_via_state_controller(
            &pool,
            &credential_racks[0],
            firmware_scope("{}"),
            RackMaintenanceEligibility::RequireReady,
            Some(RackMaintenanceAccessToken {
                credential_manager: &FailingCredentialManager,
                token: "test-token".into(),
            }),
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("recovery: Cleared"),
            "unexpected error: {error}"
        );
        assert!(
            load_domain(&pool, &credential_domain)
                .await
                .config
                .maintenance_requested
                .is_none()
        );

        // A failure that arrives after an overlapping attempt released the
        // request leaves it in place.
        assert_eq!(
            request_rack_maintenance_via_state_controller(
                &pool,
                &credential_racks[0],
                firmware_scope("{}"),
                RackMaintenanceEligibility::RequireReady,
                None,
            )
            .await
            .unwrap(),
            RackMaintenanceRequestOutcome::Scheduled,
        );
        let released = load_domain(&pool, &credential_domain)
            .await
            .config
            .maintenance_requested
            .clone()
            .unwrap();
        assert!(matches!(
            recover_domain_maintenance_after_credential_failure(
                &pool,
                &credential_domain,
                &released
            )
            .await
            .unwrap(),
            DomainMaintenanceCredentialRecovery::CredentialsStored
        ));
        assert!(
            load_domain(&pool, &credential_domain)
                .await
                .config
                .maintenance_requested
                .is_some()
        );
    }

    #[carbide_macros::sqlx_test]
    async fn rack_maintenance_requires_exactly_one_domain(pool: PgPool) {
        let lone_rack = RackId::new(uuid::Uuid::new_v4().to_string());
        let mut txn = pool.txn_begin().await.unwrap();
        db::rack::create(txn.as_mut(), &lone_rack, None, &RackConfig::default(), None)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let (_, shared_racks) = create_domain_in_state(&pool, 1, NvLinkDomainState::Ready).await;
        let group_id: String =
            sqlx::query_scalar("SELECT rack_group_id FROM nvlink_domains LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        create_domain(&pool, &group_id, 1, 2, NvLinkDomainState::Ready).await;
        // Two hosts claiming the second Domain's slot leave it unresolved; it
        // still holds the rack.
        sqlx::query(
            "INSERT INTO machines (id, dpf, rack_id, slot_number, controller_state)
            SELECT id, '{}', $1, 2, '{\"state\":\"ready\"}' FROM unnest($2::text[]) AS id",
        )
        .bind(&shared_racks[0])
        .bind([
            "fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30",
            "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530",
        ])
        .execute(&pool)
        .await
        .unwrap();

        // A Domain pending deletion holds its rack until it is removed.
        let (_, deleting_racks) = create_domain_in_state(&pool, 1, NvLinkDomainState::Ready).await;
        let deleting_group: String = sqlx::query_scalar(
            "SELECT rack_group_id FROM nvlink_domains WHERE rack_group_id <> $1 LIMIT 1",
        )
        .bind(&group_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let deleting = create_domain(&pool, &deleting_group, 1, 2, NvLinkDomainState::Ready).await;
        let mut txn = pool.txn_begin().await.unwrap();
        db::nvlink_domain::delete(txn.as_mut(), &deleting)
            .await
            .unwrap();
        txn.commit().await.unwrap();

        // A request through a rack only this Domain declares still checks the
        // Domain's other racks.
        let (spanning, spanning_racks) =
            create_domain_in_state(&pool, 2, NvLinkDomainState::Ready).await;
        let spanning_group: String =
            sqlx::query_scalar("SELECT rack_group_id FROM nvlink_domains WHERE id = $1")
                .bind(&spanning)
                .fetch_one(&pool)
                .await
                .unwrap();
        create_domain(&pool, &spanning_group, 1, 2, NvLinkDomainState::Ready).await;
        let shares_first_rack = format!("shares racks [{}]", spanning_racks[0]);

        for (rack_id, expected) in [
            (&lone_rack, "is not in an NVLink Domain"),
            (&shared_racks[0], "is shared by NVLink Domains"),
            (&deleting_racks[0], "is shared by NVLink Domains"),
            (&spanning_racks[1], shares_first_rack.as_str()),
        ] {
            let error = request_rack_maintenance_via_state_controller(
                &pool,
                rack_id,
                nmx_scope(),
                RackMaintenanceEligibility::RequireReady,
                None,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(&error, ComponentManagerError::RejectedBeforeDispatch(message) if message.contains(expected)),
                "unexpected error for {rack_id}: {error:?}"
            );
        }
    }

    #[carbide_macros::sqlx_test]
    async fn multi_rack_maintenance_is_one_domain_request(pool: PgPool) {
        let (domain_id, mut racks) =
            create_domain_in_state(&pool, 2, NvLinkDomainState::Ready).await;
        let (other_domain_id, other_racks) =
            create_domain_in_state(&pool, 1, NvLinkDomainState::Ready).await;
        racks.sort();
        let scope = firmware_scope("fw");
        let request = |rack_ids: Vec<RackId>| {
            let pool = pool.clone();
            let scope = scope.clone();
            async move {
                request_racks_maintenance_via_state_controller(
                    &pool,
                    &rack_ids,
                    scope,
                    RackMaintenanceEligibility::RequireReady,
                    None,
                )
                .await
            }
        };

        // Racks of different Domains are rejected before either is touched.
        let error = request(vec![racks[0].clone(), other_racks[0].clone()])
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ComponentManagerError::RejectedBeforeDispatch(message)
                if message.contains("different NVLink Domains")),
            "unexpected error: {error:?}"
        );
        for id in [&domain_id, &other_domain_id] {
            assert_eq!(
                load_domain(&pool, id).await.config.maintenance_requested,
                None
            );
        }

        // Both member racks are accepted as one request, in either order,
        // and a retry is idempotent rather than busy.
        assert_eq!(
            request(vec![racks[1].clone(), racks[0].clone()])
                .await
                .unwrap(),
            RackMaintenanceRequestOutcome::Scheduled,
        );
        assert_eq!(
            load_domain(&pool, &domain_id)
                .await
                .config
                .maintenance_requested
                .clone()
                .expect("the request is persisted")
                .requested_rack_ids,
            racks,
        );
        assert_eq!(
            request(racks.clone()).await.unwrap(),
            RackMaintenanceRequestOutcome::AlreadyPending,
        );
    }

    fn rms_rack_profiles(profile: RackProfile) -> RackProfileConfig {
        RackProfileConfig {
            rack_profiles: [("NVL72".to_string(), profile)].into_iter().collect(),
        }
    }

    fn rms_rack_profile() -> RackProfile {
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
        }
    }

    #[tokio::test]
    async fn build_with_mock_backends() {
        let config = ComponentManagerConfig {
            nv_switch_backend: NvSwitchBackend::Mock,
            power_shelf_backend: PowerShelfBackend::Mock,
            compute_tray_backend: ComputeBackend::Mock,
            ..Default::default()
        };

        let cm = build_component_manager(
            &config,
            Default::default(),
            None,
            None,
            None,
            None,
            None,
            carbide_instrument::Instrumentation::noop(),
        )
        .await
        .unwrap();

        assert_eq!(cm.nv_switch.name(), "mock-nsm");
        assert_eq!(cm.power_shelf.name(), "mock-psm");
        assert_eq!(cm.compute_tray.name(), "mock-ctm");
    }

    #[tokio::test]
    async fn rms_password_rotation_support_ignores_legacy_config() {
        let config = ComponentManagerConfig {
            nv_switch_backend: NvSwitchBackend::Rms,
            power_shelf_backend: PowerShelfBackend::Mock,
            compute_tray_backend: ComputeBackend::Mock,
            nvos_password_rotation_enabled: false,
            ..Default::default()
        };

        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://postgres:postgres@localhost/test")
            .expect("test database URL should be valid");

        let cm = build_component_manager(
            &config,
            rms_rack_profiles(rms_rack_profile()),
            Some(Arc::new(MockRmsApi::new())),
            None,
            Some(db),
            None,
            None,
            carbide_instrument::Instrumentation::noop(),
        )
        .await
        .expect("RMS switch backend should build");

        assert!(cm.nv_switch.supports_password_rotation());
    }

    #[tokio::test]
    async fn bmc_reset_delegates_each_component_backend_to_core() {
        use carbide_redfish::libredfish::test_support::{RedfishSim, RedfishSimAction};
        use carbide_secrets::credentials::Credentials;

        use crate::component_common::{BmcEndpoint, BmcVendor, RackComponent};

        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://localhost/unused")
            .unwrap();
        db.close().await;
        for (compute_backend, switch_backend, shelf_backend, components) in [
            (
                ComputeBackend::Core,
                NvSwitchBackend::Mock,
                PowerShelfBackend::Mock,
                &[RackComponent::ComputeBmc][..],
            ),
            (
                ComputeBackend::Rms,
                NvSwitchBackend::Rms,
                PowerShelfBackend::Rms,
                &[
                    RackComponent::ComputeBmc,
                    RackComponent::SwitchBmc,
                    RackComponent::PowerShelfPmc,
                ][..],
            ),
        ] {
            let redfish = Arc::new(RedfishSim::default());
            let rms = Arc::new(MockRmsApi::new());
            let manager = build_component_manager(
                &ComponentManagerConfig {
                    compute_tray_backend: compute_backend,
                    nv_switch_backend: switch_backend,
                    power_shelf_backend: shelf_backend,
                    ..Default::default()
                },
                rms_rack_profiles(rms_rack_profile()),
                Some(rms.clone()),
                None,
                Some(db.clone()),
                Some(redfish.clone()),
                None,
                carbide_instrument::Instrumentation::noop(),
            )
            .await
            .unwrap();
            let endpoints: Vec<_> = [1, 2]
                .into_iter()
                .map(|index| BmcEndpoint {
                    bmc_ip: format!("192.0.2.{index}").parse().unwrap(),
                    bmc_mac: format!("02:00:00:00:00:0{index}").parse().unwrap(),
                    vendor: BmcVendor::Unknown,
                    bmc_credentials: Credentials::new("reset-user", "test-password"),
                })
                .collect();
            for component in components {
                let before = redfish.timepoint();
                redfish.fail_next_bmc_reset(libredfish::RedfishError::GenericError {
                    error: "reset rejected".into(),
                });
                let results = match component {
                    RackComponent::ComputeBmc => manager.compute_tray.reset_bmc(&endpoints).await,
                    RackComponent::SwitchBmc | RackComponent::SwitchNvos => {
                        let switch_endpoints: Vec<_> = endpoints
                            .iter()
                            .map(|endpoint| crate::nv_switch_manager::SwitchEndpoint {
                                bmc_ip: endpoint.bmc_ip,
                                bmc_mac: endpoint.bmc_mac,
                                bmc_credentials: endpoint.bmc_credentials.clone(),
                                nvos_ip: "192.0.2.99".parse().unwrap(),
                                nvos_mac: "02:00:00:00:00:99".parse().unwrap(),
                                nvos_credentials: Credentials::new("nvos-user", "nvos-password"),
                                nvos_host_name: Some("switch.example.test".into()),
                            })
                            .collect();
                        manager.nv_switch.reset_bmc(&switch_endpoints).await
                    }
                    RackComponent::PowerShelfPmc => manager.power_shelf.reset_bmc(&endpoints).await,
                }
                .unwrap();
                assert_eq!(results.len(), 2);
                assert!(!results[0].success, "{compute_backend}/{component:?}");
                assert!(
                    results[0]
                        .error
                        .as_ref()
                        .unwrap()
                        .contains("reset rejected")
                );
                assert!(results[1].success, "{compute_backend}/{component:?}");
                assert_eq!(results[1].error, None);
                for (endpoint, result) in endpoints.iter().zip(&results) {
                    assert_eq!(
                        (result.bmc_ip, result.bmc_mac),
                        (endpoint.bmc_ip, endpoint.bmc_mac)
                    );
                    assert_eq!(result.backend_job_id, None);
                    assert_eq!(
                        redfish
                            .actions_since(&before)
                            .for_host(&endpoint.bmc_ip.to_string()),
                        vec![RedfishSimAction::BmcReset(None)]
                    );
                }
            }
            assert!(rms.batch_set_power_state_calls().await.is_empty());
            assert!(
                rms.batch_reset_switch_factory_default_calls()
                    .await
                    .is_empty()
            );
            assert!(
                rms.batch_reset_switch_sdn_factory_default_calls()
                    .await
                    .is_empty()
            );
        }
    }

    #[test]
    fn deserialize_rejects_unknown_backend_names() {
        use serde::Deserialize;
        use serde::de::IntoDeserializer;
        use serde::de::value::{Error as DeError, StrDeserializer};

        let de: StrDeserializer<DeError> = "bogus".into_deserializer();
        assert!(NvSwitchBackend::deserialize(de).is_err());
        let de: StrDeserializer<DeError> = "bogus".into_deserializer();
        assert!(PowerShelfBackend::deserialize(de).is_err());
        let de: StrDeserializer<DeError> = "bogus".into_deserializer();
        assert!(ComputeBackend::deserialize(de).is_err());
    }

    #[tokio::test]
    async fn build_nsm_without_config_returns_error() {
        let config = ComponentManagerConfig {
            nv_switch_backend: NvSwitchBackend::Nsm,
            power_shelf_backend: PowerShelfBackend::Mock,
            compute_tray_backend: ComputeBackend::Mock,
            ..Default::default()
        };

        let err = build_component_manager(
            &config,
            Default::default(),
            None,
            None,
            None,
            None,
            None,
            carbide_instrument::Instrumentation::noop(),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, ComponentManagerError::InvalidArgument(_)));
    }

    #[tokio::test]
    async fn build_psm_without_config_returns_error() {
        let config = ComponentManagerConfig {
            nv_switch_backend: NvSwitchBackend::Mock,
            power_shelf_backend: PowerShelfBackend::Psm,
            compute_tray_backend: ComputeBackend::Mock,
            ..Default::default()
        };

        let err = build_component_manager(
            &config,
            Default::default(),
            None,
            None,
            None,
            None,
            None,
            carbide_instrument::Instrumentation::noop(),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, ComponentManagerError::InvalidArgument(_)));
    }

    // A config that explicitly selects working switch/power-shelf backends but
    // leaves `compute_tray_backend` at its default (now `Rms`) must not be able
    // to silently come up half-configured: RMS validation rejects missing rack
    // profile config before any partial component manager can be built. This
    // keeps the default flip to RMS a deliberate, visible choice.
    #[tokio::test]
    async fn rms_compute_tray_default_requires_rack_profiles() {
        let config = ComponentManagerConfig {
            nv_switch_backend: NvSwitchBackend::Mock,
            power_shelf_backend: PowerShelfBackend::Mock,
            // compute_tray_backend intentionally left at its default.
            ..Default::default()
        };

        assert_eq!(config.compute_tray_backend, ComputeBackend::Rms);

        let err = build_component_manager(
            &config,
            Default::default(),
            None,
            None,
            None,
            None,
            None,
            carbide_instrument::Instrumentation::noop(),
        )
        .await
        .unwrap_err();

        assert!(matches!(
            err,
            ComponentManagerError::InvalidArgument(msg)
                if msg.contains("rack_profiles must contain at least one profile")
        ));
    }

    #[tokio::test]
    async fn build_requires_rack_profiles_for_rms_backend() {
        let config = ComponentManagerConfig {
            nv_switch_backend: NvSwitchBackend::Rms,
            power_shelf_backend: PowerShelfBackend::Mock,
            compute_tray_backend: ComputeBackend::Mock,
            ..Default::default()
        };

        let result = build_component_manager(
            &config,
            Default::default(),
            None,
            None,
            None,
            None,
            None,
            carbide_instrument::Instrumentation::noop(),
        )
        .await;
        let Err(error) = result else {
            panic!("missing RMS rack profiles should be rejected");
        };

        assert_eq!(
            error.to_string(),
            "invalid argument: rack_profiles must contain at least one profile when component_manager uses an RMS backend"
        );
    }

    #[tokio::test]
    async fn build_requires_vendor_for_rms_backend_role() {
        let mut profile = rms_rack_profile();
        profile.rack_capabilities.power_shelf.vendor = None;

        let rack_profiles = rms_rack_profiles(profile);
        let config = ComponentManagerConfig {
            nv_switch_backend: NvSwitchBackend::Mock,
            power_shelf_backend: PowerShelfBackend::Rms,
            compute_tray_backend: ComputeBackend::Mock,
            ..Default::default()
        };

        let result = build_component_manager(
            &config,
            rack_profiles,
            None,
            None,
            None,
            None,
            None,
            carbide_instrument::Instrumentation::noop(),
        )
        .await;
        let Err(error) = result else {
            panic!("missing RMS vendor should be rejected");
        };

        assert_eq!(
            error.to_string(),
            "invalid argument: rack profile NVL72 cannot build RMS power shelf node descriptor: rack profile does not identify an RMS power shelf vendor"
        );
    }
}
