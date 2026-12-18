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

use std::net::SocketAddr;

use ::rpc::forge as rpc;
use ::rpc::model::machine::machine_id::try_parse_machine_id;
use bmc_platform::{IpAddressFamily, LockdownDesiredState};
use carbide_machine_controller::config::MachineStateHandlerSiteConfig;
use carbide_machine_controller::platform_config;
use carbide_redfish::boot_interface::BootInterfaceTarget;
use carbide_utils::none_if_empty::NoneIfEmpty;
use carbide_utils::redfish::BmcAccessInfo;
use carbide_uuid::device::DeviceId;
use carbide_uuid::machine::{HostMachineId, HostMachineIdSubtype, MachineId, MachineInterfaceId};
use db::WithTransaction;
use db::db_read::DbReader;
use db::machine_interface::{MachineInterfaces, find_by_ip};
use mac_address::MacAddress;
use model::expected_entity::ExpectedEntity;
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::{LoadSnapshotOptions, MachineInterfaceSnapshot, ManagedHostState};
use model::machine_boot_interface::{
    BootInterfaceSelectionAuthority, MachineBootInterface, MachineBootInterfaceTarget,
};
use model::site_explorer::{BlueFieldOperatingMode, PreingestionState};
use nv_redfish::resource::ResetType;
use sqlx::PgConnection;
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_machine_id, log_request_data, log_request_data_redacted};
use crate::handlers::utils::{enqueue_boot_interface_reconciliation, resolve_bmc_address};

/// Converts the admin request into the authority used by boot reconciliation.
///
/// An entered MAC is the request's evidence that the operator selected the
/// target. Omitting it reapplies the stored target and must preserve the source
/// and decision time that originally selected it.
fn admin_selection_authority(entered_mac: Option<MacAddress>) -> BootInterfaceSelectionAuthority {
    match entered_mac {
        Some(_) => BootInterfaceSelectionAuthority::Operator,
        None => BootInterfaceSelectionAuthority::Existing,
    }
}

/// Resolves the boot interface an admin Redfish action should target.
///
/// When a machine exists for the endpoint, its persisted desired target
/// decides first. This preserves an operator-selected boot NIC independently
/// from the networking-primary interface. Hosts without persisted intent fall
/// back to the owned-interface and prediction selection the machine-controller
/// uses today; controller convergence to the persisted target is separate.
///
/// A machine with no `machine_interfaces` rows yet (a zero-DPU/NIC-mode
/// machine awaiting its first DHCP lease) resolves from its
/// `predicted_machine_interfaces` instead: the predicted NIC's MAC and
/// recorded Redfish interface id form the same [`MachineBootInterface`] the
/// real row will hold once the lease promotes it. The candidate is chosen by
/// the shared `pick_boot_prediction` -- the declared `ExpectedInterface.primary`
/// (recorded on the prediction), else the sole non-underlay prediction. With
/// several (e.g. a host whose report lists SuperNICs alongside the boot NIC) and
/// none declared primary the boot NIC is unknowable; resolution refuses to guess
/// and the action keeps requiring an explicit MAC, which the matching
/// prediction's recorded id completes. The machine-controller resolves the same
/// way, through the same `pick_boot_prediction`.
///
/// Site-explorer's stored default (`ExploredEndpoint::boot_interface()`)
/// answers only for endpoints no machine owns. An owned machine resolves
/// from its own rows and predictions alone -- when neither offers an
/// unambiguous candidate, there is no target and the action requires an
/// explicit MAC, matching the machine-controller (which never consults the
/// explored default either).
///
/// An explicitly entered MAC is always honored as given, never redirected to
/// another NIC. It is completed to a pair only when the owned rows, then the
/// predictions, offer one unambiguous non-empty interface id. Conflicting
/// owned ids are an ambiguity barrier and never fall through to predictions.
/// A persisted pair for the same MAC is retained rather than degraded to
/// MAC-only.
fn resolve_admin_boot_interface_target(
    stored: Option<MachineBootInterface>,
    desired: Option<&MachineBootInterfaceTarget>,
    candidates: Option<&MachineInterfaces>,
    entered_mac: Option<MacAddress>,
) -> Option<BootInterfaceTarget> {
    let pair_from_candidates = |mac: MacAddress| -> Option<MachineBootInterface> {
        candidates?.boot_interface_for_mac(mac)
    };
    let desired_pair_for = |mac: MacAddress| match desired {
        Some(MachineBootInterfaceTarget::Pair(pair)) if pair.mac_address == mac => {
            Some(pair.clone())
        }
        Some(MachineBootInterfaceTarget::Pair(_))
        | Some(MachineBootInterfaceTarget::MacOnly(_))
        | None => None,
    };
    // Resolution chose `mac`; use its candidate pair when known, or target the
    // MAC alone when no `interface_id` has been captured.
    let target_from_candidates = |mac: MacAddress| -> BootInterfaceTarget {
        pair_from_candidates(mac)
            .map_or(BootInterfaceTarget::MacOnly(mac), BootInterfaceTarget::Pair)
    };

    match entered_mac {
        Some(mac) => Some(
            pair_from_candidates(mac)
                .or_else(|| desired_pair_for(mac))
                .or_else(|| {
                    candidates
                        .is_none()
                        .then(|| stored.filter(|pair| pair.mac_address == mac))
                        .flatten()
                })
                .map_or(BootInterfaceTarget::MacOnly(mac), BootInterfaceTarget::Pair),
        ),
        None => {
            let Some(candidates) = candidates else {
                // No machine owns the endpoint -- the explored default
                // answers, when site-explorer has recorded one.
                return stored.map(BootInterfaceTarget::Pair);
            };
            if let Some(desired) = desired {
                return Some(match desired {
                    // An explicit administrative reapply may refresh the
                    // Redfish ID from the current owned row. Passive Site
                    // Explorer still enriches MAC-only targets. Refreshing an
                    // existing pair's same-MAC ID opens a pending generation
                    // for verification without changing boot source or decision time.
                    MachineBootInterfaceTarget::Pair(pair) => BootInterfaceTarget::Pair(
                        pair_from_candidates(pair.mac_address).unwrap_or_else(|| pair.clone()),
                    ),
                    MachineBootInterfaceTarget::MacOnly(mac_address) => {
                        target_from_candidates(*mac_address)
                    }
                });
            }
            if let Some(picked) = candidates.boot_interface() {
                return Some(target_from_candidates(picked.mac_address));
            }
            // The rows offered no boot candidate: the machine's predicted NICs
            // answer, via the shared `pick_boot_prediction` -- the declared
            // primary, else the sole non-underlay prediction. With several and
            // none declared primary the boot NIC is unknowable, so it returns
            // `None` and the action keeps requiring an explicit MAC.
            if let Some(predicted) = candidates.boot_prediction() {
                return Some(target_from_candidates(predicted.mac_address));
            }
            // An owned machine resolves from its own data alone: no
            // unambiguous candidate means no target, and the action requires
            // an explicit MAC -- never a guess from the explored default.
            None
        }
    }
}

/// Parses the optional admin field after treating whitespace-only input as
/// absent.
fn parse_boot_interface_mac(value: Option<&str>) -> Result<Option<MacAddress>, CarbideError> {
    value
        .map(str::trim)
        .none_if_empty()
        .map(str::parse::<MacAddress>)
        .transpose()
        .map_err(|error| {
            CarbideError::InvalidArgument(format!("invalid boot_interface_mac: {error}"))
        })
}

/// Locks a managed host's desired generation so target resolution and the
/// forced reapply cannot race another desired-state writer.
async fn desired_boot_interface_target(
    txn: &mut PgConnection,
    machine_id: Option<MachineId>,
    entered_mac: Option<MacAddress>,
    bf4_host_pf_alignment_enabled: bool,
) -> Result<Option<MachineBootInterfaceTarget>, CarbideError> {
    let Some(Ok(host_machine_id)) = machine_id.map(HostMachineId::try_from) else {
        return Ok(None);
    };
    let desired = db::machine_desired_boot_interface::lock(txn, &host_machine_id).await?;
    // No-MAC requests may reapply explicit intent, but cannot turn a provisional DPU row into boot
    // authority.
    if bf4_host_pf_alignment_enabled
        && entered_mac.is_none()
        && db::machine::bf4_host_pf_initialization_pending(txn, &host_machine_id).await?
    {
        let query = "SELECT selection_source FROM machine_boot_interfaces WHERE machine_id = $1";
        let selection_source: Option<model::machine_boot_interface::BootInterfaceSelectionSource> =
            sqlx::query_scalar(query)
                .bind(host_machine_id)
                .fetch_optional(&mut *txn)
                .await
                .map_err(|error| db::DatabaseError::query(query, error))?;
        if desired.is_none()
            || !matches!(selection_source,
            Some(model::machine_boot_interface::BootInterfaceSelectionSource::Operator
                | model::machine_boot_interface::BootInterfaceSelectionSource::ExpectedMachine))
        {
            return Err(CarbideError::FailedPrecondition(
                "BF4 host PF initialization is pending; wait for initialization or enter an explicit boot MAC".to_string(),
            ));
        }
    }
    Ok(desired.map(|desired| desired.value))
}

/// Returns whether a confirmed host can start reconciliation immediately.
///
/// Predicted, assigned, and otherwise in-flight hosts keep the new generation
/// pending. An unassigned `Ready` host is safe to wake only when no instance is
/// attached.
async fn boot_interface_reconciliation_eligible(
    txn: &mut PgConnection,
    machine_id: Option<HostMachineId>,
) -> Result<bool, CarbideError> {
    let Some(HostMachineIdSubtype::Stable(machine_id)) =
        machine_id.map(|id| id.host_machine_id_subtype())
    else {
        return Ok(false);
    };
    let machine = db::machine::find_one(&mut *txn, &machine_id, MachineSearchConfig::default())
        .await?
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "machine",
            id: machine_id.to_string(),
        })?;
    if !matches!(machine.current_state(), ManagedHostState::Ready) {
        return Ok(false);
    }

    Ok(db::instance::find_id_by_machine_id(txn, &machine_id)
        .await?
        .is_none())
}

