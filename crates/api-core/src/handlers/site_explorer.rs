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

use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

use ::rpc::forge::{self as rpc, IsBmcInManagedHostResponse};
use bmc_drivers::Drivers;
use carbide_site_explorer::{
    ManagedHostReportScope, ReportedManagedHost, match_explored_managed_hosts,
};
use config_version::ConfigVersion;
use db::ConditionalWrite::{Applied, NotApplied};
use db::explored_endpoints::EndpointReportNotCurrent;
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_request_data};
use crate::handlers::utils::resolve_bmc_addresses;

pub(crate) async fn find_explored_endpoint_ids(
    api: &Api,
    request: Request<::rpc::site_explorer::ExploredEndpointSearchFilter>,
) -> Result<Response<::rpc::site_explorer::ExploredEndpointIdList>, Status> {
    log_request_data(&request);

    let filter: model::site_explorer::ExploredEndpointSearchFilter =
        request.into_inner().try_into()?;

    let endpoint_ips = db::explored_endpoints::find_ips(&api.database_connection, filter).await?;

    Ok(Response::new(
        ::rpc::site_explorer::ExploredEndpointIdList {
            endpoint_ids: endpoint_ips.iter().map(|ip| ip.to_string()).collect(),
        },
    ))
}

pub(crate) async fn find_explored_endpoints_by_ids(
    api: &Api,
    request: Request<::rpc::site_explorer::ExploredEndpointsByIdsRequest>,
) -> Result<Response<::rpc::site_explorer::ExploredEndpointList>, Status> {
    log_request_data(&request);

    let ips: Vec<IpAddr> = request
        .into_inner()
        .endpoint_ids
        .iter()
        .map(|rs| IpAddr::from_str(rs))
        .collect::<Result<Vec<IpAddr>, _>>()
        .map_err(CarbideError::AddressParseError)?;

    let max_find_by_ids = api.runtime_config.max_find_by_ids as usize;
    if ips.len() > max_find_by_ids {
        return Err(CarbideError::InvalidArgument(format!(
            "no more than {max_find_by_ids} IDs can be accepted"
        ))
        .into());
    } else if ips.is_empty() {
        return Err(
            CarbideError::InvalidArgument("at least one ID must be provided".to_string()).into(),
        );
    }

    let endpoints = db::explored_endpoints::find_by_ips(&api.database_connection, ips).await?;
    let mut endpoints = endpoints.into_iter().map(Into::into).collect::<Vec<_>>();
    populate_dpf_suppression(api, &mut endpoints).await?;
    Ok(Response::new(::rpc::site_explorer::ExploredEndpointList {
        endpoints,
    }))
}

pub(crate) async fn find_explored_managed_host_ids(
    api: &Api,
    request: Request<::rpc::site_explorer::ExploredManagedHostSearchFilter>,
) -> Result<Response<::rpc::site_explorer::ExploredManagedHostIdList>, Status> {
    log_request_data(&request);

    let endpoints = db::explored_endpoints::find_all(api.pg_pool()).await?;
    let managed_hosts = match_explored_managed_hosts(
        api.pg_pool(),
        ManagedHostReportScope::All(&endpoints),
        &api.runtime_config.site_explorer,
        &api.runtime_config.bluefield_bmc_rules,
    )
    .await?;
    let host_ids = managed_hosts
        .iter()
        .map(|report| report.host.host_bmc_ip.to_string())
        .collect();
    let managed_host_list = request.into_inner().include_managed_hosts.then(|| {
        ::rpc::site_explorer::ExploredManagedHostList {
            managed_hosts: managed_hosts
                .into_iter()
                .map(reported_host_to_rpc)
                .collect(),
        }
    });

    Ok(Response::new(
        ::rpc::site_explorer::ExploredManagedHostIdList {
            host_ids,
            managed_host_list,
        },
    ))
}

pub(crate) async fn find_explored_managed_hosts_by_ids(
    api: &Api,
    request: Request<::rpc::site_explorer::ExploredManagedHostsByIdsRequest>,
) -> Result<Response<::rpc::site_explorer::ExploredManagedHostList>, Status> {
    log_request_data(&request);

    let ips: Vec<IpAddr> = request
        .into_inner()
        .host_ids
        .iter()
        .map(|rs| IpAddr::from_str(rs))
        .collect::<Result<Vec<IpAddr>, _>>()
        .map_err(CarbideError::AddressParseError)?;

    let max_find_by_ids = api.runtime_config.max_find_by_ids as usize;
    if ips.len() > max_find_by_ids {
        return Err(CarbideError::InvalidArgument(format!(
            "no more than {max_find_by_ids} IDs can be accepted"
        ))
        .into());
    } else if ips.is_empty() {
        return Err(
            CarbideError::InvalidArgument("at least one ID must be provided".to_string()).into(),
        );
    }

    let managed_hosts = match_explored_managed_hosts(
        api.pg_pool(),
        ManagedHostReportScope::ByIps(ips),
        &api.runtime_config.site_explorer,
        &api.runtime_config.bluefield_bmc_rules,
    )
    .await?;
    Ok(Response::new(
        ::rpc::site_explorer::ExploredManagedHostList {
            managed_hosts: managed_hosts
                .into_iter()
                .map(reported_host_to_rpc)
                .collect(),
        },
    ))
}

