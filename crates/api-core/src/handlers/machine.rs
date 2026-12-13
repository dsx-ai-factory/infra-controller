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

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::time::Duration;

use ::rpc::errors::RpcDataConversionError;
use ::rpc::forge as rpc;
use ::rpc::model::machine::ManagedHostStateSnapshotRpc;
use bmc_platform::{LockdownDesiredState, LockdownScope, LockdownState, ResetType};
use carbide_secrets::credentials::Credentials;
use carbide_site_explorer::dpu_asn::DPU_ASN_SLOT;
use carbide_site_explorer::dpu_loopback::{DPU_IPV4_LOOPBACK_SLOT, DPU_IPV6_LOOPBACK_SLOT};
use carbide_site_explorer::lockdown_report;
use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::{
    DpuMachineId, HostMachineId, HostOrDpuId, MachineId, MachineIdSubtypeTrait,
};
use db::ConditionalWrite;
use db::resource_pool::ResourcePoolAllocationNotOwned;
use model::bmc_info::BmcInfo;
use model::bmc_suppression::{BmcSuppressionSource, BmcSuppressionSubsystem};
use model::hardware_info::MachineNvLinkInfo;
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
use model::machine::nic_firmware::{NicFirmwareOperation, NicFirmwarePhase};
use model::machine::{
    DpuMachine, HostMachine, LoadSnapshotOptions, Machine, MachineStatus, ManagedHostState,
    ManagedHostStateSnapshot,
};
use model::machine_interface::InterfaceType;
use model::metadata::Metadata;
use model::network_segment::NetworkSegmentType;
use model::site_explorer::GpuChassisSku;
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_machine_id, log_request_data};
use crate::auth::AuthContext;
use crate::handlers::utils::{convert_and_log_machine_id, grpc_request_deadline};

/// Resolve the host UEFI credential to authenticate a *clear* with while
/// force-deleting a machine, keyed by the password the device currently holds
/// (see `host_uefi_clear_credential_key`). Best effort: any failure returns
/// `None`, so the force-delete skips the clear rather than aborting.
async fn resolve_host_uefi_clear_credentials(
    api: &Api,
    bmc_mac_address: mac_address::MacAddress,
) -> Option<Credentials> {
    let clear_key =
        crate::handlers::uefi::host_uefi_clear_credential_key(api.pg_pool(), bmc_mac_address)
            .await
            .ok()?;
    crate::handlers::uefi::read_uefi_credentials(api.credential_manager.as_ref(), &clear_key)
        .await
        .ok()
}

pub(crate) async fn find_machine_ids(
    api: &Api,
    request: Request<rpc::MachineSearchConfig>,
) -> Result<Response<::rpc::common::MachineIdList>, Status> {
    log_request_data(&request);

    let search_config = request.into_inner().try_into()?;

    let machine_ids =
        db::machine::find_machine_ids(&api.database_connection, search_config).await?;

    Ok(Response::new(::rpc::common::MachineIdList {
        machine_ids: machine_ids.into_iter().collect(),
    }))
}

pub(crate) async fn find_machine_ids_by_bmc_ips(
    api: &Api,
    request: Request<rpc::BmcIpList>,
) -> Result<Response<rpc::MachineIdBmcIpPairs>, Status> {
    log_request_data(&request);

    let pairs = db::machine_topology::find_machine_bmc_pairs(
        &api.database_connection,
        &request.into_inner().bmc_ips,
    )
    .await?;
    let rpc_pairs = rpc::MachineIdBmcIpPairs {
        pairs: pairs
            .into_iter()
            .map(|(machine_id, bmc_ip)| rpc::MachineIdBmcIp {
                machine_id: Some(machine_id),
                bmc_ip,
            })
            .collect(),
    };

    Ok(Response::new(rpc_pairs))
}

// Bound each SQL statement as well as acquisition and the complete read.
const MACHINE_STATE_READ_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) async fn find_machine_states_by_ids(
    api: &Api,
    request: Request<rpc::MachineStatesByIdsRequest>,
) -> Result<Response<rpc::MachineStateList>, Status> {
    log_request_data(&request);
    let machine_ids = request.into_inner().machine_ids;
    let max_find_by_ids = api.runtime_config.max_find_by_ids as usize;
    if machine_ids.len() > max_find_by_ids {
        return Err(CarbideError::InvalidArgument(format!(
            "no more than {max_find_by_ids} IDs can be accepted"
        ))
        .into());
    } else if machine_ids.is_empty() {
        return Err(
            CarbideError::InvalidArgument("at least one ID must be provided".to_string()).into(),
        );
    }

    // The guard releases local capacity on cancellation; the transaction-local
    // SQL limit also bounds work PostgreSQL may retain after the client leaves.
    let states = tokio::time::timeout(MACHINE_STATE_READ_TIMEOUT, async {
        let mut connection = db::DbSessionGuard::acquire(api.pg_pool()).await?;
        let mut txn = connection
            .begin_read_only_snapshot(MACHINE_STATE_READ_TIMEOUT)
            .await?;
        let states = db::machine::find_states_by_ids(txn.as_pgconn(), &machine_ids).await?;
        txn.commit().await?;
        connection.return_to_pool();
        Ok::<_, CarbideError>(states)
    })
    .await
    .map_err(|_| CarbideError::Internal {
        message: "machine state read timed out".into(),
    })??;
    let machines = states
        .into_iter()
        .map(|(id, state)| rpc::MachineStateSummary {
            id: Some(id),
            state: match id.host_or_dpu_id() {
                HostOrDpuId::Host(_) => state.to_string(),
                HostOrDpuId::Dpu(dpu_id) => state.dpu_state_string(&dpu_id),
            },
        })
        .collect();
    Ok(Response::new(rpc::MachineStateList { machines }))
}

pub(crate) async fn find_machines_by_ids(
    api: &Api,
    request: Request<::rpc::forge::MachinesByIdsRequest>,
) -> Result<Response<::rpc::MachineList>, Status> {
    log_request_data(&request);
    let request = request.into_inner();

    let machine_ids = request.machine_ids;

    let max_find_by_ids = api.runtime_config.max_find_by_ids as usize;
    if machine_ids.len() > max_find_by_ids {
        return Err(CarbideError::InvalidArgument(format!(
            "no more than {max_find_by_ids} IDs can be accepted"
        ))
        .into());
    } else if machine_ids.is_empty() {
        return Err(
            CarbideError::InvalidArgument("at least one ID must be provided".to_string()).into(),
        );
    }

    let snapshots = db::managed_host::load_by_machine_ids(
        &mut api.db_reader(),
        &machine_ids,
        LoadSnapshotOptions {
            include_history: request.include_history,
            include_instance_data: false,
            host_health_config: api.runtime_config.host_health,
        },
    )
    .await?;

    // A DPU can exist without a host association and therefore have no managed-host snapshot.
    let standalone_dpu_ids = machine_ids
        .iter()
        .filter_map(|machine_id| match machine_id.host_or_dpu_id() {
            HostOrDpuId::Dpu(dpu_id) if !snapshots.contains_key(machine_id) => Some(dpu_id),
            _ => None,
        })
        .collect::<Vec<_>>();

    let standalone_dpus = if standalone_dpu_ids.is_empty() {
        Vec::new()
    } else {
        db::machine::find(
            api.pg_pool(),
            db::ObjectFilter::List(&standalone_dpu_ids),
            MachineSearchConfig {
                include_history: request.include_history,
                ..Default::default()
            },
        )
        .await?
    };

    // SpectrumX attachment selectors are live DPA-interface inventory, not a
    // signal that SpectrumX is enabled or fully ready at the site. Load all
    // requested hosts' device-description groups in one narrow, aggregated query.
    let host_machine_ids = snapshots
        .keys()
        .filter_map(|machine_id| match machine_id.host_or_dpu_id() {
            HostOrDpuId::Host(host_id) => Some(host_id),
            HostOrDpuId::Dpu(_) => None,
        })
        .collect::<Vec<_>>();
    let spectrum_x_capabilities_by_machine =
        db::dpa_interface::find_spectrum_x_capabilities_by_machine_ids(
            api.pg_pool(),
            &host_machine_ids,
        )
        .await?;

    // Machine discovery does not report GPU SKUs; the host BMC reports them on
    // its GPU chassis, which site explorer stores in the BMC's exploration report.
    let host_bmc_ips = snapshots
        .iter()
        .filter(|(machine_id, _)| matches!(machine_id.host_or_dpu_id(), HostOrDpuId::Host(_)))
        .filter_map(|(_, snapshot)| snapshot.host_snapshot.status.bmc_info.ip)
        .collect::<Vec<_>>();
    let gpu_chassis_skus_by_bmc_ip =
        db::explored_endpoints::find_gpu_chassis_skus_by_ips(api.pg_pool(), &host_bmc_ips).await?;

    let mut lldp_neighbors_by_machine =
        db::machine_lldp_neighbor::find_by_machine_ids(api.pg_pool(), &machine_ids).await?;

    let sla_config = model::machine::slas::MachineSlaConfig::new(
        api.runtime_config
            .machine_state_controller
            .failure_retry_time,
    );

    let mut response = snapshot_map_to_rpc_machines(
        snapshots,
        &sla_config,
        spectrum_x_capabilities_by_machine,
        &gpu_chassis_skus_by_bmc_ip,
    );

    // Standalone DPUs have no aggregate host health, so their SLA uses their own
    // state and health reports. A replacement report overrides all merged reports.
    for dpu in standalone_dpus {
        let mut merged_health = health_report::HealthReport::empty(String::new());

        let health = if let Some(report) = dpu.health_reports.replace.as_ref() {
            report
        } else {
            for report in dpu.health_reports.merges.values() {
                merged_health.merge(report);
            }

            &merged_health
        };

        let sla = model::machine::state_sla(
            &dpu.id,
            &dpu.state.value,
            &dpu.state.version,
            health,
            &sla_config,
        )
        .into();

        // The direct conversion leaves the host association unset and does not
        // calculate an SLA. Keep the flat and structured SLA fields consistent.
        let mut machine: rpc::Machine = dpu.into();
        machine.state_sla = Some(sla);

        if let Some(lifecycle) = machine
            .status
            .as_mut()
            .and_then(|status| status.lifecycle.as_mut())
        {
            lifecycle.sla = Some(sla);
        }

        response.machines.push(machine);
    }

    // LLDP is independent of host association and applies to both snapshot-backed
    // machines and standalone DPUs.
    for machine in &mut response.machines {
        if let Some(neighbors) = machine
            .id
            .and_then(|id| lldp_neighbors_by_machine.remove(&id))
        {
            machine.status.get_or_insert_default().lldp_neighbors =
                neighbors.into_iter().map(Into::into).collect();
        }
    }

    Ok(Response::new(response))
}