/// Resolves a required declarative target when the endpoint's actual owner is
/// a confirmed or predicted host.
///
/// Once owned, the endpoint cannot fall back to Site Explorer's explored
/// default: missing machine data is an operator-visible error rather than a
/// guess at a stale interface.
fn managed_boot_interface_target(
    machine_id: Option<MachineId>,
    desired: Option<&MachineBootInterfaceTarget>,
    candidates: Option<&MachineInterfaces>,
    entered_mac: Option<MacAddress>,
) -> Result<Option<(HostMachineId, BootInterfaceTarget)>, CarbideError> {
    let Some(Ok(host_machine_id)) = machine_id.map(HostMachineId::try_from) else {
        return Ok(None);
    };
    let target = resolve_admin_boot_interface_target(None, desired, candidates, entered_mac)
        .ok_or_else(|| {
            CarbideError::InvalidArgument(
                "no boot interface available: enter a MAC or explore the host first".to_string(),
            )
        })?;
    Ok(Some((host_machine_id, target)))
}

/// Load what boot-interface resolution selects from, when the BMC endpoint
/// belongs to a (predicted or confirmed) host machine.
///
/// Returns `None` -- meaning resolution falls through to the explored
/// default -- for endpoints with no machine, and for DPU machines, whose own
/// setup runs without a boot-interface target, exactly like the
/// machine-controller path. A host machine always gets `Some`, though both
/// lists can be empty (`find_by_machine_ids` filters BMC rows, so a host
/// whose only discovered interface is its BMC offers no real candidates).
async fn boot_interface_candidates(
    txn: &mut PgConnection,
    machine_id: Option<MachineId>,
) -> Result<Option<MachineInterfaces>, CarbideError> {
    let Some(machine_id) = machine_id.filter(|id| !id.machine_type().is_dpu()) else {
        return Ok(None);
    };
    Ok(Some(MachineInterfaces::load(txn, &machine_id).await?))
}

/// Summarize boot-interface candidates for crate-local integration-style unit tests without
/// exposing the production candidate type or its fields.
#[cfg(test)]
pub(crate) async fn summarize_boot_interface_candidates_for_test(
    txn: &mut PgConnection,
    machine_id: Option<MachineId>,
) -> Result<Option<(bool, bool)>, CarbideError> {
    Ok(boot_interface_candidates(txn, machine_id)
        .await?
        .map(|candidates| {
            (
                candidates
                    .interfaces
                    .iter()
                    .any(|interface| interface.primary_interface),
                candidates.predictions.is_empty(),
            )
        }))
}

/// Map the request's `ResetType` to the `Manager.Reset` type.
/// `Unspecified` maps to `None`, which each vendor resolves to its default
/// (`GracefulRestart` for the standard/switch/power-shelf path, `ForceRestart`
/// for AMI/Viking machine BMCs).
fn map_reset_type(reset_type: rpc::admin_bmc_reset_request::ResetType) -> Option<ResetType> {
    use rpc::admin_bmc_reset_request::ResetType as RpcResetType;
    match reset_type {
        RpcResetType::Unspecified => None,
        RpcResetType::GracefulRestart => Some(ResetType::GracefulRestart),
        RpcResetType::ForceRestart => Some(ResetType::ForceRestart),
    }
}

pub(crate) async fn admin_bmc_reset(
    api: &Api,
    request: Request<rpc::AdminBmcResetRequest>,
) -> Result<Response<rpc::AdminBmcResetResponse>, Status> {
    log_request_data(&request);
    let req = request.into_inner();

    // `reset_type` selects the Redfish `Manager.Reset` action and has no
    // meaning for the ipmitool path, so reject the combination rather than
    // silently ignore the operator's choice.
    let requested_reset_type = req.reset_type();
    if req.use_ipmitool
        && requested_reset_type != rpc::admin_bmc_reset_request::ResetType::Unspecified
    {
        return Err(Status::invalid_argument(
            "reset_type is only supported for the redfish path, not with use_ipmitool",
        ));
    }
    let reset_type = map_reset_type(requested_reset_type);

    // The top-level `machine_id` is deprecated in favor of `device_id`; accept
    // it as sugar for `DeviceId::Machine` but reject setting both.
    #[allow(deprecated)]
    let legacy_machine_id = req.machine_id;
    let device_id = match (req.device_id, legacy_machine_id) {
        (Some(_), Some(_)) => {
            return Err(Status::invalid_argument(
                "machine_id is deprecated; do not combine it with device_id",
            ));
        }
        (Some(device_id), None) => Some(device_id),
        (None, Some(machine_id)) => Some(DeviceId::Machine(try_parse_machine_id(&machine_id)?)),
        (None, None) => None,
    };

    let bmc_endpoint_request = match (req.bmc_endpoint_request, device_id) {
        (Some(_), Some(_)) => {
            return Err(Status::invalid_argument(
                "targets are mutually exclusive: provide exactly one of bmc_endpoint_request or device_id",
            ));
        }
        (None, None) => {
            return Err(Status::invalid_argument(
                "a target is required: provide bmc_endpoint_request or device_id",
            ));
        }
        (Some(endpoint), None) => {
            let (completed, _) =
                validate_and_complete_bmc_endpoint_request(api.pg_pool(), Some(endpoint), None)
                    .await?;
            completed
        }
        (None, Some(DeviceId::Machine(machine_id))) => {
            let (completed, _) =
                validate_and_complete_bmc_endpoint_request(api.pg_pool(), None, Some(machine_id))
                    .await?;
            completed
        }
        (None, Some(DeviceId::Switch(switch_id))) => {
            let row = db::switch::find_switch_endpoints_by_ids(
                api.pg_pool(),
                std::slice::from_ref(&switch_id),
            )
            .await
            .map_err(|e| Status::internal(format!("db error resolving switch BMC endpoint: {e}")))?
            .into_iter()
            .next()
            .ok_or_else(|| {
                Status::not_found(format!(
                    "switch {switch_id} not found or has no resolvable BMC endpoint"
                ))
            })?;
            rpc::BmcEndpointRequest {
                ip_address: row.bmc_ip.to_string(),
                mac_address: Some(row.bmc_mac.to_string()),
            }
        }
        (None, Some(DeviceId::PowerShelf(power_shelf_id))) => {
            let row = db::power_shelf::find_power_shelf_endpoints_by_ids(
                api.pg_pool(),
                std::slice::from_ref(&power_shelf_id),
            )
            .await
            .map_err(|e| {
                Status::internal(format!("db error resolving power shelf PMC endpoint: {e}"))
            })?
            .into_iter()
            .next()
            .ok_or_else(|| {
                Status::not_found(format!(
                    "power shelf {power_shelf_id} not found or has no resolvable PMC endpoint"
                ))
            })?;
            rpc::BmcEndpointRequest {
                ip_address: row.pmc_ip.to_string(),
                mac_address: Some(row.pmc_mac.to_string()),
            }
        }
    };

    let endpoint_address = bmc_endpoint_request.ip_address.clone();

    tracing::info!(
        use_ipmitool = req.use_ipmitool,
        bmc_ip_address = %endpoint_address,
        "Resetting BMC",
    );

    if req.use_ipmitool {
        ipmitool_reset_bmc(api, bmc_endpoint_request).await?;
    } else {
        redfish_reset_bmc(api, bmc_endpoint_request, reset_type).await?;
    }

    tracing::info!(
        use_ipmitool = req.use_ipmitool,
        bmc_ip_address = %endpoint_address,
        "BMC reset request succeeded",
    );

    Ok(Response::new(rpc::AdminBmcResetResponse {}))
}

pub(crate) async fn disable_secure_boot(
    api: &Api,
    request: Request<rpc::BmcEndpointRequest>,
) -> Result<Response<rpc::DisableSecureBootResponse>, Status> {
    log_request_data(&request);
    let req = request.into_inner();

    let (bmc_endpoint_request, _) =
        validate_and_complete_bmc_endpoint_request(api.pg_pool(), Some(req), None).await?;

    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &bmc_endpoint_request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);
    let report = db::explored_endpoints::find_by_ips(&api.database_connection, vec![bmc_addr.ip()])
        .await?
        .into_iter()
        .next()
        .map(|explored| explored.report);

    api.bmc_client
        .disable_secure_boot(bmc_addr, &machine_interface, report.as_ref())
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;

    let endpoint_address = bmc_endpoint_request.ip_address.clone();
    tracing::info!(
        bmc_ip_address = %endpoint_address,
        "Disable secure boot request succeeded",
    );

    Ok(Response::new(rpc::DisableSecureBootResponse {}))
}

pub(crate) async fn lockdown(
    api: &Api,
    request: Request<rpc::LockdownRequest>,
) -> Result<Response<rpc::LockdownResponse>, Status> {
    log_request_data(&request);
    let req = request.into_inner();
    let action = req.action();
    let desired = match action {
        rpc::LockdownAction::Enable => LockdownDesiredState::Enabled,
        rpc::LockdownAction::Disable => LockdownDesiredState::Disabled,
    };

    let (bmc_endpoint_request, _) = validate_and_complete_bmc_endpoint_request(
        api.pg_pool(),
        req.bmc_endpoint_request,
        req.machine_id,
    )
    .await?;

    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &bmc_endpoint_request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);

    let report = db::explored_endpoints::find_by_ips(&api.database_connection, vec![bmc_addr.ip()])
        .await?
        .into_iter()
        .next()
        .map(|explored| explored.report);

    api.bmc_client
        .lockdown(bmc_addr, &machine_interface, report.as_ref(), desired)
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;

    let endpoint_address = bmc_endpoint_request.ip_address.as_str();
    tracing::info!(
        action = ?desired,
        bmc_ip_address = %endpoint_address,
        "lockdown request succeeded",
    );

    Ok(Response::new(rpc::LockdownResponse {}))
}