pub(crate) async fn get_site_exploration_report(
    api: &Api,
    request: tonic::Request<::rpc::forge::GetSiteExplorationRequest>,
) -> Result<Response<::rpc::site_explorer::SiteExplorationReport>, Status> {
    log_request_data(&request);

    let endpoints = db::explored_endpoints::find_all(api.pg_pool()).await?;
    let managed_hosts = match_explored_managed_hosts(
        api.pg_pool(),
        ManagedHostReportScope::All(&endpoints),
        &api.runtime_config.site_explorer,
        &api.runtime_config.bluefield_bmc_rules,
    )
    .await?;
    let last_run = db::site_explorer_run_status::fetch(api.pg_pool()).await?;
    let mut report = ::rpc::site_explorer::SiteExplorationReport {
        endpoints: endpoints.into_iter().map(Into::into).collect(),
        managed_hosts: managed_hosts
            .into_iter()
            .map(reported_host_to_rpc)
            .collect(),
        last_run: last_run.map(Into::into),
    };
    populate_dpf_suppression(api, &mut report.endpoints).await?;
    Ok(tonic::Response::new(report))
}

fn reported_host_to_rpc(report: ReportedManagedHost) -> ::rpc::site_explorer::ExploredManagedHost {
    let host = report.host.into();
    if report.has_primary_dpu {
        host
    } else {
        ::rpc::site_explorer::ExploredManagedHost {
            dpu_bmc_ip: String::new(),
            host_pf_mac_address: None,
            ..host
        }
    }
}

async fn populate_dpf_suppression(
    api: &Api,
    endpoints: &mut [::rpc::site_explorer::ExploredEndpoint],
) -> Result<(), CarbideError> {
    let suppressed = db::bmc_suppression::dpf_suppressed_ips(&api.database_connection)
        .await?
        .into_iter()
        .map(|ip| ip.to_string())
        .collect::<std::collections::HashSet<_>>();
    for endpoint in endpoints {
        endpoint.exploration_paused_for_dpf = suppressed.contains(&endpoint.address);
    }
    Ok(())
}

pub(crate) async fn get_site_explorer_last_run(
    api: &Api,
    request: tonic::Request<()>,
) -> Result<Response<::rpc::site_explorer::SiteExplorerLastRunResponse>, Status> {
    log_request_data(&request);

    let last_run = db::site_explorer_run_status::fetch(api.pg_pool()).await?;

    Ok(tonic::Response::new(
        ::rpc::site_explorer::SiteExplorerLastRunResponse {
            last_run: last_run.map(Into::into),
        },
    ))
}

pub(crate) async fn find_explored_mlx_device_host_ids(
    api: &Api,
    request: Request<::rpc::site_explorer::ExploredMlxDeviceHostSearchFilter>,
) -> Result<Response<::rpc::site_explorer::ExploredMlxDeviceHostIdList>, Status> {
    log_request_data(&request);

    // The host BMC IPs whose Redfish PCIe inventory carries a BlueField device --
    // the pages the client walks. DPU endpoints are excluded; they report no
    // host-side inventory and would yield no devices.
    let endpoints = db::explored_endpoints::find_all(&api.database_connection).await?;
    let host_ids = endpoints
        .iter()
        .filter(|ep| !ep.report.is_dpu() && ep.report.has_bluefield_devices())
        .map(|ep| ep.address.to_string())
        .collect();

    Ok(Response::new(
        ::rpc::site_explorer::ExploredMlxDeviceHostIdList { host_ids },
    ))
}