pub(crate) async fn find_machine_state_histories(
    api: &Api,
    request: Request<rpc::MachineStateHistoriesRequest>,
) -> Result<Response<rpc::MachineStateHistories>, Status> {
    log_request_data(&request);
    let request = request.into_inner();

    let machine_ids = request.machine_ids;

    let max_find_by_ids = api.runtime_config.max_find_by_ids as usize;
    if machine_ids.len() > max_find_by_ids {
        return Err(CarbideError::InvalidArgument(format!(
            "no more than {max_find_by_ids} IDs can be accepted"
        ))
        .into());
    } else if machine_ids.is_empty() {
        return Err(
            CarbideError::InvalidArgument("at least one ID must be provided".to_string()).into(),
        );
    }

    let results = db::state_history::find_by_object_ids(
        api.pg_pool(),
        db::state_history::StateHistoryTableId::Machine,
        &machine_ids,
    )
    .await?;

    let mut response = rpc::MachineStateHistories::default();
    for (machine_id, records) in results {
        response.histories.insert(
            machine_id,
            ::rpc::forge::MachineStateHistoryRecords {
                records: records.into_iter().map(Into::into).collect(),
            },
        );
    }

    Ok(Response::new(response))
}

pub(crate) async fn find_machine_health_histories(
    api: &Api,
    request: Request<rpc::MachineHealthHistoriesRequest>,
) -> Result<Response<rpc::HealthHistories>, Status> {
    log_request_data(&request);
    let request = request.into_inner();

    crate::handlers::health::find_health_histories(
        api,
        request.machine_ids,
        db::health_history::HealthHistoryTableId::Machine,
        request.start_time,
        request.end_time,
        request.page_size,
        &request.page_token,
    )
    .await
}

pub(crate) async fn machine_set_auto_update(
    api: &Api,
    request: Request<rpc::MachineSetAutoUpdateRequest>,
) -> Result<Response<rpc::MachineSetAutoUpdateResponse>, Status> {
    log_request_data(&request);

    let request = request.into_inner();

    let mut txn = api.txn_begin().await?;

    let machine_id: MachineId = convert_and_log_machine_id(request.machine_id.as_ref())?;
    let Some(_machine) =
        db::machine::find_one(&mut txn, &machine_id, MachineSearchConfig::default()).await?
    else {
        return Err(CarbideError::NotFoundError {
            kind: "machine",
            id: request.machine_id.unwrap_or_default().to_string(),
        }
        .into());
    };

    let state = match request.action() {
        rpc::machine_set_auto_update_request::SetAutoupdateAction::Enable => Some(true),
        rpc::machine_set_auto_update_request::SetAutoupdateAction::Disable => Some(false),
        rpc::machine_set_auto_update_request::SetAutoupdateAction::Clear => None,
    };
    db::machine::set_firmware_autoupdate(&mut txn, &machine_id, state).await?;

    txn.commit().await?;

    Ok(Response::new(rpc::MachineSetAutoUpdateResponse {}))
}

pub(crate) async fn update_machine_metadata(
    api: &Api,
    request: Request<rpc::MachineMetadataUpdateRequest>,
) -> std::result::Result<tonic::Response<()>, tonic::Status> {
    log_request_data(&request);
    let request = request.into_inner();
    let machine_id: MachineId = convert_and_log_machine_id(request.machine_id.as_ref())?;

    // Prepare the metadata
    let metadata = match request.metadata {
        Some(m) => Metadata::try_from(m).map_err(CarbideError::from)?,
        _ => {
            return Err(
                CarbideError::from(RpcDataConversionError::MissingArgument("metadata")).into(),
            );
        }
    };
    metadata.validate(true).map_err(CarbideError::from)?;

    let (machine, mut txn) = api
        .load_machine(
            &machine_id,
            MachineSearchConfig {
                include_dpus: true,
                include_predicted_host: true,
                ..Default::default()
            },
        )
        .await?;

    let expected_version: config_version::ConfigVersion = match request.if_version_match {
        Some(version) => version.parse().map_err(CarbideError::from)?,
        None => machine.version,
    };

    db::machine::update_metadata(&mut txn, &machine_id, expected_version, metadata).await?;

    txn.commit().await?;

    Ok(tonic::Response::new(()))
}

/// `force_delete_bmc_records` removes discovery records and, when requested,
/// the BMC interface only while its captured identity still belongs to this
/// machine. Discovery rows must already be locked before taking interface
/// locks. The return value reports an actual BMC interface deletion.
async fn force_delete_bmc_records(
    txn: &mut sqlx::PgConnection,
    machine_id: &MachineId,
    bmc_info: &BmcInfo,
    delete_bmc_interface: bool,
    release_reserved_addresses: bool,
    locked_explored_endpoints: &HashSet<IpAddr>,
) -> Result<bool, CarbideError> {
    let Some(address) = bmc_info.ip else {
        return Ok(false);
    };
    let Some(interface) =
        db::machine_interface::find_optional_for_update_by_ip(txn, address).await?
    else {
        return Ok(false);
    };
    if Some(interface.id) != bmc_info.machine_interface_id
        || interface.machine_id != Some(*machine_id)
        || Some(interface.mac_address) != bmc_info.mac
        || interface.interface_type != InterfaceType::Bmc
    {
        return Ok(false);
    }

    // An absent discovery row was not locked, so a later insert must survive.
    if locked_explored_endpoints.contains(&address) {
        db::explored_endpoints::delete(txn, address).await?;
    }
    if delete_bmc_interface {
        db::machine_interface::delete(&interface.id, txn, release_reserved_addresses).await?;
    }
    Ok(delete_bmc_interface)
}