pub(crate) async fn lockdown_status(
    api: &Api,
    request: Request<rpc::LockdownStatusRequest>,
) -> Result<Response<::rpc::site_explorer::LockdownStatus>, Status> {
    log_request_data(&request);
    let req = request.into_inner();

    let (bmc_endpoint_request, _) = validate_and_complete_bmc_endpoint_request(
        api.pg_pool(),
        req.bmc_endpoint_request,
        req.machine_id,
    )
    .await?;

    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &bmc_endpoint_request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);

    let report = db::explored_endpoints::find_by_ips(&api.database_connection, vec![bmc_addr.ip()])
        .await?
        .into_iter()
        .next()
        .map(|explored| explored.report);

    let response = api
        .bmc_client
        .lockdown_status(bmc_addr, &machine_interface, report.as_ref())
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;

    Ok(Response::new(response.into()))
}

pub(crate) async fn enable_infinite_boot(
    api: &Api,
    request: Request<rpc::EnableInfiniteBootRequest>,
) -> Result<Response<rpc::EnableInfiniteBootResponse>, Status> {
    log_request_data(&request);
    let req = request.into_inner();

    // Note: EnableInfiniteBootRequest uses a string for machine_id instead of a real MachineId, which is wrong.
    let machine_id = req
        .machine_id
        .as_ref()
        .map(|id| try_parse_machine_id(id))
        .transpose()?;

    let (bmc_endpoint_request, _) = validate_and_complete_bmc_endpoint_request(
        api.pg_pool(),
        req.bmc_endpoint_request,
        machine_id,
    )
    .await?;

    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &bmc_endpoint_request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);

    let report =
        db::explored_endpoints::find_report_by_ip(&api.database_connection, bmc_addr.ip()).await?;

    api.bmc_client
        .enable_infinite_boot(bmc_addr, &machine_interface, report.as_ref())
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;

    let endpoint_address = bmc_endpoint_request.ip_address.clone();
    tracing::info!(
        bmc_ip_address = %endpoint_address,
        "Enable infinite boot request succeeded",
    );

    Ok(Response::new(rpc::EnableInfiniteBootResponse {}))
}

pub(crate) async fn is_infinite_boot_enabled(
    api: &Api,
    request: Request<rpc::IsInfiniteBootEnabledRequest>,
) -> Result<Response<rpc::IsInfiniteBootEnabledResponse>, Status> {
    log_request_data(&request);
    let req = request.into_inner();

    // Note: IsInfiniteBootEnabledRequest uses a string for machine_id instead of a real MachineId, which is wrong.
    let machine_id = req
        .machine_id
        .as_ref()
        .map(|id| try_parse_machine_id(id))
        .transpose()?;

    let (bmc_endpoint_request, _) = validate_and_complete_bmc_endpoint_request(
        api.pg_pool(),
        req.bmc_endpoint_request,
        machine_id,
    )
    .await?;

    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &bmc_endpoint_request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);

    let report = db::explored_endpoints::find_by_ips(&api.database_connection, vec![bmc_addr.ip()])
        .await?
        .into_iter()
        .next()
        .map(|explored| explored.report);

    let is_enabled = api
        .bmc_client
        .is_infinite_boot_enabled(bmc_addr, &machine_interface, report.as_ref())
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;

    tracing::info!(
        bmc_ip_address = %bmc_endpoint_request.ip_address,
        is_enabled,
        "Infinite boot status request succeeded",
    );

    Ok(Response::new(rpc::IsInfiniteBootEnabledResponse {
        is_enabled,
    }))
}

pub(crate) async fn reverify_host_boot_configuration(
    txn: &mut PgConnection,
    machine_id: HostMachineId,
) -> Result<Option<bool>, CarbideError> {
    // Maintenance reapplies stored intent without invoking interactive implicit-selection rules.
    let Some(desired) = db::machine_desired_boot_interface::lock(txn, &machine_id).await? else {
        return Ok(None);
    };
    let reconciliation_eligible =
        boot_interface_reconciliation_eligible(txn, Some(machine_id)).await?;
    db::machine_desired_boot_interface::force_reconcile(
        txn,
        &machine_id,
        &desired.value,
        BootInterfaceSelectionAuthority::Existing,
    )
    .await?;
    Ok(Some(reconciliation_eligible))
}

pub(crate) async fn machine_setup(
    api: &Api,
    request: Request<rpc::MachineSetupRequest>,
) -> Result<Response<rpc::MachineSetupResponse>, Status> {
    log_request_data(&request);
    let req = request.into_inner();
    let entered_mac = parse_boot_interface_mac(req.boot_interface_mac.as_deref())?;

    // Note: MachineSetupRequest uses a string for machine_id instead of a real MachineId, which is wrong.
    let machine_id = req
        .machine_id
        .as_ref()
        .map(|id| try_parse_machine_id(id))
        .transpose()?;

    let mut txn = api.txn_begin().await?;

    let (bmc_endpoint_request, owning_machine_id) =
        validate_and_complete_bmc_endpoint_request(&mut txn, req.bmc_endpoint_request, machine_id)
            .await?;
    let desired = desired_boot_interface_target(
        &mut txn,
        owning_machine_id,
        entered_mac,
        api.runtime_config.bf4_host_pf_alignment_enabled,
    )
    .await?;
    let candidates = boot_interface_candidates(&mut txn, owning_machine_id).await?;
    let endpoint_address = &bmc_endpoint_request.ip_address;

    tracing::info!(
        bmc_ip_address = %endpoint_address,
        "Starting machine setup",
    );

    // Unlike a boot-order-only request, machine setup still has useful BIOS
    // work when the managed host has no resolvable boot target.
    let managed_machine_id = owning_machine_id.and_then(|id| HostMachineId::try_from(id).ok());
    let managed_target = managed_machine_id.zip(resolve_admin_boot_interface_target(
        None,
        desired.as_ref(),
        candidates.as_ref(),
        entered_mac,
    ));
    if let Some((machine_id, boot_interface)) = managed_target {
        let reconciliation_eligible =
            boot_interface_reconciliation_eligible(&mut txn, Some(machine_id)).await?;
        let desired = MachineBootInterfaceTarget::from(&boot_interface);
        db::machine_desired_boot_interface::force_reconcile(
            &mut txn,
            &machine_id,
            &desired,
            admin_selection_authority(entered_mac),
        )
        .await?;
        txn.commit().await?;
        enqueue_boot_interface_reconciliation(api, machine_id, reconciliation_eligible).await;

        tracing::info!(
            bmc_ip_address = %endpoint_address,
            "Machine setup request succeeded",
        );
        return Ok(Response::new(rpc::MachineSetupResponse {}));
    }

    txn.commit().await?;

    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &bmc_endpoint_request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);

    let explored =
        db::explored_endpoints::find_by_ips(&api.database_connection, vec![bmc_addr.ip()])
            .await?
            .into_iter()
            .next();
    let boot_interface = resolve_admin_boot_interface_target(
        explored.as_ref().and_then(|ep| ep.boot_interface()),
        desired.as_ref(),
        candidates.as_ref(),
        entered_mac,
    );

    let access = BmcAccessInfo {
        host: bmc_addr.ip().to_string(),
        port: Some(bmc_addr.port()),
        mac_address: bmc_mac_address,
    };
    match api.connect_drivers(&access).await? {
        Some(bmc) => {
            // Like libredfish's `machine_setup` through site-explorer, the RPC
            // applies no site BIOS or BMC manager profiles.
            let site_config = MachineStateHandlerSiteConfig {
                bios_profiles: Default::default(),
                oem_manager_profiles: Default::default(),
                ..api.runtime_config.machine_state_handler_site_config()
            };
            platform_config::apply_through_drivers(
                &bmc,
                &site_config,
                boot_interface.as_ref(),
                IpAddressFamily::Ipv4,
            )
            .await
            .map_err(|e| CarbideError::internal(e.to_string()))?;
        }
        None => {
            api.bmc_client
                .machine_setup(
                    bmc_addr,
                    &machine_interface,
                    explored.as_ref().map(|ep| &ep.report),
                    boot_interface.as_ref(),
                )
                .await
                .map_err(|e| CarbideError::internal(e.to_string()))?;
        }
    }

    tracing::info!(
        bmc_ip_address = %endpoint_address,
        "Machine setup request succeeded",
    );

    Ok(Response::new(rpc::MachineSetupResponse {}))
}