pub(crate) async fn find_explored_mlx_devices_by_ids(
    api: &Api,
    request: Request<::rpc::site_explorer::ExploredMlxDevicesByIdsRequest>,
) -> Result<Response<::rpc::site_explorer::ExploredMlxDeviceList>, Status> {
    log_request_data(&request);

    let ips: Vec<IpAddr> = request
        .into_inner()
        .host_ids
        .iter()
        .map(|rs| IpAddr::from_str(rs))
        .collect::<Result<Vec<IpAddr>, _>>()
        .map_err(CarbideError::AddressParseError)?;

    let max_find_by_ids = api.runtime_config.max_find_by_ids as usize;
    if ips.len() > max_find_by_ids {
        return Err(CarbideError::InvalidArgument(format!(
            "no more than {max_find_by_ids} IDs can be accepted"
        ))
        .into());
    } else if ips.is_empty() {
        return Err(
            CarbideError::InvalidArgument("at least one ID must be provided".to_string()).into(),
        );
    }

    // Load only the requested host reports, derive the BlueField device serials
    // they hold, then fetch just the DPU endpoints those serials match -- rather
    // than scanning every explored endpoint per page. The serial query is
    // constrained to DPU reports, so a host with a coincidentally matching serial
    // is not pulled in.
    let mut endpoints = db::explored_endpoints::find_by_ips(&api.database_connection, ips).await?;
    // DPU inputs are not hosts; load relevant DPUs once through the serial lookup.
    endpoints.retain(|ep| !ep.report.is_dpu());
    let serials: Vec<String> = endpoints
        .iter()
        .flat_map(|ep| ep.report.bluefield_device_serials())
        .collect();
    if !serials.is_empty() {
        let dpus =
            db::explored_endpoints::find_by_dpu_serial_numbers(&api.database_connection, serials)
                .await?;
        endpoints.extend(dpus);
    }

    let devices = model::site_explorer::collect_explored_mlx_devices(&endpoints)
        .into_iter()
        .map(::rpc::site_explorer::ExploredMlxDevice::from)
        .collect();

    Ok(Response::new(::rpc::site_explorer::ExploredMlxDeviceList {
        devices,
    }))
}

pub(crate) async fn clear_site_exploration_error(
    api: &Api,
    request: Request<rpc::ClearSiteExplorationErrorRequest>,
) -> Result<Response<()>, tonic::Status> {
    log_request_data(&request);
    let req = request.into_inner();

    let bmc_ip = IpAddr::from_str(&req.ip_address).map_err(CarbideError::from)?;

    let mut txn = api.txn_begin().await?;

    db::explored_endpoints::clear_last_known_error(bmc_ip, &mut txn).await?;
    // A terminal preingestion `Failed` state is the operator-visible error for a
    // stuck host, but it lives in `preingestion_state`, not in the exploration
    // report cleared above. Reset it to `Initial` here so clearing the error
    // actually retries preingestion instead of requiring a force-delete of the
    // endpoint. Non-failed states are left untouched.
    if let Applied(()) = db::explored_endpoints::reset_failed_preingestion(bmc_ip, &mut txn).await?
    {
        tracing::info!(
            bmc_ip_address = %bmc_ip,
            "Reset failed preingestion to initial after clearing the site exploration error",
        );
    }

    txn.commit().await?;

    Ok(Response::new(()))
}

pub(crate) async fn re_explore_endpoint(
    api: &Api,
    request: Request<rpc::ReExploreEndpointRequest>,
) -> Result<Response<()>, tonic::Status> {
    log_request_data(&request);
    let req = request.into_inner();

    let bmc_ip = IpAddr::from_str(&req.ip_address).map_err(CarbideError::from)?;
    let if_version_match = req
        .if_version_match
        .map(|v| v.parse::<ConfigVersion>())
        .transpose()
        .map_err(CarbideError::from)?;

    let mut txn = api.txn_begin().await?;

    let eps = db::explored_endpoints::find_all_by_ip(bmc_ip, &mut txn).await?;
    if eps.is_empty() {
        return Err(CarbideError::NotFoundError {
            kind: "explored_endpoint",
            id: bmc_ip.to_string(),
        }
        .into());
    }

    if let Some(bmc_interface) = db::machine_interface::find_by_ip(&mut txn, bmc_ip).await? {
        carbide_site_explorer::suppression::check_exploration_allowed(
            txn.as_pgconn(),
            bmc_ip,
            bmc_interface.mac_address,
            carbide_site_explorer::suppression::ExplorationRequest::ReExplore,
            &api.instrumentation,
        )
        .await
        .map_err(CarbideError::from)?;
    }

    for ep in eps.iter() {
        let expected_version = match if_version_match {
            Some(v) => v,
            None => ep.report_version,
        };
        match db::explored_endpoints::re_explore_if_version_matches(
            bmc_ip,
            expected_version,
            &mut txn,
        )
        .await
        {
            Ok(Applied(())) => {}
            Ok(NotApplied(EndpointReportNotCurrent)) => {
                // This API reports `FailedPrecondition` for a conditional miss,
                // whether the report version changed or the endpoint was removed
                // after the initial lookup.
                return Err(CarbideError::ConcurrentModificationError(
                    "explored_endpoint",
                    expected_version.to_string(),
                )
                .into());
            }
            Err(e) => return Err(CarbideError::from(e).into()),
        }
    }

    txn.commit().await?;

    Ok(Response::new(()))
}