/// Runs the DB cleanup transaction for a force-delete.
///
/// Exploration rows precede interface rows, matching Site Explorer's pairing
/// writes. Other writers can still form a deadlock; the caller retries after
/// Postgres rolls back this transaction, leaving the DB unchanged.
///
/// Response flags are accumulated into a local value and returned only after
/// commit. A Postgres rollback does not restore in-memory state, so keeping
/// the response local ensures the caller only ever sees flags that correspond
/// to the committed transaction.
///
/// BMC credential clearing is intentionally excluded: that is an out-of-band
/// operation the caller performs after the transaction commits.
async fn force_delete_cleanup_txn(
    api: &Api,
    host_machine: Option<&HostMachine>,
    dpu_machines: &[DpuMachine],
    identities: &HashMap<MachineId, db::machine::MachineCreationIdentity>,
    request: &rpc::AdminForceDeleteMachineRequest,
    dpf_lease: Option<&db::work_lock_manager::WorkLock>,
) -> Result<rpc::AdminForceDeleteMachineResponse, CarbideError> {
    let mut response = rpc::AdminForceDeleteMachineResponse::default();
    // Admission permit BEFORE the transaction: waiters on the admin-segment
    // advisory lock must queue in memory, not on open pool connections.
    let _admin_admission = db::machine_interface::admin_lock_admission().await;
    let mut txn = api.txn_begin().await?;
    if let Some(lease) = dpf_lease {
        lease.fence_transaction(&mut txn).await?;
    }

    // Advisory-lock the admin segments exclusively before any row locks so
    // the deletion follows the allocator lock order -- segment advisory lock
    // first, then machine interface/address rows (the convention
    // `reconcile_admin_addresses_for_host` documents). This serializes the
    // deletion against the creation, allocation, and reconcile transactions
    // that hold those locks while they touch interface rows, so the two
    // sides can't hold segment locks and interface rows in opposite orders.
    // All admin segments, rather than a set computed from this machine's
    // interfaces: the snapshots predate the BMC work above, and they omit
    // BMC-typed interfaces that `force_cleanup` still row-locks.
    db::machine_interface::lock_all_admin_segments(&mut txn).await?;

    // Borrow just part of the Host and DPU's to avoid expensive-ish cloning into AnyMachine
    struct MachineView<'a> {
        status: &'a MachineStatus,
        id: &'a MachineId,
    }

    let machines: Vec<MachineView> = host_machine
        .iter()
        .map(|machine| MachineView {
            id: &machine.id,
            status: &machine.status,
        })
        .chain(dpu_machines.iter().map(|machine| MachineView {
            id: &machine.id,
            status: &machine.status,
        }))
        .collect();

    let bmc_macs = machines
        .iter()
        .filter_map(|machine| machine.status.bmc_info.mac)
        .collect::<Vec<_>>();

    // Collect underlay MACs before interface rows are deleted so DHCP
    // suppression cleanup still sees them when `delete_bmc_suppressions` is set.
    let dhcp_suppression_macs = if request.delete_bmc_suppressions {
        let machine_ids = machines
            .iter()
            .map(|machine| *machine.id)
            .collect::<Vec<_>>();
        let oob_macs = db::machine_interface::find_by_machine_ids(&mut txn, &machine_ids)
            .await?
            .into_values()
            .flatten()
            .filter(|interface| {
                interface.network_segment_type == Some(NetworkSegmentType::Underlay)
            })
            .map(|interface| interface.mac_address)
            .collect::<Vec<_>>();
        bmc_macs.iter().copied().chain(oob_macs).collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    let mut machines_by_bmc_ip = machines
        .iter()
        .filter_map(|machine| machine.status.bmc_info.ip.map(|address| (address, machine)))
        .collect::<Vec<_>>();
    // Match Site Explorer's pairing order so the two paths do not take
    // endpoint locks in opposite orders.
    machines_by_bmc_ip.sort_by_key(|(address, _)| *address);

    let mut locked_explored_endpoints = HashSet::new();
    for (addr, machine) in machines_by_bmc_ip {
        tracing::info!(
            bmc_ip_address = %addr,
            machine_id = %machine.id,
            "Locking explored endpoint for cleanup",
        );

        // Site Explorer refreshes firmware in machine_topologies before it
        // updates this endpoint. Lock in the same order; force_cleanup later
        // deletes the already-locked topology row.
        db::machine_topology::lock_by_machine_id(&mut txn, machine.id).await?;
        if db::explored_endpoints::lock_by_address(&mut txn, addr).await? {
            locked_explored_endpoints.insert(addr);
        }
    }

    // Lock BMC interfaces before the machine guards. The deletion below
    // reuses these locks after the guards exclude same-ID replacements.
    for machine in &machines {
        if let Some(address) = machine.status.bmc_info.ip {
            let _interface =
                db::machine_interface::find_optional_for_update_by_ip(&mut txn, address).await?;
        }
    }

    // Cleanup can outlive another force-delete of this hardware ID. Lock the
    // interfaces before machines, then exclude replacement rows before looking
    // up ownership so their newer reservations cannot be released here.
    let mut machine_ids = identities.keys().copied().collect::<Vec<_>>();
    machine_ids.sort_unstable();
    db::machine_interface::lock_for_machine_cleanup(&mut txn, &machine_ids).await?;
    let mut current_machine_ids = HashSet::new();
    for machine_id in &machine_ids {
        if identities[machine_id]
            .lock_force_deleting(&mut txn, machine_id)
            .await?
        {
            current_machine_ids.insert(*machine_id);
        }
    }

    let current_dpu_ids = dpu_machines
        .iter()
        .filter(|dpu| current_machine_ids.contains(dpu.id.as_machine_id()))
        .map(|dpu| dpu.id)
        .collect::<Vec<_>>();
    // A reference may commit after lock_for_machine_cleanup scans interfaces but
    // before lock_force_deleting locks the DPU. Lock those late references too;
    // fail for retry instead of waiting on an interface while holding its DPU.
    for dpu_id in &current_dpu_ids {
        if db::machine::try_lock_dpu_attachment_interfaces(txn.as_mut(), dpu_id).await?
            != db::machine::InterfaceAdmission::Acquired
        {
            return Err(CarbideError::FailedPrecondition(format!(
                "DPU {dpu_id} interfaces changed or are busy; retry force deletion"
            )));
        }
    }
    db::machine::check_force_delete_dpu_ownership(
        &mut txn,
        &current_dpu_ids,
        host_machine
            .filter(|host| current_machine_ids.contains(host.id.as_machine_id()))
            .map(|host| host.id),
    )
    .await?;

    if let Some(machine) = host_machine {
        response.host_bmc_interface_associated =
            request.delete_bmc_interfaces && machine.status.bmc_info.ip.is_some();
        response.host_bmc_interface_deleted = current_machine_ids
            .contains(machine.id.as_machine_id())
            && force_delete_bmc_records(
                &mut txn,
                &machine.id,
                &machine.status.bmc_info,
                request.delete_bmc_interfaces,
                request.release_preserved_addresses,
                &locked_explored_endpoints,
            )
            .await?;
    }
    for dpu_machine in dpu_machines {
        response.dpu_bmc_interface_associated |=
            request.delete_bmc_interfaces && dpu_machine.status.bmc_info.ip.is_some();
        response.dpu_bmc_interface_deleted |= current_machine_ids
            .contains(dpu_machine.id.as_machine_id())
            && force_delete_bmc_records(
                &mut txn,
                &dpu_machine.id,
                &dpu_machine.status.bmc_info,
                request.delete_bmc_interfaces,
                request.release_preserved_addresses,
                &locked_explored_endpoints,
            )
            .await?;
    }

    if let Some(machine) = host_machine {
        let current = current_machine_ids.contains(machine.id.as_machine_id());
        // Lock current ownership before `force_cleanup` clears it, excluding
        // IDs already reassigned. Restrict deletion to captured IDs below:
        // the response identifies interfaces from this request's snapshot.
        let owned_interfaces = if request.delete_interfaces && current {
            db::machine_interface::find_by_machine_id_for_update(&mut txn, &machine.id).await?
        } else {
            Vec::new()
        };
        if current {
            db::machine::force_cleanup(&mut txn, &machine.id).await?;
        }

        if request.delete_interfaces {
            for interface in owned_interfaces.iter().filter(|interface| {
                machine
                    .status
                    .interfaces
                    .iter()
                    .any(|captured| captured.id == interface.id)
            }) {
                // The delete retains each row's boot interface pair in
                // `retained_boot_interfaces`, so a re-ingested machine
                // recovers its boot target before its first DHCP.
                db::machine_interface::delete(
                    &interface.id,
                    &mut txn,
                    request.release_preserved_addresses,
                )
                .await?;
            }
            response.host_interfaces_deleted = true;
        }

        if current {
            db::attestation::ek_cert_verification_status::delete_ca_verification_status_by_machine_id(
                &mut txn,
                &machine.id,
            )
            .await
            .inspect_err(|e| {
                tracing::error!(
                    machine_id = %machine.id,
                    error = %e,
                    "Could not remove EK certificate status",
                );
            })?;
        }
    }

    for dpu_machine in dpu_machines {
        if !current_machine_ids.contains(dpu_machine.id.as_machine_id()) {
            // This captured machine row is gone or has been replaced. Skip its
            // machine-scoped cleanup; this says nothing about earlier optional
            // MAC-based cleanup. Do not select the replacement's pool ownership.
            response.dpu_interfaces_deleted |= request.delete_interfaces;
            continue;
        }
        let owner_id = dpu_machine.id.to_string();
        // Force deletion includes Admin loopbacks. Release each IP before its DPU row disappears.
        let removed = db::vpc_dpu_loopback::delete_for_dpu(&dpu_machine.id, &mut txn, true).await?;
        carbide_machine_controller::handler::release_removed_vpc_dpu_loopbacks(
            &api.instrumentation,
            &api.resource_pool_registry,
            &api.common_pools,
            &mut txn,
            removed,
        )
        .await?;

        if let Some(owned) = api
            .resource_pool_registry
            .find_owned(
                &api.common_pools.ethernet.pool_loopback_ip,
                &mut txn,
                model::resource_pool::OwnerType::Machine,
                &owner_id,
                DPU_IPV4_LOOPBACK_SLOT,
            )
            .await?
        {
            let loopback_ip = *owned.value();
            match owned.release(&api.instrumentation, &mut txn).await? {
                ConditionalWrite::Applied(()) => {}
                ConditionalWrite::NotApplied(ResourcePoolAllocationNotOwned) => {
                    return Err(CarbideError::FailedPrecondition(format!(
                        "DPU `{}` no longer owns loopback IP `{loopback_ip}`",
                        dpu_machine.id,
                    )));
                }
            }
        } else {
            // A result that arrives during deletion belongs to the captured
            // request. Recovery cancels it after this transaction commits.
            api.resource_pool_registry
                .request_cancellation(
                    &mut txn,
                    model::resource_pool::OwnerType::Machine,
                    &owner_id,
                    DPU_IPV4_LOOPBACK_SLOT,
                )
                .await?;
        }

        // Ownership remains authoritative when a concurrent backfill made
        // the machine snapshot's IPv6 field stale.
        if let Some(owned) = api
            .resource_pool_registry
            .find_owned(
                &api.common_pools.ethernet.pool_loopback_ip_v6,
                &mut txn,
                model::resource_pool::OwnerType::Machine,
                &owner_id,
                DPU_IPV6_LOOPBACK_SLOT,
            )
            .await?
        {
            let loopback_ip_v6 = *owned.value();
            match owned.release(&api.instrumentation, &mut txn).await? {
                ConditionalWrite::Applied(()) => {}
                ConditionalWrite::NotApplied(ResourcePoolAllocationNotOwned) => {
                    return Err(CarbideError::FailedPrecondition(format!(
                        "DPU `{}` no longer owns loopback IP `{loopback_ip_v6}`",
                        dpu_machine.id,
                    )));
                }
            }
        } else {
            api.resource_pool_registry
                .request_cancellation(
                    &mut txn,
                    model::resource_pool::OwnerType::Machine,
                    &owner_id,
                    DPU_IPV6_LOOPBACK_SLOT,
                )
                .await?;
        }

        db::network_devices::dpu_to_network_device_map::delete(&mut txn, &dpu_machine.id).await?;

        // Ownership remains authoritative when the machine snapshot has no ASN.
        if let Some(owned) = api
            .resource_pool_registry
            .find_owned(
                &api.common_pools.ethernet.pool_fnn_asn,
                &mut txn,
                model::resource_pool::OwnerType::Machine,
                &owner_id,
                DPU_ASN_SLOT,
            )
            .await?
        {
            let asn = *owned.value();
            match owned.release(&api.instrumentation, &mut txn).await? {
                ConditionalWrite::Applied(()) => {}
                ConditionalWrite::NotApplied(ResourcePoolAllocationNotOwned) => {
                    return Err(CarbideError::FailedPrecondition(format!(
                        "DPU `{}` no longer owns ASN `{asn}`",
                        dpu_machine.id,
                    )));
                }
            }
        } else {
            api.resource_pool_registry
                .request_cancellation(
                    &mut txn,
                    model::resource_pool::OwnerType::Machine,
                    &owner_id,
                    DPU_ASN_SLOT,
                )
                .await?;
        }
        let owned_interfaces = if request.delete_interfaces {
            db::machine_interface::find_by_machine_id_for_update(&mut txn, &dpu_machine.id).await?
        } else {
            Vec::new()
        };
        db::machine::force_cleanup(&mut txn, &dpu_machine.id).await?;

        if request.delete_interfaces {
            for interface in owned_interfaces.iter().filter(|interface| {
                dpu_machine
                    .status
                    .interfaces
                    .iter()
                    .any(|captured| captured.id == interface.id)
            }) {
                db::machine_interface::delete(
                    &interface.id,
                    &mut txn,
                    request.release_preserved_addresses,
                )
                .await?;
            }
            response.dpu_interfaces_deleted = true;
        }
    }

    // Optional permanent wipe: drop retained boot pairs written by interface
    // deletes above (and any leftover BMC MAC entries).
    if request.delete_retained_boot_interfaces {
        for machine in &machines {
            if let Some(bmc_mac) = machine.status.bmc_info.mac {
                db::retained_boot_interface::take_by_mac(&mut txn, bmc_mac, None).await?;
            }
            for interface in &machine.status.interfaces {
                db::retained_boot_interface::take_by_mac(&mut txn, interface.mac_address, None)
                    .await?;
            }
        }
    }

    if request.delete_bmc_suppressions {
        db::bmc_suppression::delete_many(
            &mut txn,
            &bmc_macs,
            BmcSuppressionSubsystem::SiteExplorer,
        )
        .await?;
        db::bmc_suppression::delete_many(
            &mut txn,
            &dhcp_suppression_macs,
            BmcSuppressionSubsystem::Dhcp,
        )
        .await?;
    }

    if let Some(host) = host_machine
        && host.config.dpf.used_for_ingestion
        && current_machine_ids.contains(host.id.as_machine_id())
    {
        db::dpf_bmc_rotation::detach(&mut txn, &host.id, &bmc_macs).await?;
        let recovering = db::dpf_bmc_rotation::detached_macs(&mut *txn, &bmc_macs).await?;
        let released = bmc_macs
            .iter()
            .copied()
            .filter(|mac| !recovering.contains(mac))
            .collect::<Vec<_>>();
        db::bmc_suppression::delete_many_for_source(
            &mut txn,
            &released,
            BmcSuppressionSubsystem::SiteExplorer,
            BmcSuppressionSource::BmcCredentialRotation,
        )
        .await?;
    }

    txn.commit().await?;

    Ok(response)
}

struct PreparedForceDelete {
    response: rpc::AdminForceDeleteMachineResponse,
    host_machine: Option<HostMachine>,
    dpu_machines: Vec<DpuMachine>,
    // Empty only while network_ready is false: that result returns before cleanup.
    // A cleanup-ready result records every host and DPU before preparation commits.
    identities: HashMap<MachineId, db::machine::MachineCreationIdentity>,
    instance_id: Option<InstanceId>,
    network_ready: bool,
}

const FORCE_DELETE_PREPARATION_TIMEOUT: Duration = Duration::from_secs(300);

enum ForceDeleteAttempt {
    Prepared(Option<Box<PreparedForceDelete>>),
    Retry(Option<db::machine::ForceDeleteLock>),
}

/// Bound preparation from handler entry while honoring a shorter deadline from
/// listener receipt. Malformed metadata does not remove the server cap.
fn force_delete_preparation_deadline<T>(request: &Request<T>) -> tokio::time::Instant {
    let limit = tokio::time::Instant::now() + FORCE_DELETE_PREPARATION_TIMEOUT;
    grpc_request_deadline(request)
        .ok()
        .flatten()
        .map_or(limit, |caller| caller.min(limit))
}

fn force_delete_statement_timeout(deadline: tokio::time::Instant) -> Result<Duration, Status> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(CarbideError::ForceDeletePreparationDeadlineExceeded.into());
    }
    // Round up for PostgreSQL's millisecond resolution; the outer timer owns
    // the exact deadline. A shorter operator statement limit remains in force.
    Ok(Duration::from_millis(remaining.as_millis() as u64 + 1))
}