pub(crate) async fn set_dpu_first_boot_order(
    api: &Api,
    request: Request<rpc::SetDpuFirstBootOrderRequest>,
) -> Result<Response<rpc::SetDpuFirstBootOrderResponse>, Status> {
    log_request_data(&request);
    let req = request.into_inner();
    let entered_mac = parse_boot_interface_mac(req.boot_interface_mac.as_deref())?;

    // Note: SetDpuFirstBootOrderRequest uses a string for machine_id instead of a real MachineId, which is wrong.
    let machine_id = req
        .machine_id
        .as_ref()
        .map(|id| try_parse_machine_id(id))
        .transpose()?;

    let mut txn = api.txn_begin().await?;

    let (bmc_endpoint_request, owning_machine_id) =
        validate_and_complete_bmc_endpoint_request(&mut txn, req.bmc_endpoint_request, machine_id)
            .await?;
    let desired = desired_boot_interface_target(
        &mut txn,
        owning_machine_id,
        entered_mac,
        api.runtime_config.bf4_host_pf_alignment_enabled,
    )
    .await?;
    let candidates = boot_interface_candidates(&mut txn, owning_machine_id).await?;
    let endpoint_address = &bmc_endpoint_request.ip_address;

    tracing::info!(
        bmc_ip_address = %endpoint_address,
        "Setting DPU first in boot order",
    );

    if let Some((machine_id, boot_interface)) = managed_boot_interface_target(
        owning_machine_id,
        desired.as_ref(),
        candidates.as_ref(),
        entered_mac,
    )? {
        let reconciliation_eligible =
            boot_interface_reconciliation_eligible(&mut txn, Some(machine_id)).await?;
        let desired = MachineBootInterfaceTarget::from(&boot_interface);
        db::machine_desired_boot_interface::force_reconcile(
            &mut txn,
            &machine_id,
            &desired,
            admin_selection_authority(entered_mac),
        )
        .await?;
        txn.commit().await?;
        enqueue_boot_interface_reconciliation(api, machine_id, reconciliation_eligible).await;

        tracing::info!(
            bmc_ip_address = %endpoint_address,
            "Set DPU first in boot order request succeeded",
        );
        return Ok(Response::new(rpc::SetDpuFirstBootOrderResponse {}));
    }

    txn.commit().await?;

    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &bmc_endpoint_request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);

    let stored = db::explored_endpoints::find_by_ips(&api.database_connection, vec![bmc_addr.ip()])
        .await?
        .into_iter()
        .next()
        .and_then(|ep| ep.boot_interface());
    let boot_interface = resolve_admin_boot_interface_target(
        stored,
        desired.as_ref(),
        candidates.as_ref(),
        entered_mac,
    )
    .ok_or_else(|| {
        CarbideError::InvalidArgument(
            "no boot interface available: enter a MAC or explore the host first".to_string(),
        )
    })?;

    let access = BmcAccessInfo {
        host: bmc_addr.ip().to_string(),
        port: Some(bmc_addr.port()),
        mac_address: bmc_mac_address,
    };
    match api.connect_drivers(&access).await? {
        Some(bmc) => {
            platform_config::configure_boot_order_through_drivers(
                &bmc,
                &boot_interface,
                IpAddressFamily::Ipv4,
            )
            .await
            .map_err(|e| CarbideError::internal(e.to_string()))?;
        }
        None => {
            api.bmc_client
                .set_boot_order_dpu_first(bmc_addr, &machine_interface, &boot_interface)
                .await
                .map_err(|e| CarbideError::internal(e.to_string()))?;
        }
    }

    tracing::info!(
        bmc_ip_address = %endpoint_address,
        "Set DPU first in boot order request succeeded",
    );

    Ok(Response::new(rpc::SetDpuFirstBootOrderResponse {}))
}

pub(crate) async fn admin_power_control(
    api: &Api,
    request: Request<rpc::AdminPowerControlRequest>,
) -> Result<Response<rpc::AdminPowerControlResponse>, Status> {
    log_request_data(&request);
    let req = request.into_inner();

    // Note: AdminPowerControlRequest uses a string for machine_id instead of a real MachineId, which is wrong.
    let machine_id = req
        .machine_id
        .as_ref()
        .map(|id| try_parse_machine_id(id))
        .transpose()?;

    let action = req.action();

    let machine_selector = machine_id.filter(|_| req.bmc_endpoint_request.is_none());
    let mut txn = api.txn_begin().await?;
    db::set_read_only_snapshot(&mut txn).await?;
    let target = resolve_bmc_endpoint(txn.as_mut(), req.bmc_endpoint_request, machine_id).await?;
    let host = target.owning_host(txn.as_mut()).await?;
    txn.commit().await?;

    let action = match action {
        rpc::admin_power_control_request::SystemPowerControl::On => ResetType::On,
        rpc::admin_power_control_request::SystemPowerControl::GracefulShutdown => {
            ResetType::GracefulShutdown
        }
        rpc::admin_power_control_request::SystemPowerControl::ForceOff => ResetType::ForceOff,
        rpc::admin_power_control_request::SystemPowerControl::GracefulRestart => {
            ResetType::GracefulRestart
        }
        rpc::admin_power_control_request::SystemPowerControl::ForceRestart => {
            ResetType::ForceRestart
        }
        rpc::admin_power_control_request::SystemPowerControl::AcPowercycle => {
            ResetType::FullPowerCycle
        }
    };

    let mut msg: Option<String> = None;
    if let Some(machine_id) = target.machine_id() {
        let power_manager_enabled = api.runtime_config.power_manager_options.enabled;
        if power_manager_enabled {
            let snapshot = db::managed_host::load_snapshot(
                &mut api.db_reader(),
                &machine_id,
                LoadSnapshotOptions {
                    include_history: true,
                    include_instance_data: false,
                    host_health_config: api.runtime_config.host_health,
                },
            )
            .await?
            .ok_or_else(|| CarbideError::NotFoundError {
                kind: "machine",
                id: machine_id.to_string(),
            })?;

            if let Some(power_state) = snapshot
                .host_snapshot
                .status
                .power_options
                .map(|x| x.desired_power_state)
                && power_state == model::power_manager::PowerState::On
                && action == ResetType::ForceOff
            {
                msg = Some(
                        "!!WARNING!! Desired power state for the host is set as On while the requested action is Off. Carbide will attempt to bring the host online after some time.".to_string(),
                    )
            }
        }
    }

    let (address, mac) = resolve_bmc_interface(api, &target.request).await?;
    let interface = MachineInterfaceSnapshot::mock_with_mac(mac);
    let report = db::explored_endpoints::find_by_ips(api.pg_pool(), vec![address.ip()])
        .await?
        .into_iter()
        .next()
        .map(|endpoint| endpoint.report);
    let prepared = api
        .bmc_client
        .prepare_redfish_power_control(address, &interface, report.as_ref(), action)
        .await
        .map_err(|error| CarbideError::internal(error.to_string()))?;

    // While Core prepared the client, the endpoint or DPU could have moved or the
    // host could have started conflicting work. This snapshot authorizes invocation
    // of the prepared backend, without reserving later hardware or proxy operations.
    let mut txn = api.txn_begin().await?;
    db::set_read_only_snapshot(&mut txn).await?;
    let changed = || {
        CarbideError::FailedPrecondition(format!(
            "administrator power target {address} changed during client preparation"
        ))
    };
    if !target
        .still_matches(txn.as_mut(), machine_selector, address, mac)
        .await?
    {
        return Err(changed().into());
    }
    if target.owning_host(txn.as_mut()).await? != host {
        return Err(changed().into());
    }
    if prepared.ipmi_port.is_some() {
        let current = db::explored_endpoints::find_by_ips(txn.as_mut(), vec![address.ip()])
            .await
            .map_err(CarbideError::from)?;
        if !prepared.matches_ipmi_report(current.first().map(|endpoint| &endpoint.report)) {
            return Err(changed().into());
        }
    }
    if let Some(host) = host {
        db::hardware_dispatch::check_admin_power(txn.as_mut(), host)
            .await
            .map_err(CarbideError::from)?;
    }
    txn.commit().await?;
    prepared
        .send
        .await
        .map_err(|error| CarbideError::internal(error.to_string()))?;

    Ok(Response::new(rpc::AdminPowerControlResponse { msg }))
}

// Ad-hoc BMC exploration
pub(crate) async fn explore(
    api: &Api,
    request: tonic::Request<rpc::BmcEndpointRequest>,
) -> Result<Response<::rpc::site_explorer::EndpointExplorationReport>, Status> {
    log_request_data(&request);
    let req = request.into_inner();
    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &req).await?;

    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);

    // TODO(chet): Track down Vinod's Jira to optimize code for
    // existing sites where there is no nvswitch or power shelf.
    let expected = if let Some(expected_machine) =
        crate::handlers::expected_machine::query(api, bmc_mac_address).await?
    {
        Some(ExpectedEntity::Machine(expected_machine))
    } else if let Some(expected_switch) =
        crate::handlers::expected_switch::query(api, bmc_mac_address).await?
    {
        Some(ExpectedEntity::Switch(expected_switch))
    } else {
        crate::handlers::expected_power_shelf::query(api, bmc_mac_address)
            .await?
            .map(ExpectedEntity::PowerShelf)
    };

    // Use the same stored boot-interface target as periodic exploration.
    let boot_interface = db::explored_endpoints::find_by_ips(api.pg_pool(), vec![bmc_addr.ip()])
        .await?
        .first()
        .and_then(|ep| ep.boot_interface_target())
        .map(Into::into);

    let report = api
        .endpoint_explorer
        .explore_endpoint(
            bmc_addr,
            &machine_interface,
            expected.as_ref(),
            None,
            boot_interface.as_ref(),
            IpAddressFamily::Ipv4,
            carbide_site_explorer::EndpointCredentials {
                planned_root: None,
                load_sitewide: Box::new(|| api.endpoint_explorer.load_sitewide_bmc_password()),
            },
        )
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;

    Ok(tonic::Response::new(report.into()))
}

async fn redfish_reset_bmc(
    api: &Api,
    request: rpc::BmcEndpointRequest,
    reset_type: Option<ResetType>,
) -> Result<Response<()>, Status> {
    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);
    let report = db::explored_endpoints::find_by_ips(&api.database_connection, vec![bmc_addr.ip()])
        .await?
        .into_iter()
        .next()
        .map(|explored| explored.report);

    api.bmc_client
        .redfish_reset_bmc(bmc_addr, &machine_interface, report.as_ref(), reset_type)
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;

    Ok(Response::new(()))
}

async fn ipmitool_reset_bmc(
    api: &Api,
    request: rpc::BmcEndpointRequest,
) -> Result<Response<()>, Status> {
    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);

    api.bmc_client
        .ipmitool_reset_bmc(bmc_addr, &machine_interface)
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;

    Ok(Response::new(()))
}

pub(crate) async fn bmc_credential_status(
    api: &Api,
    request: tonic::Request<rpc::BmcEndpointRequest>,
) -> Result<Response<rpc::BmcCredentialStatusResponse>, Status> {
    log_request_data(&request);
    let req = request.into_inner();
    let (_bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &req).await?;

    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);
    let have_credentials = api.bmc_client.have_credentials(&machine_interface).await;

    Ok(Response::new(rpc::BmcCredentialStatusResponse {
        have_credentials,
    }))
}