pub(crate) async fn refresh_endpoint_report(
    api: &Api,
    request: Request<rpc::RefreshEndpointReportRequest>,
) -> Result<Response<::rpc::site_explorer::ExploredEndpoint>, tonic::Status> {
    log_request_data(&request);

    let req = request.into_inner();

    let bmc_ip = IpAddr::from_str(&req.ip_address).map_err(CarbideError::from)?;
    let endpoint = api
        .endpoint_exploration_service
        .refresh_endpoint_report(bmc_ip, &api.instrumentation)
        .await
        .map_err(CarbideError::from)?;

    let mut endpoint = endpoint.into();
    populate_dpf_suppression(api, std::slice::from_mut(&mut endpoint)).await?;
    Ok(Response::new(endpoint))
}

pub(crate) async fn pause_explored_endpoint_remediation(
    api: &Api,
    request: Request<rpc::PauseExploredEndpointRemediationRequest>,
) -> Result<Response<()>, tonic::Status> {
    log_request_data(&request);
    let req = request.into_inner();

    let bmc_ip = IpAddr::from_str(&req.ip_address).map_err(CarbideError::from)?;

    let mut txn = api.txn_begin().await?;

    let eps = db::explored_endpoints::find_all_by_ip(bmc_ip, &mut txn).await?;
    if eps.is_empty() {
        return Err(CarbideError::NotFoundError {
            kind: "explored_endpoint",
            id: bmc_ip.to_string(),
        }
        .into());
    }

    // Check if a machine exists for this endpoint
    let in_managed_host =
        carbide_site_explorer::is_endpoint_in_managed_host(bmc_ip, txn.as_pgconn())
            .await
            .map_err(|e| CarbideError::internal(e.to_string()))?;

    if in_managed_host {
        return Err(CarbideError::InvalidArgument(format!(
            "cannot pause/resume remediation for endpoint {bmc_ip} because a machine exists for it"
        ))
        .into());
    }

    db::explored_endpoints::set_pause_remediation(bmc_ip, req.pause, &mut txn).await?;

    txn.commit().await?;

    Ok(Response::new(()))
}

pub(crate) async fn is_bmc_in_managed_host(
    api: &Api,
    request: tonic::Request<::rpc::forge::BmcEndpointRequest>,
) -> Result<Response<IsBmcInManagedHostResponse>, tonic::Status> {
    log_request_data(&request);
    let req = request.into_inner();
    let bmc_addresses = resolve_bmc_addresses(&req.ip_address).await?;

    let in_managed_host = is_any_bmc_in_managed_host(api, &bmc_addresses).await?;

    Ok(Response::new(IsBmcInManagedHostResponse {
        in_managed_host,
    }))
}

pub(crate) async fn find_bmc_driver_selection(
    api: &Api,
    request: tonic::Request<::rpc::forge::BmcEndpointRequest>,
) -> Result<Response<rpc::BmcDriverSelection>, tonic::Status> {
    log_request_data(&request);
    let bmc_ip = IpAddr::from_str(&request.into_inner().ip_address).map_err(CarbideError::from)?;
    let Some(endpoint) =
        db::explored_endpoints::find_by_ips(&api.database_connection, vec![bmc_ip])
            .await?
            .into_iter()
            .next()
    else {
        return Err(CarbideError::NotFoundError {
            kind: "explored_endpoint",
            id: bmc_ip.to_string(),
        }
        .into());
    };
    // A report without the service root, from a failed first exploration or
    // an older binary, cannot tell vendors apart, so it selects nothing.
    if endpoint.report.service_root.is_none() {
        return Ok(Response::new(rpc::BmcDriverSelection::default()));
    }
    let identity = bmc_runtime::platform_identity(&endpoint.report);
    let rules = api
        .runtime_config
        .driver_rules()
        .map_err(|error| CarbideError::internal(error.to_string()))?;
    let selection = Drivers::select(&rules, &identity)
        .map_err(|error| CarbideError::internal(error.to_string()))?;
    Ok(Response::new(rpc::BmcDriverSelection {
        selection: Some(serde_json::to_string(&selection).map_err(CarbideError::from)?),
        identity: Some(serde_json::to_string(&identity).map_err(CarbideError::from)?),
    }))
}