fn force_delete_wait_error(error: db::DatabaseError, deadline: tokio::time::Instant) -> Status {
    let error = CarbideError::from(error);
    if tokio::time::Instant::now() >= deadline && error.pg_sqlstate().as_deref() == Some("57014") {
        tracing::warn!(%error, "Force-delete SQL cancellation arrived after the preparation deadline");
        CarbideError::ForceDeletePreparationDeadlineExceeded.into()
    } else {
        error.into()
    }
}

// The guard owns the session before BEGIN, including cancellation during setup.
// Every retry ends its transaction before borrowing a session for the wait.
async fn prepare_force_delete_machine_phase(
    api: &Api,
    request: &rpc::AdminForceDeleteMachineRequest,
    issued_by: Option<&str>,
    deadline: tokio::time::Instant,
) -> Result<Option<PreparedForceDelete>, Status> {
    let mut logged_machine = None;
    loop {
        force_delete_statement_timeout(deadline)?;
        let mut session = db::DbSessionGuard::acquire(api.pg_pool()).await?;
        let statement_timeout = force_delete_statement_timeout(deadline)?;
        let mut txn = session
            .begin_with_statement_timeout(statement_timeout)
            .await?;
        let attempt =
            prepare_force_delete_attempt(api, request, issued_by, &mut logged_machine, &mut txn)
                .await;
        match attempt {
            Ok(ForceDeleteAttempt::Prepared(None)) => {
                // Absence made no changes. Dropping the transaction queues its rollback;
                // do not turn this successful no-op into a fallible COMMIT.
                drop(txn);
                session.return_to_pool();
                return Ok(None);
            }
            Ok(ForceDeleteAttempt::Prepared(Some(prepared))) => {
                force_delete_statement_timeout(deadline)?;
                txn.commit().await?;
                session.return_to_pool();
                return Ok(Some(*prepared));
            }
            Ok(ForceDeleteAttempt::Retry(dependency)) => {
                txn.rollback().await?;
                session.return_to_pool();
                if let Some(dependency) = dependency {
                    db::machine::wait_for_force_delete_lock(
                        api.pg_pool(),
                        &dependency,
                        force_delete_statement_timeout(deadline)?,
                    )
                    .await
                    .map_err(|error| force_delete_wait_error(error, deadline))?;
                }
            }
            Err(error) => {
                match txn.rollback().await {
                    Ok(()) => session.return_to_pool(),
                    Err(rollback_error) => tracing::warn!(
                        error = %rollback_error,
                        "Force-delete preparation rollback failed after an attempt error",
                    ),
                }
                return Err(error);
            }
        }
    }
}

/// Recheck address, MAC, and hostname selectors after an await. Literal IDs
/// never retarget another Machine; the locked lookup handles their disappearance.
async fn force_delete_selection_changed(
    txn: &mut db::Transaction<'_>,
    query: &str,
    selected: MachineId,
) -> Result<bool, db::DatabaseError> {
    Ok(query.parse::<MachineId>().is_err()
        && db::machine::find_by_query(&mut *txn, query)
            .await?
            .map(|machine| machine.id)
            != Some(selected))
}

/// Preserve refusal precedence for both an admitted host and a host with busy
/// interfaces. The caller must verify the selection before returning the error.
fn force_delete_host_refusal(
    api: &Api,
    request: &rpc::AdminForceDeleteMachineRequest,
    host: &HostMachine,
    instance_id: Option<InstanceId>,
) -> Option<CarbideError> {
    let message =
        if host.config.instance_type_id.is_some() && !request.allow_delete_with_instance_type {
            format!(
                "association with instance type must be removed before deleting machine {}",
                host.id
            )
        } else if instance_id.is_some() && !request.allow_delete_with_instance {
            format!(
                "attached instance must be removed before deleting machine {}",
                host.id
            )
        } else if host.config.dpf.used_for_ingestion
            && api.dpf_sdk.is_none()
            && !request.allow_delete_with_orphaned_dpf_crds
        {
            format!(
                "failed force-delete host {}: DPF was used for ingestion \
                    but DPF is not configured. use \
                    --allow-delete-with-orphaned-dpf-crds to proceed, \
                    though this will require manual cleanup of DPF CRDs",
                host.id
            )
        } else {
            return None;
        };
    Some(CarbideError::FailedPrecondition(message))
}