pub(crate) async fn copy_bfb_to_dpu_rshim(
    api: &Api,
    request: Request<rpc::CopyBfbToDpuRshimRequest>,
) -> Result<Response<()>, Status> {
    log_request_data(&request);
    let req = request.into_inner();

    let bmc_request = req
        .ssh_request
        .as_ref()
        .ok_or(CarbideError::MissingArgument("ssh_request"))?
        .endpoint_request
        .as_ref()
        .ok_or(CarbideError::MissingArgument("bmc_endpoint_request"))?;
    let ip_str = &bmc_request.ip_address;
    let dpu_ip: std::net::IpAddr = ip_str
        .parse()
        .map_err(|_| CarbideError::InvalidArgument(format!("invalid DPU IP: {ip_str}")))?;
    let requested_mac = bmc_request
        .mac_address
        .as_deref()
        .map(str::parse::<MacAddress>)
        .transpose()
        .map_err(|_| CarbideError::InvalidArgument("invalid DPU BMC MAC address".to_string()))?;

    if req.host_bmc_ip.is_empty() {
        return Err(CarbideError::MissingArgument("host_bmc_ip").into());
    }
    let host_bmc_ip: std::net::IpAddr = req.host_bmc_ip.parse().map_err(|_| {
        CarbideError::InvalidArgument(format!("invalid host BMC IP: {}", req.host_bmc_ip))
    })?;

    let pre_copy_powercycle = req.pre_copy_powercycle;

    let dpu_in_managed_host =
        carbide_site_explorer::is_endpoint_in_managed_host(dpu_ip, &api.database_connection)
            .await
            .map_err(|e| CarbideError::internal(e.to_string()))?;
    if dpu_in_managed_host {
        return Err(CarbideError::InvalidArgument(format!(
            "cannot trigger BFB recovery: DPU {dpu_ip} is already ingested. \
             force-delete the managed host first",
        ))
        .into());
    }

    let dpu_endpoints = db::explored_endpoints::find_by_ips(&api.database_connection, vec![dpu_ip])
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;
    let dpu_endpoint = dpu_endpoints
        .first()
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "explored_endpoint",
            id: dpu_ip.to_string(),
        })?;

    // If the DPU is in NIC mode, don't allow operators to copy_bfb_to_dpu_rshim
    // at all to begin with. While the rshim + copy part will technically
    // work, the problem is there's no ARM OS to actually reboot into. The
    // BFB preingestion flow will work its way through the states, and then
    // wait for the ARM OS to come up, which it never will. Waiting will
    // eventually, time out (SLA), and then the host will mark as failed.
    if dpu_endpoint.report.bluefield_operating_mode() == Some(BlueFieldOperatingMode::Nic) {
        return Err(CarbideError::InvalidArgument(format!(
            "cannot trigger BFB recovery: DPU {dpu_ip} is in NIC mode. \
             ensure the host's resolved DPU policy is `manage` \
             (update it with `--dpu-policy manage` and adjust the site policy as needed) \
             and wait for site-explorer to reconcile the DPU back to \
             DPU mode before retrying",
        ))
        .into());
    }

    match &dpu_endpoint.preingestion_state {
        PreingestionState::Initial
        | PreingestionState::Complete
        | PreingestionState::Failed { .. } => {}
        other => {
            return Err(CarbideError::InvalidArgument(format!(
                "cannot trigger BFB recovery: DPU endpoint is in state {other:?}. \
                 wait for it to complete or fail first",
            ))
            .into());
        }
    }

    {
        let host_endpoints =
            db::explored_endpoints::find_by_ips(&api.database_connection, vec![host_bmc_ip])
                .await
                .map_err(|e| CarbideError::internal(e.to_string()))?;
        let host_ep = host_endpoints
            .first()
            .ok_or_else(|| CarbideError::NotFoundError {
                kind: "explored_endpoint",
                id: host_bmc_ip.to_string(),
            })?;
        match &host_ep.preingestion_state {
            PreingestionState::Complete | PreingestionState::Failed { .. } => {}
            other => {
                return Err(CarbideError::InvalidArgument(format!(
                    "cannot power-cycle host: host {host_bmc_ip} is in state {other:?}. \
                     retry after host preingestion completes",
                ))
                .into());
            }
        }
    }

    api.with_txn(|txn| {
        Box::pin(async move {
            // Addresses are unique across interfaces. Bind recovery to the
            // resolved identity even when the caller omits the MAC constraint.
            let interface = find_by_ip(&mut **txn, dpu_ip).await?.ok_or_else(|| {
                CarbideError::InvalidArgument(format!(
                    "cannot trigger BFB recovery: no machine interface for DPU {dpu_ip}"
                ))
            })?;
            if let Some(mac) = requested_mac
                && mac != interface.mac_address
            {
                return Err(CarbideError::InvalidArgument(format!(
                    "DPU BMC MAC {mac} does not match {} assigned to {dpu_ip}",
                    interface.mac_address,
                )));
            }

            db::explored_endpoints::set_preingestion_bfb_recovery_needed(
                dpu_ip,
                "Triggered via CLI".to_string(),
                host_bmc_ip,
                pre_copy_powercycle,
                Some(interface.mac_address),
                txn,
            )
            .await?;

            // Pause site explorer remediation on the host so it doesn't
            // issue BMC resets during the power-cycle phases.
            db::explored_endpoints::set_pause_remediation(host_bmc_ip, true, txn).await?;

            Ok::<(), CarbideError>(())
        })
    })
    .await
    .map_err(|e| CarbideError::internal(e.to_string()))??;

    Ok(Response::new(()))
}

pub(super) async fn resolve_bmc_interface(
    api: &Api,
    request: &rpc::BmcEndpointRequest,
) -> Result<(SocketAddr, MacAddress), Status> {
    let bmc_addr = resolve_bmc_address(&request.ip_address).await?;

    let bmc_mac_address: MacAddress;
    if let Some(mac_str) = &request.mac_address {
        bmc_mac_address = mac_str.parse::<MacAddress>().map_err(CarbideError::from)?;
    } else if let Some(bmc_machine_interface) =
        find_by_ip(&api.database_connection, bmc_addr.ip()).await?
    {
        bmc_mac_address = bmc_machine_interface.mac_address;
    } else {
        return Err(CarbideError::InvalidArgument(format!(
            "could not find a mac address for the specified IP: {request:#?}"
        ))
        .into());
    };

    Ok((bmc_addr, bmc_mac_address))
}

// Never Debug-format this request: it contains a plaintext BMC account password.
// Record only fixed, non-content-bearing targeting metadata in the request span.
fn record_create_bmc_user_request(request: &Request<rpc::CreateBmcUserRequest>) {
    let req = request.get_ref();
    log_request_data_redacted(format!(
        "CreateBmcUserRequest {{ bmc_endpoint_request_present: {}, machine_id_present: {}, create_username_present: {}, create_password: <redacted>, create_role_id_present: {} }}",
        req.bmc_endpoint_request.is_some(),
        req.machine_id.is_some(),
        !req.create_username.is_empty(),
        req.create_role_id.is_some(),
    ));
}

pub(crate) async fn create_bmc_user(
    api: &Api,
    request: Request<rpc::CreateBmcUserRequest>,
) -> Result<Response<rpc::CreateBmcUserResponse>, Status> {
    record_create_bmc_user_request(&request);
    let req = request.into_inner();

    // Note: CreateBmcUserRequest uses a string for machine_id instead of a real MachineId, which is wrong.
    let machine_id = req
        .machine_id
        .as_ref()
        .map(|id| try_parse_machine_id(id))
        .transpose()?;

    let (bmc_endpoint_request, _) = validate_and_complete_bmc_endpoint_request(
        api.pg_pool(),
        req.bmc_endpoint_request,
        machine_id,
    )
    .await?;

    let endpoint_address = &bmc_endpoint_request.ip_address;

    let role = match req
        .create_role_id
        .as_deref()
        .unwrap_or("Administrator")
        .to_lowercase()
        .as_str()
    {
        "operator" => "Operator",
        "readonly" => "ReadOnly",
        "noaccess" => "NoAccess",
        _ => "Administrator",
    };

    tracing::info!(
        username = %req.create_username,
        role = %role,
        bmc_ip_address = %endpoint_address,
        "Creating BMC user",
    );

    do_create_bmc_user(
        api,
        &bmc_endpoint_request,
        &req.create_username,
        &req.create_password,
        role,
    )
    .await?;

    tracing::info!(
        username = %req.create_username,
        role = %role,
        bmc_ip_address = %endpoint_address,
        "Successfully created BMC user",
    );

    Ok(Response::new(rpc::CreateBmcUserResponse {}))
}

pub(crate) async fn delete_bmc_user(
    api: &Api,
    request: Request<rpc::DeleteBmcUserRequest>,
) -> Result<Response<rpc::DeleteBmcUserResponse>, Status> {
    log_request_data(&request);
    let req = request.into_inner();

    // Note: DeleteBmcUserRequest uses a string for machine_id instead of a real MachineId, which is wrong.
    let machine_id = req
        .machine_id
        .as_ref()
        .map(|id| try_parse_machine_id(id))
        .transpose()?;

    let (bmc_endpoint_request, _) = validate_and_complete_bmc_endpoint_request(
        api.pg_pool(),
        req.bmc_endpoint_request,
        machine_id,
    )
    .await?;

    let endpoint_address = &bmc_endpoint_request.ip_address;

    tracing::info!(
        username = %req.delete_username,
        bmc_ip_address = %endpoint_address,
        "Deleting BMC user",
    );

    do_delete_bmc_user(api, &bmc_endpoint_request, &req.delete_username).await?;

    tracing::info!(
        username = %req.delete_username,
        bmc_ip_address = %endpoint_address,
        "Successfully deleted BMC user",
    );

    Ok(Response::new(rpc::DeleteBmcUserResponse {}))
}