/// Checks every resolved address because a managed machine's BMC address
/// may not be the hostname's first DNS answer.
async fn is_any_bmc_in_managed_host(
    api: &Api,
    bmc_addresses: &[SocketAddr],
) -> Result<bool, CarbideError> {
    for bmc_address in bmc_addresses {
        if carbide_site_explorer::is_endpoint_in_managed_host(
            bmc_address.ip(),
            &api.database_connection,
        )
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) async fn delete_explored_endpoint(
    api: &Api,
    request: Request<rpc::DeleteExploredEndpointRequest>,
) -> Result<Response<rpc::DeleteExploredEndpointResponse>, tonic::Status> {
    log_request_data(&request);
    let req = request.into_inner();

    let bmc_ip = IpAddr::from_str(&req.ip_address).map_err(CarbideError::from)?;

    let mut txn = api.txn_begin().await?;

    // Check if the endpoint exists
    let endpoints = db::explored_endpoints::find_all_by_ip(bmc_ip, &mut txn).await?;

    if endpoints.is_empty() {
        return Ok(Response::new(rpc::DeleteExploredEndpointResponse {
            deleted: false,
            message: Some(format!("No explored endpoint found with IP {bmc_ip}")),
        }));
    }

    if db::machine_interface::is_bmc_ingested(txn.as_mut(), bmc_ip).await? {
        return Err(CarbideError::InvalidArgument(format!(
            "cannot delete endpoint {bmc_ip} because an ingested device owns it"
        ))
        .into());
    }

    // Delete the endpoint
    db::explored_endpoints::delete(&mut txn, bmc_ip).await?;

    txn.commit().await?;

    Ok(Response::new(rpc::DeleteExploredEndpointResponse {
        deleted: true,
        message: Some(format!(
            "Successfully deleted explored endpoint with IP {bmc_ip}"
        )),
    }))
}

#[cfg(test)]
mod tests {
    use ::rpc::forge::forge_server::Forge;
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineInterfaceId, MachineType};
    use carbide_uuid::network::NetworkSegmentId;
    use model::allocation_type::AllocationType;
    use model::machine::ManagedHostState;

    use super::*;
    use crate::tests::create_test_env;

    #[crate::sqlx_test]
    async fn bmc_membership_checks_later_resolved_addresses(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let registered_ip: IpAddr = "2001:db8::10".parse().unwrap();
        let machine_id = MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [0x26; 32],
            MachineType::Host,
        );
        let mut txn = env.api.txn_begin().await.unwrap();
        db::machine::create(
            txn.as_mut(),
            None,
            &machine_id,
            ManagedHostState::Ready,
            None,
            1,
        )
        .await
        .unwrap();
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version, network_segment_type) \
             VALUES ('bmc-membership', 'V1-T0', 'admin') RETURNING id",
        )
        .fetch_one(txn.as_mut())
        .await
        .unwrap();
        let interface_id: MachineInterfaceId = sqlx::query_scalar(
            "INSERT INTO machine_interfaces \
                 (segment_id, mac_address, primary_interface, hostname, machine_id, \
                  interface_type, association_type) \
             VALUES ($1, '02:00:00:00:69:26', false, 'bmc-membership', $2, 'Bmc', 'Machine') \
             RETURNING id",
        )
        .bind(segment_id)
        .bind(machine_id)
        .fetch_one(txn.as_mut())
        .await
        .unwrap();
        db::machine_interface_address::insert(
            txn.as_mut(),
            interface_id,
            registered_ip,
            AllocationType::Static,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();

        for (scenario, addresses, expected) in [
            (
                "later IPv6 answer belongs to a managed host",
                ["192.0.2.99:443", "[2001:db8::10]:443"],
                true,
            ),
            (
                "no answer belongs to a managed host",
                ["192.0.2.99:443", "[2001:db8::99]:443"],
                false,
            ),
        ] {
            let addresses = addresses.map(|address| address.parse().unwrap());
            assert_eq!(
                is_any_bmc_in_managed_host(&env.api, &addresses)
                    .await
                    .unwrap(),
                expected,
                "{scenario}",
            );
        }

        // Exercise the RPC wiring separately with a literal IPv6 address.
        let response = env
            .api
            .is_bmc_in_managed_host(Request::new(rpc::BmcEndpointRequest {
                ip_address: registered_ip.to_string(),
                mac_address: None,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(response.in_managed_host);
    }
}