/// Attempt preparation without waiting on a detected busy row. Retry and error
/// results require rollback of the entire attempt, including earlier writes.
async fn prepare_force_delete_attempt(
    api: &Api,
    request: &rpc::AdminForceDeleteMachineRequest,
    issued_by: Option<&str>,
    logged_machine: &mut Option<MachineId>,
    txn: &mut db::Transaction<'_>,
) -> Result<ForceDeleteAttempt, Status> {
    let query = &request.host_query;
    let mut response = rpc::AdminForceDeleteMachineResponse {
        all_done: true,
        ..Default::default()
    };

    // Serialize the Admin switch with routing-policy writers and other
    // force-delete calls. Take the routing lock before any Machine row locks.
    db::tenant_prefix_overlap::lock_checks(&mut *txn).await?;
    let machine = match db::machine::find_by_query(&mut *txn, query).await? {
        Some(machine) => machine,
        None => {
            // Discovery can rename a predicted host while an isolated lock wait
            // runs. Losing that key does not prove the host was deleted. Keep the
            // former NotFound response instead of reporting false completion.
            if let Some(previous) = logged_machine
                && previous.machine_type().is_predicted_host()
                && query.parse::<MachineId>().ok() == Some(*previous)
            {
                return Err(CarbideError::NotFoundError {
                    kind: "Machine",
                    id: previous.to_string(),
                }
                .into());
            }
            return Ok(ForceDeleteAttempt::Prepared(None));
        }
    };
    log_machine_id(&machine.id);

    if *logged_machine != Some(machine.id) {
        let serial = machine
            .status
            .hardware_info
            .as_ref()
            .and_then(|hw| hw.dmi_data.as_ref())
            .map(|dmi| dmi.product_serial.as_str())
            .unwrap_or("unknown");

        tracing::info!(
            query = %query,
            machine_id = %machine.id,
            serial,
            issued_by = ?issued_by,
            "Admin force-delete machine request",
        );
        *logged_machine = Some(machine.id);
    }

    let selected_machine_id = machine.id;
    // Refuse the selected Machine before waiting on deletion dependencies.
    // Deletion still checks consent again under the admitted Machine locks.
    if machine.config.instance_type_id.is_some() && !request.allow_delete_with_instance_type {
        return Err(CarbideError::FailedPrecondition(format!(
            "association with instance type must be removed before deleting machine {}",
            machine.id
        ))
        .into());
    }
    let queried_dpu_id = match machine.id.host_or_dpu_id() {
        HostOrDpuId::Dpu(id) => Some(id),
        HostOrDpuId::Host(_) => None,
    };
    let (host_machine_id, mut dpu_machines) = match machine.id.host_or_dpu_id() {
        HostOrDpuId::Dpu(dpu_machine_id) => {
            // Only the host ID is needed before admission. Read its full snapshot
            // after row and interface locks protect the attachment below.
            if let Some((host_id, _)) =
                db::machine::lookup_host_id_and_state_by_dpu_machine_id(&mut *txn, &dpu_machine_id)
                    .await?
            {
                tracing::info!(
                    host_machine_id = %host_id,
                    dpu_machine_id = %machine.id,
                    "Found host machine",
                );
                (Some(host_id), Vec::new())
            } else {
                // Fence new attachment FKs before treating this DPU as orphaned.
                // Never wait for history while retaining this DPU or routing.
                if !db::machine::try_lock_by_id_for_update(txn.as_mut(), &dpu_machine_id.into())
                    .await?
                {
                    return Ok(ForceDeleteAttempt::Retry(Some(
                        db::machine::ForceDeleteLock::Machine(dpu_machine_id.into()),
                    )));
                }
                match db::machine::try_lock_dpu_attachment_interfaces(txn.as_mut(), &dpu_machine_id)
                    .await?
                {
                    db::machine::InterfaceAdmission::Acquired => {}
                    db::machine::InterfaceAdmission::Contended(interface_id) => {
                        return Ok(ForceDeleteAttempt::Retry(Some(
                            db::machine::ForceDeleteLock::Interface(interface_id),
                        )));
                    }
                    db::machine::InterfaceAdmission::Changed => {
                        return Ok(ForceDeleteAttempt::Retry(None));
                    }
                }
                if db::machine::lookup_host_state_by_dpu_machine_id(&mut *txn, &dpu_machine_id)
                    .await?
                    .is_some()
                {
                    return Ok(ForceDeleteAttempt::Retry(None));
                }
                let Some(current_dpu) = db::machine::find_one(
                    &mut *txn,
                    &dpu_machine_id,
                    MachineSearchConfig::default(),
                )
                .await?
                else {
                    return Ok(ForceDeleteAttempt::Retry(None));
                };
                (None, vec![current_dpu])
            }
        }
        HostOrDpuId::Host(host_id) => (Some(host_id), Vec::new()),
    };

    // Lock a retained service Instance before its Machine, matching service activation and IB
    // updates. Endpoint-free force deletion keeps its separate post-ForceDeletion Instance lock.
    let graceful_instance_id = if !request.allow_delete_with_orphaned_dpf_crds
        && let Some(host_machine_id) = &host_machine_id
        && let Some(instance_id) =
            db::instance::find_id_by_machine_id(&mut *txn, host_machine_id).await?
        && !db::instance::find_service_vpc_memberships(&mut *txn, instance_id)
            .await?
            .is_empty()
    {
        if !db::instance::try_lock_force_delete_instance(txn.as_mut(), instance_id).await? {
            return Ok(ForceDeleteAttempt::Retry(Some(
                db::machine::ForceDeleteLock::Instance(instance_id),
            )));
        }
        Some(instance_id)
    } else {
        None
    };

    let host_machine = if let Some(host_machine_id) = host_machine_id {
        // Do not retain the shared routing advisory while waiting for the host.
        if !db::machine::try_lock_by_id_for_update(txn.as_mut(), &host_machine_id.into()).await? {
            return Ok(ForceDeleteAttempt::Retry(Some(
                db::machine::ForceDeleteLock::Machine(host_machine_id.into()),
            )));
        }

        // Preserve the direct-host refusal before even entering an interface
        // statement, which can wait for a table lock despite SKIP LOCKED.
        if !request.allow_delete_with_instance
            && queried_dpu_id.is_none()
            && let Some(instance_id) =
                db::instance::find_id_by_machine_id(&mut *txn, &host_machine_id).await?
        {
            if force_delete_selection_changed(txn, query, selected_machine_id).await? {
                return Ok(ForceDeleteAttempt::Retry(None));
            }
            let host =
                db::machine::find_one(&mut *txn, &host_machine_id, MachineSearchConfig::default())
                    .await?
                    .ok_or_else(|| CarbideError::NotFoundError {
                        kind: "Machine",
                        id: host_machine_id.to_string(),
                    })?;
            if let Some(error) = force_delete_host_refusal(api, request, &host, Some(instance_id)) {
                return Err(error.into());
            }
        }

        match db::machine::try_lock_host_interfaces(txn.as_mut(), &host_machine_id).await? {
            db::machine::InterfaceAdmission::Acquired => {}
            db::machine::InterfaceAdmission::Contended(interface_id) => {
                // A denied request does not need the interface lock. The host
                // row protects its config; recheck the selector and DPU link
                // before refusing a host whose interfaces we could not lock.
                let host = db::machine::find_one(
                    &mut *txn,
                    &host_machine_id,
                    MachineSearchConfig::default(),
                )
                .await?
                .ok_or_else(|| CarbideError::NotFoundError {
                    kind: "Machine",
                    id: host_machine_id.to_string(),
                })?;
                let instance_id = if host.config.instance_type_id.is_some()
                    && !request.allow_delete_with_instance_type
                {
                    None // A type refusal must not wait for an Instance read.
                } else {
                    db::instance::find_id_by_machine_id(&mut *txn, &host.id).await?
                };
                if let Some(error) = force_delete_host_refusal(api, request, &host, instance_id) {
                    if force_delete_selection_changed(txn, query, selected_machine_id).await? {
                        return Ok(ForceDeleteAttempt::Retry(None));
                    }
                    if let Some(dpu_id) = queried_dpu_id
                        && db::machine::lookup_host_id_and_state_by_dpu_machine_id(
                            &mut *txn, &dpu_id,
                        )
                        .await?
                        .map(|(id, _)| id)
                            != Some(host_machine_id)
                    {
                        return Ok(ForceDeleteAttempt::Retry(None));
                    }
                    return Err(error.into());
                }
                return Ok(ForceDeleteAttempt::Retry(Some(
                    db::machine::ForceDeleteLock::Interface(interface_id),
                )));
            }
            db::machine::InterfaceAdmission::Changed => {
                return Ok(ForceDeleteAttempt::Retry(None));
            }
        }

        dpu_machines =
            db::machine::find_dpus_by_host_machine_id(&mut *txn, &host_machine_id).await?;
        if queried_dpu_id.is_some_and(|id| !dpu_machines.iter().any(|dpu| dpu.id == id)) {
            return Ok(ForceDeleteAttempt::Retry(None));
        }

        let host_machine =
            db::machine::find_one(&mut *txn, &host_machine_id, MachineSearchConfig::default())
                .await?
                .ok_or_else(|| CarbideError::NotFoundError {
                    kind: "Machine",
                    id: host_machine_id.to_string(),
                })?;

        tracing::info!(
            dpu_machine_ids = ?dpu_machines.iter().map(|machine| &machine.id).collect::<Vec<_>>(),
            "Found DPU machines",
        );
        Some(host_machine)
    } else {
        None
    };

    if let Some(host_machine) = &host_machine {
        let instance_id = if host_machine.config.instance_type_id.is_some()
            && !request.allow_delete_with_instance_type
        {
            None // Preserve the type refusal before reading the Instance.
        } else {
            db::instance::find_id_by_machine_id(&mut *txn, &host_machine.id).await?
        };
        if let Some(error) = force_delete_host_refusal(api, request, host_machine, instance_id) {
            if force_delete_selection_changed(txn, query, selected_machine_id).await? {
                return Ok(ForceDeleteAttempt::Retry(None));
            }
            return Err(error.into());
        }

        if graceful_instance_id.is_some() && instance_id != graceful_instance_id {
            return Ok(ForceDeleteAttempt::Retry(None));
        }
    }

    // Keep the Instance and its controller active until service endpoints have observed removal;
    // terminal ForceDeletion would stop that controller and strand their allocations.
    let service_instance_id = if !request.allow_delete_with_orphaned_dpf_crds
        && let Some(machine) = &host_machine
        && let Some(instance_id) =
            db::instance::find_id_by_machine_id(&mut *txn, &machine.id).await?
        && !db::instance::find_service_vpc_memberships(&mut *txn, instance_id)
            .await?
            .is_empty()
    {
        // Orphan consent applies only to the request that supplied it. A terminal Machine no
        // longer reconciles attachments, so this poll cannot resume graceful cleanup.
        if matches!(machine.state.value, ManagedHostState::ForceDeletion) {
            if force_delete_selection_changed(txn, query, selected_machine_id).await? {
                return Ok(ForceDeleteAttempt::Retry(None));
            }
            return Err(CarbideError::FailedPrecondition(format!(
                "instance {instance_id} retains service VPC endpoints; wait for observed service-network cleanup before force deletion",
            ))
            .into());
        }
        // A newly committed endpoint requires a fresh Instance-before-Machine lock order.
        // Retry instead of acquiring its Instance lock while holding the Machine lock.
        if graceful_instance_id != Some(instance_id) {
            return Ok(ForceDeleteAttempt::Retry(None));
        }
        Some(instance_id)
    } else {
        None
    };

    // Conclusive host refusals do not need the queried DPU lock. Admit and
    // refresh that DPU before checking its own consent or preparing changes.
    if host_machine.is_some()
        && let Some(queried_dpu_id) = queried_dpu_id
        && let Some(dpu) = dpu_machines.iter_mut().find(|dpu| dpu.id == queried_dpu_id)
    {
        if !db::machine::try_lock_by_id_for_no_key_update(txn.as_mut(), &queried_dpu_id.into())
            .await?
        {
            return Ok(ForceDeleteAttempt::Retry(Some(
                db::machine::ForceDeleteLock::MachineNonKey(queried_dpu_id.into()),
            )));
        }
        let Some(current) =
            db::machine::find_one(&mut *txn, &queried_dpu_id, MachineSearchConfig::default())
                .await?
        else {
            return Ok(ForceDeleteAttempt::Retry(None));
        };
        *dpu = current;
    }

    if force_delete_selection_changed(txn, query, selected_machine_id).await? {
        return Ok(ForceDeleteAttempt::Retry(None));
    }

    if let Some(queried_dpu_id) = queried_dpu_id
        && let Some(dpu) = dpu_machines.iter().find(|dpu| dpu.id == queried_dpu_id)
        && dpu.config.instance_type_id.is_some()
        && !request.allow_delete_with_instance_type
    {
        return Err(CarbideError::FailedPrecondition(format!(
            "association with instance type must be removed before deleting machine {}",
            dpu.id
        ))
        .into());
    }

    dpu_machines.sort_unstable_by_key(|machine| machine.id);
    // A committed pending observation permits a prompt response when row
    // admission is busy. Free rows must still be checked for conflicting owners.
    let mut observed_pending_admin_ack = service_instance_id.is_none()
        && host_machine.as_ref().is_some_and(|host| {
            host.force_delete_requires_admin_ack == Some(true)
                && matches!(host.state.value, ManagedHostState::ForceDeletion)
                && host.network_config.use_admin_network.unwrap_or(true)
                && dpu_machines
                    .iter()
                    .all(|dpu| matches!(dpu.state.value, ManagedHostState::ForceDeletion))
                && dpu_machines.iter().any(|dpu| {
                    !dpu.managed_host_network_config_version_synced(host.network_config.version)
                })
        });
    let mut pending_admin_ack = false;
    // Service removal acquires the DPU locks in its write helpers. Polling
    // already requested removal does not need to wait for unchanged DPUs.
    if service_instance_id.is_none()
        && let Some(host_machine) = &host_machine
    {
        // Reports can hold the DPU row before a host interface. Never block
        // on that row while retaining the host and its interfaces.
        for dpu in &dpu_machines {
            // Upgrade the queried DPU too: its earlier non-key lock protects
            // type consent, but permits a new attachment's foreign-key lock.
            if !db::machine::try_lock_by_id_for_update(txn.as_mut(), &dpu.id.into()).await? {
                if observed_pending_admin_ack {
                    pending_admin_ack = true;
                    break;
                }
                return Ok(ForceDeleteAttempt::Retry(Some(
                    db::machine::ForceDeleteLock::Machine(dpu.id.into()),
                )));
            }
        }
        if !pending_admin_ack {
            // The selected host's interfaces keep its cohort stable. Refresh state
            // after admission and retain ID order for the later history acquisitions.
            dpu_machines =
                db::machine::find_dpus_by_host_machine_id(&mut *txn, &host_machine.id).await?;
            dpu_machines.sort_unstable_by_key(|machine| machine.id);
            // A refreshed nonterminal DPU needs ordinary admission before writes.
            observed_pending_admin_ack &= dpu_machines
                .iter()
                .all(|dpu| matches!(dpu.state.value, ManagedHostState::ForceDeletion));
        }
    }

    // Recheck mutable selectors after admission or the pending observation.
    if force_delete_selection_changed(txn, query, selected_machine_id).await? {
        return Ok(ForceDeleteAttempt::Retry(None));
    }

    let mut retire_initial_firmware = false;
    if let Some(host_machine) = &host_machine {
        let host_machine_id = host_machine.id;
        // Keep recovery evidence until the firmware operation has finished.
        // A host can then be retired even if later platform discovery cannot finish.
        if let Some(baseline) =
            db::nic_firmware::baseline::find(txn.as_pgconn(), host_machine_id).await?
            && let Some(
                InitialNicFirmwareStage::Requalifying { .. }
                | InitialNicFirmwareStage::Checked { .. },
            ) = &baseline.initial_preparation
        {
            let firmware_finished = match host_machine.current_state() {
                ManagedHostState::NicFirmwareUpdating { operation } => {
                    matches!(operation.phase, NicFirmwarePhase::Failed { .. })
                }
                _ => true,
            };
            let hardware_command_pending = host_machine
                .status
                .hardware_dispatch
                .as_ref()
                .is_some_and(|dispatch| dispatch.is_pending());
            let can_retire = firmware_finished
                && baseline.restoring.is_none()
                // A MAC-selected card's write may be stored under its learned GUID.
                // Retirement must preserve every unresolved write, regardless of alias.
                && baseline.writes.is_empty()
                && !hardware_command_pending;
            if !can_retire {
                let recovery = match host_machine.current_state() {
                    ManagedHostState::Failed { .. }
                    | ManagedHostState::NicFirmwareUpdating {
                        operation:
                            NicFirmwareOperation {
                                phase: NicFirmwarePhase::Failed { .. },
                                ..
                            },
                    } => {
                        "operator reconciliation is required; inspect the saved NIC firmware operation before retrying deletion"
                    }
                    _ => "wait for the initial NIC firmware update and post-flash checks to finish",
                };
                return Err(CarbideError::FailedPrecondition(format!(
                    "cannot delete host {host_machine_id}: {recovery} (unresolved firmware writes: {}, lockdown restoration pending: {}, hardware command pending: {hardware_command_pending})",
                    baseline.writes.len(),
                    baseline.restoring.is_some(),
                ))
                .into());
            }
            retire_initial_firmware = true;
        }
    }

    if let Some(host_machine) = &host_machine {
        response.managed_host_machine_id = host_machine.id.to_string();
        if let Some(iface) = host_machine.status.interfaces.first() {
            response.managed_host_machine_interface_id = iface.id.to_string();
        }
        if let Some(ip) = host_machine.status.bmc_info.ip.as_ref() {
            response.managed_host_bmc_ip = ip.to_string();
        }
    }
    if let Some(dpu_machine) = dpu_machines.first() {
        response.dpu_machine_ids = dpu_machines.iter().map(|m| m.id.to_string()).collect();
        // deprecated field:
        response.dpu_machine_id = dpu_machine.id.to_string();

        response.dpu_machine_interface_ids = dpu_machines
            .iter()
            .flat_map(|machine| &machine.status.interfaces)
            .map(|interface| interface.id.to_string())
            .collect();
        if let Some(id) = response.dpu_machine_interface_ids.first() {
            // deprecated field:
            response.dpu_machine_interface_id = id.clone();
        }
        if let Some(ip) = dpu_machine.status.bmc_info.ip.as_ref() {
            response.dpu_bmc_ip = ip.to_string();
        }
    }

    if let (Some(machine), Some(instance_id)) = (&host_machine, service_instance_id) {
        if let std::ops::ControlFlow::Break(id) =
            db::instance::try_terminate_service_vpc_attachments(
                txn.as_mut(),
                instance_id,
                chrono::Utc::now(),
            )
            .await?
        {
            return Ok(ForceDeleteAttempt::Retry(Some(
                db::machine::ForceDeleteLock::Machine(id),
            )));
        }
        let snapshot =
            db::managed_host::load_snapshot(&mut *txn, &machine.id, LoadSnapshotOptions::default())
                .await?
                .ok_or_else(|| CarbideError::NotFoundError {
                    kind: "machine",
                    id: machine.id.to_string(),
                })?;
        // Persist exact IB retirement before soft deletion so late UFM binds remain removable
        // even if a later administrative poll no longer has the original Instance configuration.
        crate::handlers::instance::record_force_delete_retired_ib_memberships(
            txn.as_mut(),
            instance_id,
            &api.instrumentation,
        )
        .await?;
        if snapshot
            .instance
            .as_ref()
            .is_some_and(|instance| instance.deleted.is_none())
        {
            db::instance::mark_as_deleted(instance_id, txn.as_mut()).await?;
        }
        if !snapshot.use_admin_network()
            && let std::ops::ControlFlow::Break(peer_id) =
                force_delete_use_admin_network(api, txn, &snapshot, &[]).await?
        {
            return Ok(ForceDeleteAttempt::Retry(Some(
                db::machine::ForceDeleteLock::MachineNonKey(peer_id),
            )));
        }
        db::machine::record_force_delete_admin_ack_requirement(
            txn.as_mut(),
            &machine.id,
            request.wait_for_instance_dpu,
        )
        .await?;
        response.instance_id = instance_id.to_string();
        response.all_done = false;
        return Ok(ForceDeleteAttempt::Prepared(Some(Box::new(
            PreparedForceDelete {
                response,
                host_machine,
                dpu_machines,
                identities: HashMap::new(),
                instance_id: Some(instance_id),
                network_ready: false,
            },
        ))));
    }

    if !pending_admin_ack {
        // Strong DPU locks fence new attachment FKs. Existing references also
        // need row locks: another host can acquire one without changing its DPU
        // reference. Refuse shared ownership before recording ForceDeletion.
        // Orphan selection already locked these references before resolving ownership.
        if host_machine.is_some() {
            for dpu in &dpu_machines {
                match db::machine::try_lock_dpu_attachment_interfaces(txn.as_mut(), &dpu.id).await?
                {
                    db::machine::InterfaceAdmission::Acquired => {}
                    db::machine::InterfaceAdmission::Contended(_)
                    | db::machine::InterfaceAdmission::Changed
                        if observed_pending_admin_ack =>
                    {
                        pending_admin_ack = true;
                        break;
                    }
                    db::machine::InterfaceAdmission::Contended(interface_id) => {
                        return Ok(ForceDeleteAttempt::Retry(Some(
                            db::machine::ForceDeleteLock::Interface(interface_id),
                        )));
                    }
                    db::machine::InterfaceAdmission::Changed => {
                        return Ok(ForceDeleteAttempt::Retry(None));
                    }
                }
            }
        }
        if !pending_admin_ack {
            db::machine::check_force_delete_dpu_ownership(
                &mut *txn,
                &dpu_machines.iter().map(|dpu| dpu.id).collect::<Vec<_>>(),
                host_machine.as_ref().map(|host| host.id),
            )
            .await?;
        }
    }

    // Only rows that will advance need the history advisory. Graceful removal
    // and polling an existing ForceDeletion do not append state history.
    for (id, state) in host_machine
        .iter()
        .map(|m| (MachineId::from(m.id), &m.state.value))
        .chain(
            dpu_machines
                .iter()
                .map(|m| (MachineId::from(m.id), &m.state.value)),
        )
    {
        if !matches!(state, ManagedHostState::ForceDeletion)
            && !db::machine::try_lock_machine_state_history(txn.as_mut(), &id).await?
        {
            return Ok(ForceDeleteAttempt::Retry(Some(
                db::machine::ForceDeleteLock::StateHistory(id),
            )));
        }
    }

    let mut identities = HashMap::new();
    for machine_id in host_machine
        .iter()
        .map(|machine| MachineId::from(machine.id))
        .chain(
            dpu_machines
                .iter()
                .map(|machine| MachineId::from(machine.id)),
        )
    {
        identities.insert(
            machine_id,
            db::machine::MachineCreationIdentity::capture(&mut *txn, &machine_id).await?,
        );
    }

    // So far we only inspected state - now we start the deletion process
    let mut network_ready = !pending_admin_ack;
    let instance_id = if let Some(host_machine) = &host_machine {
        let already_force_deleting =
            matches!(host_machine.state.value, ManagedHostState::ForceDeletion);
        // The host row remains locked while reading its Instance and
        // network version. Polling preserves `ForceDeletion` and its history.
        if !already_force_deleting {
            db::machine::advance(
                host_machine,
                &mut *txn,
                &ManagedHostState::ForceDeletion,
                None,
            )
            .await?;
            if retire_initial_firmware {
                // ForceDeletion commits before external cleanup. Clear the completed
                // firmware marker with it so a failed cleanup can be retried.
                db::nic_firmware::baseline::update(&mut *txn, host_machine.id, |baseline| {
                    baseline.initial_preparation = None;
                })
                .await?;
            }
        }
        let instance_id = db::instance::find_id_by_machine_id(&mut *txn, &host_machine.id).await?;
        if let Some(instance_id) = instance_id {
            response.instance_id = instance_id.to_string();
        }
        // Record the opt-in before requesting Admin. Retries must keep waiting
        // even if the Instance is gone or the caller omits the option.
        let requires_admin_ack = db::machine::record_force_delete_admin_ack_requirement(
            txn.as_mut(),
            &host_machine.id,
            request.wait_for_instance_dpu && instance_id.is_some(),
        )
        .await?;
        // Keep the pending result even if a DPU acknowledges after our read.
        // Cleanup must use a later attempt with all required DPU locks held.
        if requires_admin_ack && !pending_admin_ack {
            let snapshot = db::managed_host::load_snapshot(
                &mut *txn,
                &host_machine.id,
                LoadSnapshotOptions::default(),
            )
            .await?
            .ok_or_else(|| CarbideError::NotFoundError {
                kind: "machine",
                id: host_machine.id.to_string(),
            })?;
            network_ready = snapshot.managed_host_network_config_version_synced();
            if !snapshot.use_admin_network() {
                if let std::ops::ControlFlow::Break(peer_id) =
                    force_delete_use_admin_network(api, txn, &snapshot, &dpu_machines).await?
                {
                    return Ok(ForceDeleteAttempt::Retry(Some(
                        db::machine::ForceDeleteLock::MachineNonKey(peer_id),
                    )));
                }
                network_ready = false;
            }
        }
        instance_id
    } else {
        None
    };
    for dpu_machine in dpu_machines.iter() {
        if !matches!(dpu_machine.state.value, ManagedHostState::ForceDeletion) {
            db::machine::advance(
                dpu_machine,
                &mut *txn,
                &ManagedHostState::ForceDeletion,
                None,
            )
            .await?;
        }
    }

    // ForceDeletion bypasses the controller's provisioning-exit cleanup.
    // Preserve independently requested suppressions unless their deletion is opted into.
    let bmc_macs = host_machine
        .iter()
        .filter_map(|machine| machine.status.bmc_info.mac)
        .chain(
            dpu_machines
                .iter()
                .filter_map(|machine| machine.status.bmc_info.mac),
        )
        .collect::<Vec<_>>();
    db::bmc_suppression::delete_many_for_source(
        &mut *txn,
        &bmc_macs,
        BmcSuppressionSubsystem::SiteExplorer,
        BmcSuppressionSource::DpfProvisioning,
    )
    .await?;

    if let Some(instance_id) = instance_id {
        // Record the current IB memberships after acquiring the Machine lock,
        // in the same transaction as ForceDeletion. UFM cleanup runs only
        // after this transaction commits.
        crate::handlers::instance::record_force_delete_retired_ib_memberships(
            &mut *txn,
            instance_id,
            &api.instrumentation,
        )
        .await?;
    }

    // Commit the transaction to make the ForceDeletion state visible to other consumers, and to
    // avoid holding a long-running transaction while we issue redfish calls.
    Ok(ForceDeleteAttempt::Prepared(Some(Box::new(
        PreparedForceDelete {
            response,
            host_machine,
            dpu_machines,
            identities,
            instance_id,
            network_ready,
        },
    ))))
}