pub(crate) async fn set_bmc_root_password(
    api: &Api,
    request: Request<rpc::SetBmcRootPasswordRequest>,
) -> Result<Response<rpc::SetBmcRootPasswordResponse>, Status> {
    // Redact: the request carries the plaintext BMC root password. Log only the
    // non-secret targeting fields.
    {
        let r = request.get_ref();
        log_request_data_redacted(format!(
            "SetBmcRootPasswordRequest {{ bmc_endpoint_request: {:?}, machine_id: {:?}, new_password: <redacted> }}",
            r.bmc_endpoint_request, r.machine_id,
        ));
    }
    let req = request.into_inner();

    let machine_id = req
        .machine_id
        .as_ref()
        .map(|id| try_parse_machine_id(id))
        .transpose()?;

    let (bmc_endpoint_request, _) = validate_and_complete_bmc_endpoint_request(
        api.pg_pool(),
        req.bmc_endpoint_request,
        machine_id,
    )
    .await?;

    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &bmc_endpoint_request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);
    let report =
        db::explored_endpoints::find_report_by_ip(&api.database_connection, bmc_addr.ip()).await?;

    tracing::info!(bmc_address = %bmc_addr, "Setting BMC root password");

    api.bmc_client
        .set_bmc_root_password(
            bmc_addr,
            &machine_interface,
            report.as_ref(),
            &req.new_password,
        )
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;

    tracing::info!(bmc_address = %bmc_addr, "Successfully set BMC root password");

    Ok(Response::new(rpc::SetBmcRootPasswordResponse {}))
}

pub(crate) async fn probe_bmc_vendor(
    api: &Api,
    request: Request<rpc::ProbeBmcVendorRequest>,
) -> Result<Response<rpc::ProbeBmcVendorResponse>, Status> {
    log_request_data(&request);
    let req = request.into_inner();

    let machine_id = req
        .machine_id
        .as_ref()
        .map(|id| try_parse_machine_id(id))
        .transpose()?;

    let (bmc_endpoint_request, _) = validate_and_complete_bmc_endpoint_request(
        api.pg_pool(),
        req.bmc_endpoint_request,
        machine_id,
    )
    .await?;

    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, &bmc_endpoint_request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);

    let vendor = api
        .bmc_client
        .probe_bmc_vendor(bmc_addr, &machine_interface)
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;

    tracing::info!(bmc_address = %bmc_addr, %vendor, "Probed BMC vendor");

    Ok(Response::new(rpc::ProbeBmcVendorResponse { vendor }))
}

async fn do_create_bmc_user(
    api: &Api,
    request: &rpc::BmcEndpointRequest,
    create_username: &str,
    create_password: &str,
    create_role_id: &str,
) -> Result<Response<()>, Status> {
    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);
    let report =
        db::explored_endpoints::find_report_by_ip(&api.database_connection, bmc_addr.ip()).await?;

    api.bmc_client
        .create_bmc_user(
            bmc_addr,
            &machine_interface,
            report.as_ref(),
            create_username,
            create_password,
            create_role_id,
        )
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;

    Ok(Response::new(()))
}

async fn do_delete_bmc_user(
    api: &Api,
    request: &rpc::BmcEndpointRequest,
    delete_user: &str,
) -> Result<Response<()>, Status> {
    let (bmc_addr, bmc_mac_address) = resolve_bmc_interface(api, request).await?;
    let machine_interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);
    let report =
        db::explored_endpoints::find_report_by_ip(&api.database_connection, bmc_addr.ip()).await?;

    api.bmc_client
        .delete_bmc_user(bmc_addr, &machine_interface, report.as_ref(), delete_user)
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?;

    Ok(Response::new(()))
}

/// Accepts an optional partial or complete BmcEndpointRequest and optional machine ID and returns a complete and valid BmcEndpointRequest.
///
/// * `bmc_endpoint_request` - Optional BmcEndpointRequest.  Can supply _only_ ip_address or all fields.
/// * `machine_id`           - Optional machine ID that can be used to build a new BmcEndpointRequest.
pub(super) async fn validate_and_complete_bmc_endpoint_request(
    db: impl DbReader<'_>,
    bmc_endpoint_request: Option<rpc::BmcEndpointRequest>,
    machine_id: Option<MachineId>,
) -> Result<(rpc::BmcEndpointRequest, Option<MachineId>), CarbideError> {
    let target = resolve_bmc_endpoint(db, bmc_endpoint_request, machine_id).await?;
    let machine_id = target.machine_id();
    Ok((target.request, machine_id))
}

struct ResolvedBmcEndpoint {
    request: rpc::BmcEndpointRequest,
    interface_id: Option<MachineInterfaceId>,
    device_id: Option<DeviceId>,
}

impl ResolvedBmcEndpoint {
    fn machine_id(&self) -> Option<MachineId> {
        match self.device_id {
            Some(DeviceId::Machine(id)) => Some(id),
            _ => None,
        }
    }

    fn interface_device(interface: &MachineInterfaceSnapshot) -> Option<DeviceId> {
        interface
            .machine_id
            .map(DeviceId::Machine)
            .or_else(|| interface.switch_id.map(DeviceId::Switch))
            .or_else(|| interface.power_shelf_id.map(DeviceId::PowerShelf))
    }

    /// Re-read the original selector without recording a replacement on the request span.
    /// Missing routing fields now mean a formerly valid target went away.
    async fn still_matches(
        &self,
        db: impl DbReader<'_>,
        machine_selector: Option<MachineId>,
        address: SocketAddr,
        mac: MacAddress,
    ) -> Result<bool, CarbideError> {
        if let Some(machine_id) = machine_selector {
            return Ok(db::machine::find_one(db, &machine_id, Default::default())
                .await?
                .is_some_and(|machine| {
                    let bmc = &machine.status.bmc_info;
                    bmc.machine_interface_id == self.interface_id
                        && bmc.ip == Some(address.ip())
                        && bmc.mac == Some(mac)
                }));
        }
        Ok(db::machine_interface::find_by_ip(db, address.ip())
            .await?
            .is_some_and(|interface| {
                self.interface_id == Some(interface.id)
                    && self.device_id == Self::interface_device(&interface)
                    && interface.mac_address == mac
            }))
    }

    async fn owning_host(
        &self,
        db: impl DbReader<'_>,
    ) -> Result<Option<HostMachineId>, CarbideError> {
        match self.machine_id() {
            Some(id) => Ok(db::hardware_dispatch::owning_host(db, id).await?),
            None => Ok(None),
        }
    }
}

async fn resolve_bmc_endpoint(
    db: impl DbReader<'_>,
    bmc_endpoint_request: Option<rpc::BmcEndpointRequest>,
    machine_id: Option<MachineId>,
) -> Result<ResolvedBmcEndpoint, CarbideError> {
    match (bmc_endpoint_request, machine_id) {
        (Some(bmc_endpoint_request), _) => {
            let parsed_ip = bmc_endpoint_request.ip_address.parse().map_err(|e| {
                CarbideError::InvalidArgument(format!(
                    "invalid ip_address {:?}: {e}",
                    bmc_endpoint_request.ip_address
                ))
            })?;
            trace_propagation::MachineTraceAttributes {
                bmc_ip: Some(parsed_ip),
                ..Default::default()
            }
            .record_on(&tracing::Span::current());
            let interface = db::machine_interface::find_by_ip(db, parsed_ip)
                .await?
                .ok_or_else(|| CarbideError::NotFoundError {
                    kind: "machine_interface",
                    id: bmc_endpoint_request.ip_address.clone(),
                })?;

            let bmc_mac = match bmc_endpoint_request.mac_address {
                // No MAC in the request, use the interface MAC
                None => interface.mac_address.to_string(),

                // MAC passed in the request, check if it matches the interface MAC
                Some(request_mac) => {
                    let parsed_mac = request_mac
                        .parse::<MacAddress>()
                        .map_err(|e| CarbideError::InvalidArgument(e.to_string()))?;

                    if parsed_mac != interface.mac_address {
                        return Err(CarbideError::BmcMacIpMismatch {
                            requested_ip: bmc_endpoint_request.ip_address.clone(),
                            requested_mac: request_mac,
                            found_mac: interface.mac_address.to_string(),
                        });
                    }

                    request_mac
                }
            };

            if let Some(machine_id) = interface.machine_id {
                log_machine_id(&machine_id);
            }
            Ok(ResolvedBmcEndpoint {
                request: rpc::BmcEndpointRequest {
                    ip_address: bmc_endpoint_request.ip_address,
                    mac_address: Some(bmc_mac),
                },
                interface_id: Some(interface.id),
                device_id: ResolvedBmcEndpoint::interface_device(&interface),
            })
        }
        // User provided machine_id
        (_, Some(machine_id)) => {
            log_machine_id(&machine_id);

            let machine = db::machine::find_one(db, &machine_id, MachineSearchConfig::default())
                .await?
                .ok_or_else(|| CarbideError::NotFoundError {
                    kind: "machine",
                    id: machine_id.to_string(),
                })?;

            crate::api::log_machine_snapshot(&machine);
            let bmc_ip = machine.status.bmc_info.ip.as_ref().ok_or_else(|| {
                CarbideError::internal(format!(
                    "machine found for {machine_id} but BMC IP is missing"
                ))
            })?;

            let bmc_mac_address = machine.status.bmc_info.mac.ok_or_else(|| {
                CarbideError::internal(format!("BMC endpoint for {bmc_ip} ({machine_id}) found but does not have associated MAC"))
            })?;

            Ok(ResolvedBmcEndpoint {
                request: rpc::BmcEndpointRequest {
                    ip_address: bmc_ip.to_string(),
                    mac_address: Some(bmc_mac_address.to_string()),
                },
                interface_id: machine.status.bmc_info.machine_interface_id,
                device_id: Some(DeviceId::Machine(machine_id)),
            })
        }

        _ => Err(CarbideError::InvalidArgument(
            "provide either machine_id or BmcEndpointRequest with at least ip_address".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;
    use model::network_segment::NetworkSegmentType;
    use model::predicted_machine_interface::PredictedMachineInterface;

    use super::*;

    #[test]
    fn create_bmc_user_request_redaction() {
        use tracing_subscriber::prelude::*;

        use crate::logging::stream::{LogStream, LogStreamLayer};

        // The actual span recorder is exercised without invoking the handler,
        // which would access the database and BMC. No real credentials are used.
        const CANARY: &str = "nico-test-canary-6358-not-a-secret";
        let request = Request::new(rpc::CreateBmcUserRequest {
            bmc_endpoint_request: None,
            machine_id: Some(CANARY.to_string()),
            create_username: CANARY.to_string(),
            create_password: CANARY.to_string(),
            create_role_id: Some(CANARY.to_string()),
        });
        let stream = LogStream::new(16, 64 * 1024);
        let subscriber = tracing_subscriber::registry().with(LogStreamLayer::new(stream.clone()));
        tracing::subscriber::with_default(subscriber, || {
            let span =
                tracing::info_span!("create_bmc_user_request", request = tracing::field::Empty);
            let _entered = span.enter();
            record_create_bmc_user_request(&request);
        });
        let summaries = stream.latest(10);
        assert_eq!(summaries.len(), 1);
        let summary = &summaries[0];
        assert_eq!(summary.level, "SPAN");
        let recorded = summary
            .fields
            .get("request")
            .expect("request field recorded");
        assert!(recorded.contains("create_password: <redacted>"));
        assert!(recorded.contains("machine_id_present: true"));
        assert!(recorded.contains("bmc_endpoint_request_present: false"));
        assert!(!recorded.contains(CANARY));
    }

    fn row(mac: &str, primary: bool, boot_interface_id: Option<&str>) -> MachineInterfaceSnapshot {
        let mut row = MachineInterfaceSnapshot::mock_with_mac(mac.parse().unwrap());
        row.primary_interface = primary;
        row.boot_interface_id = boot_interface_id.map(String::from);
        row
    }

    // `Unspecified` defers to the per-vendor default (None); the explicit types
    // map one-to-one onto the `Manager.Reset` type.
    #[test]
    fn reset_type_maps_to_manager_reset_type() {
        use super::rpc::admin_bmc_reset_request::ResetType as RpcResetType;

        value_scenarios!(run = |reset_type: RpcResetType| { map_reset_type(reset_type) };
            "unspecified defers to the vendor default" {
                RpcResetType::Unspecified => None,
            }

            "graceful maps to GracefulRestart" {
                RpcResetType::GracefulRestart => Some(ResetType::GracefulRestart),
            }

            "force maps to ForceRestart" {
                RpcResetType::ForceRestart => Some(ResetType::ForceRestart),
            }
        );
    }

    fn predicted(mac: &str, boot_interface_id: Option<&str>) -> PredictedMachineInterface {
        PredictedMachineInterface {
            id: uuid::Uuid::nil(),
            // Any valid machine id -- the resolver never reads it.
            machine_id: "fm100ds27v4uuq7sgs4gsjummskt0b3tedugtpevjrbfh6su081n9jufcq0"
                .parse()
                .unwrap(),
            mac_address: mac.parse().unwrap(),
            expected_network_segment_type: NetworkSegmentType::HostInband,
            boot_interface_id: boot_interface_id.map(String::from),
            primary_interface: false,
        }
    }

    fn pair(mac: &str, interface_id: &str) -> MachineBootInterface {
        MachineBootInterface {
            mac_address: mac.parse().unwrap(),
            interface_id: interface_id.to_string(),
        }
    }

    #[test]
    fn no_mac_keeps_the_desired_mac_and_refreshes_its_redfish_id() {
        let c = MachineInterfaces {
            interfaces: vec![
                row("00:00:5e:00:53:01", true, Some("NIC.Integrated.1-1-1")),
                row("00:00:5e:00:53:02", false, Some("NIC.Slot.7-1-1")),
            ],
            predictions: vec![],
        };
        let desired =
            MachineBootInterfaceTarget::Pair(pair("00:00:5e:00:53:02", "NIC.Remembered.7-1-1"));

        assert_eq!(
            resolve_admin_boot_interface_target(None, Some(&desired), Some(&c), None),
            Some(BootInterfaceTarget::Pair(pair(
                "00:00:5e:00:53:02",
                "NIC.Slot.7-1-1"
            ))),
        );
    }

    #[test]
    fn no_mac_completes_a_persisted_mac_only_target_from_current_rows() {
        let desired = MachineBootInterfaceTarget::MacOnly("00:00:5e:00:53:02".parse().unwrap());
        let c = MachineInterfaces {
            interfaces: vec![
                row("00:00:5e:00:53:01", true, Some("NIC.Integrated.1-1-1")),
                row("00:00:5e:00:53:02", false, Some("NIC.Slot.7-1-1")),
            ],
            predictions: vec![],
        };

        assert_eq!(
            resolve_admin_boot_interface_target(None, Some(&desired), Some(&c), None),
            Some(BootInterfaceTarget::Pair(pair(
                "00:00:5e:00:53:02",
                "NIC.Slot.7-1-1"
            ))),
        );
    }

    #[test]
    fn explicit_mac_uses_only_unambiguous_interface_ids() {
        let mac = "00:00:5e:00:53:02";
        let entered_mac = mac.parse().unwrap();

        value_scenarios!(run = |(desired, candidates): (
            Option<MachineBootInterfaceTarget>,
            MachineInterfaces,
        )| {
            resolve_admin_boot_interface_target(
                None,
                desired.as_ref(),
                Some(&candidates),
                Some(entered_mac),
            )
        };
            "same-MAC desired pair" {
                (
                    Some(MachineBootInterfaceTarget::Pair(pair(
                        mac,
                        "NIC.Remembered.7-1-1",
                    ))),
                    MachineInterfaces {
                        interfaces: vec![row(mac, true, None)],
                        predictions: vec![],
                    },
                ) => Some(BootInterfaceTarget::Pair(pair(
                    mac,
                    "NIC.Remembered.7-1-1",
                ))),
            }

            "same-MAC desired pair survives conflicting owned ids" {
                (
                    Some(MachineBootInterfaceTarget::Pair(pair(
                        mac,
                        "NIC.Remembered.7-1-1",
                    ))),
                    MachineInterfaces {
                        interfaces: vec![
                            row(mac, true, Some("NIC.Conflicting.1")),
                            row(mac, false, Some("NIC.Conflicting.2")),
                        ],
                        predictions: vec![predicted(mac, Some("NIC.Predicted.1"))],
                    },
                ) => Some(BootInterfaceTarget::Pair(pair(
                    mac,
                    "NIC.Remembered.7-1-1",
                ))),
            }

            "duplicate owned id is unambiguous" {
                (
                    None,
                    MachineInterfaces {
                        interfaces: vec![
                            row(mac, true, Some(" \tNIC.Owned.1\n ")),
                            row(mac, false, Some("NIC.Owned.1")),
                        ],
                        predictions: vec![predicted(mac, Some("NIC.Predicted.1"))],
                    },
                ) => Some(BootInterfaceTarget::Pair(pair(mac, "NIC.Owned.1"))),
            }

            "conflicting owned ids block prediction fallback" {
                (
                    None,
                    MachineInterfaces {
                        interfaces: vec![
                            row(mac, true, Some("NIC.Owned.1")),
                            row(mac, false, Some("NIC.Owned.2")),
                        ],
                        predictions: vec![predicted(mac, Some("NIC.Predicted.1"))],
                    },
                ) => Some(BootInterfaceTarget::MacOnly(entered_mac)),
            }

            "duplicate prediction id is unambiguous" {
                (
                    None,
                    MachineInterfaces {
                        interfaces: vec![row(mac, true, None)],
                        predictions: vec![
                            predicted(mac, Some("NIC.Predicted.1")),
                            predicted(mac, Some("NIC.Predicted.1")),
                        ],
                    },
                ) => Some(BootInterfaceTarget::Pair(pair(mac, "NIC.Predicted.1"))),
            }

            "whitespace-only owned id falls through to prediction" {
                (
                    None,
                    MachineInterfaces {
                        interfaces: vec![row(mac, true, Some("\t\n"))],
                        predictions: vec![predicted(mac, Some("NIC.Predicted.1"))],
                    },
                ) => Some(BootInterfaceTarget::Pair(pair(mac, "NIC.Predicted.1"))),
            }

            "conflicting prediction ids remain MAC-only" {
                (
                    None,
                    MachineInterfaces {
                        interfaces: vec![row(mac, true, None)],
                        predictions: vec![
                            predicted(mac, Some("NIC.Predicted.1")),
                            predicted(mac, Some("NIC.Predicted.2")),
                        ],
                    },
                ) => Some(BootInterfaceTarget::MacOnly(entered_mac)),
            }
        );
    }

    #[test]
    fn entered_mac_upgrades_to_a_pair_from_the_machines_own_row() {
        // The operator picked a NIC; its machine_interface row holds the Redfish
        // id, so the target is the full pair -- even though the explored default
        // names a different NIC.
        let c = MachineInterfaces {
            interfaces: vec![
                row("00:00:5e:00:53:01", true, Some("NIC.Integrated.1-1-1")),
                row("00:00:5e:00:53:02", false, Some("NIC.Slot.7-1-1")),
            ],
            predictions: vec![],
        };
        let stored = Some(pair("00:00:5e:00:53:01", "NIC.Integrated.1-1-1"));
        let target = resolve_admin_boot_interface_target(
            stored,
            None,
            Some(&c),
            Some("00:00:5e:00:53:02".parse().unwrap()),
        );
        assert_eq!(
            target,
            Some(BootInterfaceTarget::Pair(pair(
                "00:00:5e:00:53:02",
                "NIC.Slot.7-1-1"
            ))),
        );
    }

    #[test]
    fn entered_mac_upgrades_to_a_pair_from_a_predicted_interface() {
        // The named NIC has no machine_interfaces row yet (its first lease is
        // still pending), but the machine's prediction for it recorded the
        // Redfish id -- the entered MAC is completed from there.
        let c = MachineInterfaces {
            interfaces: vec![],
            predictions: vec![predicted("00:00:5e:00:53:02", Some("NIC.Embedded.1-1-1"))],
        };
        let target = resolve_admin_boot_interface_target(
            None,
            None,
            Some(&c),
            Some("00:00:5e:00:53:02".parse().unwrap()),
        );
        assert_eq!(
            target,
            Some(BootInterfaceTarget::Pair(pair(
                "00:00:5e:00:53:02",
                "NIC.Embedded.1-1-1"
            ))),
        );
    }

    #[test]
    fn entered_mac_falls_back_to_the_explored_default_then_mac_only() {
        // No machine: the explored default completes the pair only when it
        // names the entered MAC; any other entered MAC is targeted alone.
        let stored = pair("00:00:5e:00:53:01", "NIC.Integrated.1-1-1");
        assert_eq!(
            resolve_admin_boot_interface_target(
                Some(stored.clone()),
                None,
                None,
                Some("00:00:5e:00:53:01".parse().unwrap()),
            ),
            Some(BootInterfaceTarget::Pair(stored.clone())),
        );
        assert_eq!(
            resolve_admin_boot_interface_target(
                Some(stored),
                None,
                None,
                Some("00:00:5e:00:53:99".parse().unwrap()),
            ),
            Some(BootInterfaceTarget::MacOnly(
                "00:00:5e:00:53:99".parse().unwrap()
            )),
        );
    }

    #[test]
    fn no_mac_prefers_the_machines_designation_over_the_explored_default() {
        // The machine's primary row is the authority; the explored default
        // (site-explorer's automatic pick) names a different NIC and loses.
        let c = MachineInterfaces {
            interfaces: vec![
                row("00:00:5e:00:53:01", false, Some("NIC.Integrated.1-1-1")),
                row("00:00:5e:00:53:02", true, Some("NIC.Slot.7-1-1")),
            ],
            predictions: vec![],
        };
        let stored = Some(pair("00:00:5e:00:53:01", "NIC.Integrated.1-1-1"));
        assert_eq!(
            resolve_admin_boot_interface_target(stored, None, Some(&c), None),
            Some(BootInterfaceTarget::Pair(pair(
                "00:00:5e:00:53:02",
                "NIC.Slot.7-1-1"
            ))),
        );
    }

    #[test]
    fn no_mac_real_rows_beat_predicted_interfaces() {
        // Once any real machine_interfaces row exists, predictions are out of
        // the running -- even a fully-populated one.
        let c = MachineInterfaces {
            interfaces: vec![row("00:00:5e:00:53:02", true, Some("NIC.Slot.7-1-1"))],
            predictions: vec![predicted("00:00:5e:00:53:01", Some("NIC.Embedded.1-1-1"))],
        };
        assert_eq!(
            resolve_admin_boot_interface_target(None, None, Some(&c), None),
            Some(BootInterfaceTarget::Pair(pair(
                "00:00:5e:00:53:02",
                "NIC.Slot.7-1-1"
            ))),
        );
    }

    #[test]
    fn no_mac_machine_row_without_an_id_targets_the_mac_alone() {
        // The designated row hasn't captured an id yet: the action targets the
        // MAC alone, exactly like the machine-controller's
        // boot_interface_target. The explored default is not consulted for an
        // owned machine -- even when it holds an id for the very same NIC.
        let c = MachineInterfaces {
            interfaces: vec![row("00:00:5e:00:53:02", true, None)],
            predictions: vec![],
        };
        for stored in [
            Some(pair("00:00:5e:00:53:02", "NIC.Slot.7-1-1")),
            Some(pair("00:00:5e:00:53:01", "NIC.Integrated.1-1-1")),
            None,
        ] {
            assert_eq!(
                resolve_admin_boot_interface_target(stored, None, Some(&c), None),
                Some(BootInterfaceTarget::MacOnly(
                    "00:00:5e:00:53:02".parse().unwrap()
                )),
            );
        }
    }

    #[test]
    fn no_mac_a_sole_prediction_decides_when_no_rows_exist() {
        // A machine awaiting its first lease resolves from its prediction when
        // there is exactly one: the recorded id completes the pair, and a
        // prediction without an id is targeted by MAC alone.
        let c = MachineInterfaces {
            interfaces: vec![],
            predictions: vec![predicted("00:00:5e:00:53:01", Some("NIC.Embedded.1-1-1"))],
        };
        assert_eq!(
            resolve_admin_boot_interface_target(None, None, Some(&c), None),
            Some(BootInterfaceTarget::Pair(pair(
                "00:00:5e:00:53:01",
                "NIC.Embedded.1-1-1"
            ))),
        );

        let idless = MachineInterfaces {
            interfaces: vec![],
            predictions: vec![predicted("00:00:5e:00:53:01", None)],
        };
        assert_eq!(
            resolve_admin_boot_interface_target(None, None, Some(&idless), None),
            Some(BootInterfaceTarget::MacOnly(
                "00:00:5e:00:53:01".parse().unwrap()
            )),
        );
    }

    #[test]
    fn no_mac_multiple_predictions_refuse_to_guess_a_boot_device() {
        // These predictions are non-primary and this resolver doesn't consult
        // the primary flag yet, so with several (a report listing SuperNICs
        // alongside the boot NIC) the declared intent is unknowable: resolution
        // refuses to guess rather than silently programming boot order against
        // whichever NIC sorts lowest. The operator's explicit MAC still
        // resolves, completed from the matching prediction.
        let c = MachineInterfaces {
            interfaces: vec![],
            predictions: vec![
                predicted("00:00:5e:00:53:02", Some("NIC.Slot.7-1-1")),
                predicted("00:00:5e:00:53:01", Some("NIC.Embedded.1-1-1")),
            ],
        };
        assert_eq!(
            resolve_admin_boot_interface_target(None, None, Some(&c), None),
            None
        );
        let stored = Some(pair("00:00:5e:00:53:09", "NIC.Other.9-9-9"));
        assert_eq!(
            resolve_admin_boot_interface_target(stored, None, Some(&c), None),
            None,
            "an explored default must never answer for an owned machine",
        );
        assert_eq!(
            resolve_admin_boot_interface_target(
                None,
                None,
                Some(&c),
                Some("00:00:5e:00:53:02".parse().unwrap()),
            ),
            Some(BootInterfaceTarget::Pair(pair(
                "00:00:5e:00:53:02",
                "NIC.Slot.7-1-1"
            ))),
        );
    }

    // A declared-primary prediction disambiguates a multi-prediction host:
    // `pick_boot_prediction` selects it, so resolution targets the declared NIC
    // rather than refusing. (Multiple NON-primary predictions still refuse --
    // see `no_mac_multiple_predictions_refuse_to_guess_a_boot_device`.)
    #[test]
    fn no_mac_declared_primary_prediction_wins_over_other_predictions() {
        let declared_primary = PredictedMachineInterface {
            primary_interface: true,
            ..predicted("00:00:5e:00:53:01", Some("NIC.Embedded.1-1-1"))
        };
        let other = predicted("00:00:5e:00:53:02", Some("NIC.Slot.7-1-1"));
        let c = MachineInterfaces {
            interfaces: vec![],
            predictions: vec![other, declared_primary],
        };
        assert_eq!(
            resolve_admin_boot_interface_target(None, None, Some(&c), None),
            Some(BootInterfaceTarget::Pair(pair(
                "00:00:5e:00:53:01",
                "NIC.Embedded.1-1-1"
            ))),
        );
    }

    #[test]
    fn no_mac_underlay_only_rows_let_a_sole_prediction_answer() {
        // Real rows exist but none is a boot candidate (declared bmc/oob NICs
        // land on Underlay segments); the sole prediction answers, ahead of
        // the explored default.
        let mut underlay = row("00:00:5e:00:53:09", false, None);
        underlay.network_segment_type = Some(NetworkSegmentType::Underlay);
        let c = MachineInterfaces {
            interfaces: vec![underlay],
            predictions: vec![predicted("00:00:5e:00:53:01", Some("NIC.Embedded.1-1-1"))],
        };
        let stored = Some(pair("00:00:5e:00:53:09", "NIC.Other.9-9-9"));
        assert_eq!(
            resolve_admin_boot_interface_target(stored, None, Some(&c), None),
            Some(BootInterfaceTarget::Pair(pair(
                "00:00:5e:00:53:01",
                "NIC.Embedded.1-1-1"
            ))),
        );
    }

    #[test]
    fn no_mac_only_an_unowned_endpoint_uses_the_explored_default() {
        // The explored default answers for endpoints no machine owns. An
        // owned machine resolves from its own data alone: with no candidate
        // at all there is no target, even when a stored default exists.
        let stored = pair("00:00:5e:00:53:01", "NIC.Integrated.1-1-1");
        assert_eq!(
            resolve_admin_boot_interface_target(Some(stored.clone()), None, None, None),
            Some(BootInterfaceTarget::Pair(stored.clone())),
        );
        let empty = MachineInterfaces {
            interfaces: vec![],
            predictions: vec![],
        };
        assert_eq!(
            resolve_admin_boot_interface_target(Some(stored), None, Some(&empty), None),
            None,
        );
        assert_eq!(
            resolve_admin_boot_interface_target(None, None, None, None),
            None
        );
    }
}