// Both graceful service removal and terminal deletion write the same Admin
// configuration. Admit every written peer, including BMC-only associations.
/// Try the complete Admin network group before writing its configuration.
/// Break identifies a busy peer; the caller must roll back the whole attempt.
async fn force_delete_use_admin_network(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    snapshot: &ManagedHostStateSnapshot,
    admitted_dpus: &[DpuMachine],
) -> Result<std::ops::ControlFlow<MachineId>, Status> {
    let host = &snapshot.host_snapshot;
    for peer_id in db::machine::find_network_group_peer_ids(txn.as_mut(), &host.id).await? {
        if admitted_dpus
            .iter()
            .any(|dpu| MachineId::from(dpu.id) == peer_id)
        {
            continue;
        }
        if !db::machine::try_lock_by_id_for_no_key_update(txn.as_mut(), &peer_id).await? {
            return Ok(std::ops::ControlFlow::Break(peer_id));
        }
    }
    let mut admin = host.network_config.value.clone();
    admin.use_admin_network = Some(true);
    if let ConditionalWrite::NotApplied(_) = db::machine::try_update_network_config(
        txn.as_mut(),
        &host.id,
        host.network_config.version,
        &admin,
    )
    .await?
    {
        return Err(CarbideError::Internal {
            message: format!("network configuration update for machine {} returned no row at version {} while the machine record was locked", host.id, host.network_config.version),
        }.into());
    }
    if api
        .runtime_config
        .dpu_config
        .restart_ovs_on_use_admin_network_change
    {
        carbide_machine_controller::handler::process_dpu_use_admin_network_state_change(
            txn.as_mut(),
            snapshot,
        )
        .await?;
    }
    Ok(std::ops::ControlFlow::Continue(()))
}

pub(crate) async fn admin_force_delete_machine(
    api: &Api,
    request: Request<rpc::AdminForceDeleteMachineRequest>,
) -> Result<Response<rpc::AdminForceDeleteMachineResponse>, Status> {
    // Keep the preparation bound separate from the later, non-atomic cleanup.
    let deadline = force_delete_preparation_deadline(&request);
    log_request_data(&request);

    let (_metadata, extensions, request) = request.into_parts();
    let issued_by = extensions
        .get::<AuthContext>()
        .and_then(|ctx| ctx.get_external_user_name());

    // Releasing preserved addresses only takes effect while deleting an
    // interface, so reject the flag on its own. The admin CLI's ArgGroup already
    // enforces this, but a direct RPC caller bypasses that check.
    if request.release_preserved_addresses
        && !request.delete_interfaces
        && !request.delete_bmc_interfaces
    {
        return Err(CarbideError::InvalidArgument(
            "force delete with release_preserved_addresses requires either delete_interfaces or delete_bmc_interfaces to be specified"
                .to_string(),
        )
        .into());
    }

    let Some(PreparedForceDelete {
        mut response,
        host_machine,
        dpu_machines,
        identities,
        instance_id,
        network_ready,
    }) = ({
        // Do not embed the large preparation future in the surrounding RPC state.
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => {
                return Err(CarbideError::ForceDeletePreparationDeadlineExceeded.into());
            }
            result = Box::pin(prepare_force_delete_machine_phase(api, &request, issued_by, deadline)) => result?,
        }
    })
    else {
        return Ok(Response::new(rpc::AdminForceDeleteMachineResponse {
            all_done: true,
            ..Default::default()
        }));
    };

    if !network_ready {
        response.all_done = false;
        return Ok(Response::new(response));
    }

    // Note: The following deletion steps are all ordered in an idempotent fashion
    if let Some(instance_id) = instance_id {
        crate::handlers::instance::force_delete_instance(
            instance_id,
            api,
            &mut response,
            request.allow_delete_with_orphaned_dpf_crds,
        )
        .await?;
        if !response.all_done {
            return Ok(Response::new(response));
        }
    }

    // Keep a concurrent delete from doing DPF work against a replacement host.
    let dpf_lease = if let Some(host) = &host_machine
        && host.config.dpf.used_for_ingestion
    {
        let lease = match api
            .work_lock_manager_handle
            .try_acquire_lock(db::dpf_bmc_rotation::work_key(host.id))
            .await
        {
            Ok(lease) => lease,
            Err(db::work_lock_manager::AcquireLockError::WorkAlreadyLocked(_)) => {
                response.all_done = false;
                return Ok(Response::new(response));
            }
            Err(error) => return Err(CarbideError::internal(error.to_string()).into()),
        };
        let live =
            db::machine::find_one(api.pg_pool(), &host.id, MachineSearchConfig::default()).await?;
        let live_identity =
            db::machine::MachineCreationIdentity::capture(api.pg_pool(), host.id.as_machine_id())
                .await?;
        if !live.is_some_and(|live| {
            matches!(live.state.value, ManagedHostState::ForceDeletion)
                && live_identity.created() == identities[host.id.as_machine_id()].created()
        }) {
            return Ok(Response::new(response));
        }
        Some(lease)
    } else {
        None
    };
    if let Some(machine) = &host_machine {
        if let Some(ref ops) = api.dpf_sdk
            && !dpu_machines.is_empty()
        {
            let cleanup_result: Result<bool, CarbideError> = async {
                let host_dpf_id = machine.dpf_id().ok_or_else(|| {
                    CarbideError::internal("BMC MAC not set for host".to_string())
                })?;
                let dpu_device_names: Vec<String> = dpu_machines
                    .iter()
                    .map(|dpu| {
                        dpu.dpf_id().ok_or_else(|| {
                            CarbideError::internal("BMC MAC not set for DPU".to_string())
                        })
                    })
                    .collect::<Result<_, _>>()?;
                ops.force_delete_host(&host_dpf_id, &dpu_device_names)
                    .await
                    .map_err(CarbideError::DpfError)?;
                ops.delete_host_bmc_credential_secrets(&host_dpf_id, &dpu_device_names)
                    .await
                    .map_err(CarbideError::DpfError)
            }
            .await;

            if matches!(cleanup_result, Ok(false)) && !request.allow_delete_with_orphaned_dpf_crds {
                response.all_done = false;
                return Ok(Response::new(response));
            }
            if let Err(error) = cleanup_result {
                if !request.allow_delete_with_orphaned_dpf_crds {
                    return Err(error.into());
                }
                tracing::warn!(
                    machine_id = %machine.id,
                    error = %error,
                    "Continuing force deletion with explicitly orphaned DPF resources",
                );
            }
        }

        if let Some(ip) = machine.status.bmc_info.ip {
            if let Some(bmc_mac_address) = machine.status.bmc_info.mac {
                let ip_address = ip.to_string();
                tracing::info!(
                    bmc_ip_address = %ip,
                    machine_id = %machine.id,
                    "BMC IP and MAC address for machine was found. Trying to perform Bios unlock",
                );

                let access = carbide_utils::redfish::BmcAccessInfo {
                    host: ip_address.clone(),
                    port: machine.status.bmc_info.port,
                    mac_address: bmc_mac_address,
                };
                match api.connect_bmc(&access).await {
                    Ok(bmc) => {
                        let machine_id = machine.id;
                        let mut host_restart_needed = false;
                        match bmc.lockdown_status().await {
                            Ok(Some(status)) if status.aggregate == LockdownState::Disabled => {
                                tracing::info!(%machine_id, "Bios is not locked down");
                                response.initial_lockdown_state =
                                    format!("{:?}", lockdown_report(&status));
                                response.machine_unlocked = false;
                            }
                            Ok(Some(status)) => {
                                tracing::info!(%machine_id, ?status, "Unlocking BIOS");
                                response.initial_lockdown_state =
                                    format!("{:?}", lockdown_report(&status));
                                response.machine_unlocked = match bmc
                                    .set_lockdown(
                                        LockdownScope::All,
                                        LockdownDesiredState::Disabled,
                                    )
                                    .await
                                {
                                    Ok(supported) => supported,
                                    Err(e) => {
                                        tracing::warn!(%machine_id, error = %e, "Failed to unlock");
                                        false
                                    }
                                };
                                // Dell, at least, needs a reboot after disabling lockdown.  Safest to just do this for everything.
                                host_restart_needed = true;
                            }
                            Ok(None) => {
                                tracing::info!(%machine_id, "BMC has no lockdown to unlock");
                                response.initial_lockdown_state = "".to_string();
                                response.machine_unlocked = false;
                            }
                            Err(e) => {
                                tracing::warn!(%machine_id, error = %e, "Failed to fetch lockdown status");
                                response.initial_lockdown_state = "".to_string();
                                response.machine_unlocked = false;
                            }
                        }

                        if machine.bios_password_set_time.is_some() {
                            // Resolve the credential the device currently carries to
                            // authenticate the clear (table-driven). Best effort: if it
                            // cannot be resolved, skip the clear rather than aborting the
                            // force-delete.
                            let clear_credentials =
                                resolve_host_uefi_clear_credentials(api, bmc_mac_address).await;
                            if let Some(Credentials::UsernamePassword {
                                password: current_password,
                                ..
                            }) = clear_credentials
                            {
                                let clear_result = async {
                                    bmc.bios()?.clear_uefi_password(&current_password).await
                                }
                                .await;
                                match clear_result {
                                    Ok(_) => {
                                        // The UEFI password was reset on the device, so the host no
                                        // longer carries the site-wide UEFI value: drop the host_uefi
                                        // convergence marker (keyed by the host BMC MAC, mirroring where
                                        // it is recorded when the password is set). Best-effort like the
                                        // clear itself -- the machine row is being deleted anyway, so a
                                        // surviving marker would be neutralized by the rotation engine's
                                        // live-device join regardless.
                                        if let Err(e) =
                                            forget_host_uefi_convergence(api, bmc_mac_address).await
                                        {
                                            tracing::warn!(%machine_id, error = %e, "Cleared host UEFI password but failed to delete its credential-rotation marker");
                                        }
                                    }
                                    Err(e) => {
                                        tracing::warn!(%machine_id, error = %e, "Failed to clear host UEFI password while force deleting machine");
                                    }
                                }
                            } else {
                                tracing::warn!(%machine_id, "Could not resolve host UEFI credentials to clear while force deleting machine; skipping clear");
                            }

                            // TODO (spyda): have libredfish return whether the client needs to reboot the host after clearing the host uefi password
                            if machine.bmc_vendor().is_lenovo() {
                                host_restart_needed = true;
                            }
                        }

                        if host_restart_needed {
                            let restart =
                                async { bmc.power()?.set(ResetType::ForceRestart).await }.await;
                            if let Err(e) = restart {
                                tracing::warn!(%machine_id, error = %e, "Failed to reboot host while force deleting machine");
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            machine_id = %machine.id,
                            error = %e,
                            "Failed to connect to the host BMC. Skipping bios unlock",
                        );
                    }
                }
            } else {
                tracing::warn!(
                    machine_id = %machine.id,
                    "Failed to unlock host because the BMC MAC address is missing",
                );
            }
        } else {
            tracing::warn!(
                machine_id = %machine.id,
                "Failed to unlock host because the BMC IP address is missing",
            );
        }
    }

    // Retry the cleanup transaction on deadlock or serialization failure.
    // Both are transient: Postgres aborted our transaction, the conflicting
    // transaction has already committed, and a fresh attempt will succeed
    // once its locks are released. The backoff starts at 50 ms and doubles
    // each attempt (50, 100, 200, 400 ms) for up to five total attempts.
    const MAX_CLEANUP_ATTEMPTS: u32 = 5;
    for attempt in 0..MAX_CLEANUP_ATTEMPTS {
        match force_delete_cleanup_txn(
            api,
            host_machine.as_ref(),
            &dpu_machines,
            &identities,
            &request,
            dpf_lease.as_ref(),
        )
        .await
        {
            Ok(cleanup) => {
                response.host_bmc_interface_associated = cleanup.host_bmc_interface_associated;
                response.host_bmc_interface_deleted = cleanup.host_bmc_interface_deleted;
                response.host_interfaces_deleted = cleanup.host_interfaces_deleted;
                response.dpu_bmc_interface_associated = cleanup.dpu_bmc_interface_associated;
                response.dpu_bmc_interface_deleted = cleanup.dpu_bmc_interface_deleted;
                response.dpu_interfaces_deleted = cleanup.dpu_interfaces_deleted;
                break;
            }
            Err(error)
                if error.is_retryable_transaction_error() && attempt + 1 < MAX_CLEANUP_ATTEMPTS =>
            {
                let delay = Duration::from_millis(50u64 << attempt);
                tracing::warn!(
                    attempt_number = attempt + 1,
                    retry_delay_milliseconds = delay.as_millis(),
                    pg_sqlstate = error.pg_sqlstate().as_deref().unwrap_or("unknown"),
                    error = %error,
                    "force-delete cleanup transaction conflict; retrying",
                );
                tokio::time::sleep(delay).await;
            }
            Err(error) => return Err(error.into()),
        }
    }

    // Do BMC operations outside a transaction to avoid long-running transactions
    if request.delete_bmc_credentials {
        if let Some(machine) = &host_machine {
            clear_bmc_credentials(api, machine).await?;
        }
        for dpu_machine in &dpu_machines {
            // Recovery may already have recorded the active credential and
            // started removing its saved copies. Keep that credential usable.
            if dpf_lease.is_some()
                && let Some(mac) = dpu_machine.status.bmc_info.mac
                && db::dpf_bmc_rotation::get(api.pg_pool(), mac)
                    .await?
                    .is_some_and(|recovery| recovery.detached && !recovery.patch_pending)
            {
                continue;
            }
            clear_bmc_credentials(api, dpu_machine).await?;
        }
    }

    Ok(Response::new(response))
}

/// Retrieves all DPU information including operational state.
pub(crate) async fn get_dpu_info_list(
    api: &Api,
    request: Request<rpc::GetDpuInfoListRequest>,
) -> Result<Response<rpc::GetDpuInfoListResponse>, Status> {
    log_request_data(&request);

    let dpu_list = db::machine::find_dpu_infos(api.pg_pool()).await?;

    let response = rpc::GetDpuInfoListResponse {
        dpu_list: dpu_list.into_iter().map(rpc::DpuInfo::from).collect(),
    };
    Ok(Response::new(response))
}

fn snapshot_map_to_rpc_machines(
    snapshots: HashMap<MachineId, ManagedHostStateSnapshot>,
    sla_config: &model::machine::slas::MachineSlaConfig,
    mut spectrum_x_capabilities_by_machine: HashMap<
        HostMachineId,
        Vec<db::dpa_interface::SpectrumXDeviceCapability>,
    >,
    gpu_chassis_skus_by_bmc_ip: &HashMap<IpAddr, Vec<GpuChassisSku>>,
) -> rpc::MachineList {
    let mut result = rpc::MachineList {
        machines: Vec::with_capacity(snapshots.len()),
    };

    for (machine_id, snapshot) in snapshots {
        let dpu_machine_id = DpuMachineId::try_from(machine_id).ok();
        let (spectrum_x_capabilities, gpu_chassis_skus) = match machine_id.host_or_dpu_id() {
            HostOrDpuId::Host(host_id) => (
                spectrum_x_capabilities_by_machine
                    .remove(&host_id)
                    .map(spectrum_x_capabilities),
                snapshot
                    .host_snapshot
                    .status
                    .bmc_info
                    .ip
                    .and_then(|ip| gpu_chassis_skus_by_bmc_ip.get(&ip)),
            ),
            HostOrDpuId::Dpu(_) => (None, None),
        };
        if let Some(mut rpc_machine) =
            snapshot.into_rpc_machine_state(dpu_machine_id.as_ref(), sla_config)
        {
            if let Some(gpu_chassis_skus) = gpu_chassis_skus
                && let Some(status) = rpc_machine.status.as_mut()
            {
                status.gpu_skus = GpuChassisSku::distinct_skus(gpu_chassis_skus);
                if let Some(discovery_info) = status.discovery_info.as_mut() {
                    for gpu in &mut discovery_info.gpus {
                        gpu.sku = GpuChassisSku::sku_for_gpu_serial(gpu_chassis_skus, &gpu.serial)
                            .map(str::to_owned);
                    }
                }
            }
            if let Some(spectrum_x_capabilities) = spectrum_x_capabilities
                && !spectrum_x_capabilities.is_empty()
            {
                let capabilities = rpc_machine
                    .status
                    .get_or_insert_default()
                    .capabilities
                    .get_or_insert_default();
                capabilities.network.extend(spectrum_x_capabilities);
                capabilities.network.sort_unstable_by(|a, b| {
                    a.name.cmp(&b.name).then(a.device_type.cmp(&b.device_type))
                });
            }
            result.machines.push(rpc_machine);
        }
        // A log message for the None case is already emitted inside
        // managed_host::load_by_machine_ids
    }

    result
}

fn spectrum_x_capabilities(
    devices: Vec<db::dpa_interface::SpectrumXDeviceCapability>,
) -> Vec<rpc::MachineCapabilityAttributesNetwork> {
    devices
        .into_iter()
        .map(|device| rpc::MachineCapabilityAttributesNetwork {
            name: device.device,
            count: device.count,
            vendor: None,
            device_type: Some(rpc::MachineCapabilityDeviceType::SpectrumX as i32),
        })
        .collect()
}

async fn clear_bmc_credentials<ID: MachineIdSubtypeTrait>(
    api: &Api,
    machine: &Machine<ID>,
) -> Result<(), CarbideError> {
    if let Some(mac_address) = machine.status.bmc_info.mac {
        tracing::info!(
            bmc_mac_address = %mac_address,
            machine_id = %machine.id,
            "Cleaning up BMC credentials in vault",
        );
        crate::handlers::credential::delete_bmc_root_credentials_by_mac(api, mac_address).await?;
    }

    Ok(())
}

/// Deletes the `host_uefi` credential-rotation convergence marker for a host,
/// keyed by its BMC MAC. Called after force-delete resets the host UEFI password
/// on the device, where the host no longer carries the site-wide UEFI value.
async fn forget_host_uefi_convergence(
    api: &Api,
    bmc_mac_address: mac_address::MacAddress,
) -> Result<(), CarbideError> {
    let mut txn = api.txn_begin().await?;
    db::credential_rotation::delete_device_converged(
        &mut txn,
        bmc_mac_address,
        db::credential_rotation::CredentialRotationType::HostUefi,
    )
    .await?;
    txn.commit().await?;
    Ok(())
}

pub(crate) async fn get_machine_position_info(
    api: &Api,
    request: Request<rpc::MachinePositionQuery>,
) -> Result<Response<rpc::MachinePositionInfoList>, Status> {
    let request = request.into_inner();

    if request.machine_ids.is_empty() {
        return Err(CarbideError::InvalidArgument(
            "at least one machine ID must be specified".to_string(),
        )
        .into());
    }

    // Translate the machine IDs to BMC IPs. Machines without a usable selected
    // BMC interface are omitted, consistent with how find_machines_by_ids
    // handles missing machines.
    let pairs = db::machine_topology::find_machine_bmc_pairs_by_machine_id(
        api.pg_pool(),
        request.machine_ids,
    )
    .await?;

    // Find the explored endpoints for those BMC IPs
    let explored_endpoints = db::explored_endpoints::find_by_ips(
        api.pg_pool(),
        pairs
            .iter()
            .filter_map(|(machine_id, ip_opt)| match ip_opt {
                Some(ip_str) => ip_str.parse().ok().or_else(|| {
                    tracing::warn!(
                        bmc_ip_address = %ip_str,
                        machine_id = %machine_id,
                        "Failed to parse BMC IP",
                    );
                    None
                }),
                None => {
                    tracing::warn!(
                        machine_id = %machine_id,
                        "Machine has topology but no BMC IP configured",
                    );
                    None
                }
            })
            .collect(),
    )
    .await?;

    // Redo the explored endpoints into a hashmap based on the IP address
    let as_hashmap = explored_endpoints
        .into_iter()
        .map(|x| (x.address.to_string(), x))
        .collect::<HashMap<String, model::site_explorer::ExploredEndpoint>>();

    // Build the response, looking up explored endpoints by BMC IP
    let ret = rpc::MachinePositionInfoList {
        machine_position_info: pairs
            .iter()
            .map(|(machine_id, ip_opt)| {
                let endpoint = ip_opt.as_ref().and_then(|ip| as_hashmap.get(ip));
                let position = endpoint
                    .map(|ep| ep.report.rack_position())
                    .unwrap_or_default();
                rpc::MachinePositionInfo {
                    machine_id: Some(*machine_id),
                    physical_slot_number: position.physical_slot_number,
                    compute_tray_index: position.compute_tray_index,
                    topology_id: position.topology_id,
                    revision_id: position.revision_id,
                    switch_id: endpoint.and_then(|ep| ep.report.switch_id),
                    power_shelf_id: endpoint.and_then(|ep| ep.report.power_shelf_id),
                }
            })
            .collect(),
    };

    Ok(Response::new(ret))
}

pub(crate) async fn update_machine_nv_link_info(
    api: &Api,
    request: Request<rpc::UpdateMachineNvLinkInfoRequest>,
) -> std::result::Result<tonic::Response<()>, tonic::Status> {
    log_request_data(&request);
    let request = request.into_inner();
    let machine_id = convert_and_log_machine_id(request.machine_id.as_ref())?;

    let nvlink_info = request.nvlink_info.ok_or_else(|| {
        CarbideError::from(RpcDataConversionError::MissingArgument("nvlink_info"))
    })?;

    let nvlink_info = MachineNvLinkInfo::try_from(nvlink_info).map_err(CarbideError::from)?;

    let mut txn = api.txn_begin().await?;

    db::machine::update_nvlink_info(&mut txn, &machine_id, nvlink_info).await?;

    txn.commit().await?;

    Ok(tonic::Response::new(()))
}

#[cfg(test)]
mod force_delete_deadline_tests {
    use super::*;
    use crate::api::RequestReceivedAt;

    #[crate::sqlx_test]
    async fn wait_cancellation_status_respects_the_preparation_deadline(pool: sqlx::PgPool) {
        let mut connection = pool.acquire().await.unwrap();
        sqlx::query("SET statement_timeout = '5ms'")
            .execute(&mut *connection)
            .await
            .unwrap();
        for (scenario, expired, expected) in [
            ("shorter operator limit", false, tonic::Code::Internal),
            ("preparation expired", true, tonic::Code::DeadlineExceeded),
        ] {
            let query = "SELECT pg_sleep(0.02)";
            let error = sqlx::query(query)
                .execute(&mut *connection)
                .await
                .unwrap_err();
            assert_eq!(
                error.as_database_error().unwrap().code().as_deref(),
                Some("57014")
            );
            let now = tokio::time::Instant::now();
            let deadline = if expired {
                now - Duration::from_secs(1)
            } else {
                now + Duration::from_secs(10)
            };
            let status = force_delete_wait_error(db::DatabaseError::query(query, error), deadline);
            assert_eq!(status.code(), expected, "{scenario}");
        }
        let status = force_delete_wait_error(
            db::DatabaseError::new("force-delete wait", sqlx::Error::RowNotFound),
            tokio::time::Instant::now() - Duration::from_secs(1),
        );
        assert_eq!(
            status.code(),
            tonic::Code::Internal,
            "preserve unrelated database errors"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn preparation_deadline_preserves_cap_and_original_receipt() {
        for (scenario, header, spent, remaining) in [
            ("missing metadata", None, 0, 300_i64),
            ("malformed metadata", Some("+1S"), 0, 300),
            ("longer caller limit after queueing", Some("600S"), 20, 300),
            ("queue time spent", Some("5S"), 2, 3),
            ("zero caller limit", Some("0n"), 0, 0),
            ("already expired at entry", Some("1S"), 2, -1),
        ] {
            let now = tokio::time::Instant::now();
            let mut request = Request::new(());
            request
                .extensions_mut()
                .insert(RequestReceivedAt(now - Duration::from_secs(spent)));
            if let Some(header) = header {
                request
                    .metadata_mut()
                    .insert("grpc-timeout", header.parse().unwrap());
            }
            let deadline = force_delete_preparation_deadline(&request);
            let expected = if remaining >= 0 {
                now + Duration::from_secs(remaining as u64)
            } else {
                now - Duration::from_secs(remaining.unsigned_abs())
            };
            assert_eq!(deadline, expected, "{scenario}");
            assert_eq!(
                force_delete_statement_timeout(deadline).is_ok(),
                remaining > 0,
                "{scenario}"
            );
        }
    }
}
