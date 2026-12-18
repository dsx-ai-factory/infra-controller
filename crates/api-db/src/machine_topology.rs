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

use carbide_uuid::DbTable;
use carbide_uuid::machine::{
    AsMachineId, DpuMachineId, HostMachineId, MachineId, MachineIdSubtypeTrait,
};
use chrono::{TimeDelta, Utc};
use itertools::Itertools;
use model::bmc_info::BmcInfo;
use model::hardware_info::HardwareInfo;
use model::machine::ManagedHostState;
use model::machine::topology::{DiscoveryData, DpuHostPfInventory, MachineTopology, TopologyData};
use sqlx::PgConnection;

use super::DatabaseError;
use crate::DatabaseResult;
use crate::db_read::DbReader;

#[cfg(test)]
mod test_explicit_columns;
#[cfg(test)]
mod test_host_pfs;

/// Recognizes BF4 registration from current and retained hardware evidence so legacy DPUs avoid PF
/// inventory locks and writes.
///
/// # Arguments
///
/// * `txn` - Reader used to consult retained topology when current hardware does not identify BF4.
/// * `dpu_id` - DPU whose stored hardware and independent classification can supply retained
///   evidence.
/// * `hardware_info` - Current hardware report checked for BF4 before looking up retained evidence.
pub async fn dpu_has_bf4_classification(
    txn: impl DbReader<'_>,
    dpu_id: &DpuMachineId,
    hardware_info: &HardwareInfo,
) -> DatabaseResult<bool> {
    // Preserve authenticated BF4 classification when an older report omits its identifying
    // metadata.
    Ok(hardware_info.is_bf4_dpu()
        || find_latest_by_machine_ids(txn, &[*dpu_id])
            .await?
            .get(dpu_id)
            .is_some_and(|topology| {
                topology.topology.discovery_data.info.is_bf4_dpu()
                    || topology
                        .dpu_host_pf_inventory
                        .as_ref()
                        .is_some_and(|inventory| inventory.is_bf4)
            }))
}

/// Persists authenticated agent PF facts independently of BOM refresh and discovery JSON
/// replacement.
///
/// Callers must authenticate the DPU and validate unique PF identities and nonzero unicast MACs.
/// Acquire any reporting-interface locks first and call this before acquiring machine-row locks.
/// Legacy DPUs return true without taking PF inventory locks or writing inventory. BF4 topology row
/// locks never wait behind another row writer; lock contention or `TryAgain` requires rolling back
/// before retrying. Group locks remain held through the caller's commit. On an error, roll back
/// before retrying. Initial BF4 registration requires configured PF 0 in the current report or
/// protected inventory. Missing first facts are allowed after initialization and during reset;
/// Failed permits them only with retained post-initial history. Protected mappings retain their MAC
/// across omission; a conflicting observation fails without publishing new facts. Valid nonselected
/// observations may change or disappear. Returns whether registration may proceed. Callers must
/// commit valid facts and classification even on false, then reject registration so fresh retries
/// can satisfy the initialization checkpoint.
///
/// # Arguments
///
/// * `txn` - Transaction that callers must commit even on `false` and roll back on errors.
/// * `dpu_id` - Authenticated DPU whose independent PF inventory is checked and updated.
/// * `hardware_info` - Current authenticated report; absent `dpu_info` or empty `host_pfs` supplies
///   no current PF facts.
/// * `pci_controller_id` - Controller whose PF0 must be current or protected unless lifecycle
///   recovery permits omission.
pub async fn record_dpu_host_pfs(
    txn: &mut PgConnection,
    dpu_id: &DpuMachineId,
    hardware_info: &HardwareInfo,
    pci_controller_id: u8,
) -> DatabaseResult<bool> {
    // Keep BF2/BF3 registration independent of BF4 inventory admission and persistence.
    if !dpu_has_bf4_classification(&mut *txn, dpu_id, hardware_info).await? {
        return Ok(true);
    }

    // Never wait for topology while retaining the reporting interface needed by discovery writers.
    let query = "SELECT machine_id FROM machine_topologies WHERE machine_id = $1 FOR UPDATE NOWAIT";
    sqlx::query(query)
        .bind(dpu_id)
        .execute(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    // Try machine rows after topology to preserve the old discovery writer's lock order.
    if !crate::machine::try_lock_group_for_update(txn, dpu_id.as_machine_id()).await? {
        return Err(DatabaseError::TryAgain);
    }
    let topology = find_latest_by_machine_ids(&mut *txn, &[*dpu_id])
        .await?
        .remove(dpu_id)
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "DPU topology",
            id: dpu_id.to_string(),
        })?;
    let previous = topology.dpu_host_pf_inventory.as_ref();
    let mut host_pfs = hardware_info
        .dpu_info
        .as_ref()
        .map(|dpu| dpu.host_pfs.clone())
        .unwrap_or_default();
    let mut protected_host_pfs = previous
        .map(|inventory| inventory.protected_host_pfs.clone())
        .unwrap_or_default();

    // A cached, nonselected observation is insufficient to bind a newly configured target.
    let selected = host_pfs
        .iter()
        .find(|pf| pf.pci_controller_id == pci_controller_id && pf.pf_id == 0);
    let mut ready = selected.is_some()
        || protected_host_pfs
            .iter()
            .any(|pf| pf.pci_controller_id == pci_controller_id && pf.pf_id == 0);
    if !ready {
        // Keep older agents usable after initialization while initial entry still drives fresh PF
        // retries.
        let query = "SELECT host.id, host.controller_state FROM machines host
                     JOIN machine_interfaces link ON link.machine_id = host.id
                     WHERE link.attached_dpu_machine_id = $1 AND host.id != $1
                       AND link.interface_type != 'Bmc' LIMIT 1";
        let host: Option<(HostMachineId, sqlx::types::Json<ManagedHostState>)> =
            sqlx::query_as(query)
                .bind(dpu_id)
                .fetch_optional(&mut *txn)
                .await
                .map_err(|error| DatabaseError::query(query, error))?;
        ready = match host {
            // Keep fresh acquisition retries active until the initial checkpoint permits HostInit.
            None
            | Some((
                _,
                sqlx::types::Json(
                    ManagedHostState::Created
                    | ManagedHostState::ConfigureAstra { .. }
                    | ManagedHostState::DpuDiscoveringState { .. }
                    | ManagedHostState::DPUInit { .. },
                ),
            )) => false,
            // Failure can interrupt first initialization, so the failed state alone proves no
            // completion.
            Some((host_id, sqlx::types::Json(ManagedHostState::Failed { .. }))) => {
                crate::state_history::for_object(
                    &mut *txn,
                    crate::state_history::StateHistoryTableId::Machine,
                    &host_id,
                )
                .await?
                .iter()
                .any(|record| {
                    serde_json::from_str::<ManagedHostState>(&record.state).is_ok_and(|state| {
                        matches!(
                            state,
                            ManagedHostState::HostInit { .. }
                                | ManagedHostState::Ready
                                | ManagedHostState::Assigned { .. }
                                | ManagedHostState::BootConfiguring { .. }
                        )
                    })
                })
            }
            // Keep later lifecycle agents running, including Reset's Admin ACKs, while reingestion
            // enforces PF facts again in DpuDiscoveringState.
            Some(_) => true,
        };
    }

    // Protect explicit or admitted boot authority without sealing provisional initialization rows.
    // Boot-only requests may select another observed PF independently of network-primary state.
    let query = "SELECT link.mac_address FROM machine_interfaces link
                 JOIN machines host ON host.id = link.machine_id
                 WHERE link.attached_dpu_machine_id = $1 AND link.primary_interface
                   AND (host.controller_state->>'state' IN ('hostinit', 'ready', 'assigned', 'bootconfiguring')
                        OR EXISTS(SELECT 1 FROM instances WHERE machine_id = host.id))
                 UNION
                 SELECT boot.desired_mac_address FROM machine_boot_interfaces boot
                 JOIN machines host ON host.id = boot.machine_id
                 JOIN machine_interfaces link ON link.machine_id = boot.machine_id
                 WHERE link.attached_dpu_machine_id = $1
                   AND (boot.selection_source = 'operator'
                        OR host.controller_state->>'state' IN ('hostinit', 'ready', 'assigned', 'bootconfiguring')
                        OR EXISTS(SELECT 1 FROM instances WHERE machine_id = host.id))";
    let authoritative_macs: Vec<mac_address::MacAddress> = sqlx::query_scalar(query)
        .bind(dpu_id)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if let Some(previous) = previous {
        protected_host_pfs.extend(
            previous
                .host_pfs
                .iter()
                .filter(|pf| authoritative_macs.contains(&pf.mac_address))
                .cloned(),
        );
    }
    if let Some(selected) = selected {
        protected_host_pfs.push(selected.clone());
    }

    // Keep only selected or published authority immutable; unrelated observations remain
    // replaceable.
    protected_host_pfs.sort_by_key(|pf| (pf.pci_controller_id, pf.pf_id));
    protected_host_pfs.dedup_by_key(|pf| (pf.pci_controller_id, pf.pf_id));
    for protected in &protected_host_pfs {
        match host_pfs.iter().find(|pf| {
            pf.pci_controller_id == protected.pci_controller_id && pf.pf_id == protected.pf_id
        }) {
            Some(observed) if observed.mac_address != protected.mac_address => {
                return Err(DatabaseError::FailedPrecondition(format!(
                    "DPU {dpu_id} changed protected host PF c{}pf{} from {} to {}",
                    protected.pci_controller_id,
                    protected.pf_id,
                    protected.mac_address,
                    observed.mac_address,
                )));
            }
            // Omission cannot erase a previously accepted configured or boot-authoritative mapping.
            None => host_pfs.push(protected.clone()),
            Some(_) => {}
        }
    }
    host_pfs.sort_by_key(|pf| (pf.pci_controller_id, pf.pf_id));
    let inventory = DpuHostPfInventory {
        is_bf4: true,
        host_pfs,
        protected_host_pfs,
    };
    if previous == Some(&inventory) {
        return Ok(ready);
    }

    // Update only the authority column so concurrent firmware and BMC JSON updates survive.
    let query = "UPDATE machine_topologies SET dpu_host_pf_inventory = $2 WHERE machine_id = $1";
    sqlx::query(query)
        .bind(dpu_id)
        .bind(sqlx::types::Json(&inventory))
        .execute(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(ready)
}

/// Refreshes discovery JSON while retaining known BF4 classification without promoting provisional
/// PF observations.
async fn update(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    hardware_info: &HardwareInfo,
    previously_bf4: bool,
) -> DatabaseResult<MachineTopology> {
    let discovery_data = DiscoveryData {
        info: hardware_info.clone(),
    };

    tracing::info!(
        %machine_id,
        "Discovery data for machine already exists. Updating now.",
    );
    // Retain classification atomically with refresh while leaving concurrently accepted PF
    // inventory intact.
    let classification = (DpuMachineId::try_from(*machine_id).is_ok()
        && (previously_bf4 || hardware_info.is_bf4_dpu()))
    .then_some(sqlx::types::Json(DpuHostPfInventory {
        is_bf4: true,
        host_pfs: vec![],
        protected_host_pfs: vec![],
    }));
    let query = format!(
        "UPDATE machine_topologies SET topology=jsonb_set(topology, '{{discovery_data}}', $2::jsonb), dpu_host_pf_inventory=COALESCE(dpu_host_pf_inventory, $3), topology_update_needed=false, updated=NOW() WHERE machine_id=$1 RETURNING {}",
        MachineTopology::db_table_columns(),
    );
    let res = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(machine_id)
        .bind(sqlx::types::Json(&discovery_data))
        .bind(classification)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))?;

    Ok(res)
}

pub async fn create_or_update(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    hardware_info: &HardwareInfo,
) -> DatabaseResult<MachineTopology> {
    let machine_id = machine_id.to_machine_id();
    let topology_data = find_latest_by_machine_ids(&mut *txn, &[machine_id]).await?;
    let topology_data = topology_data.get(&machine_id);

    if let Some(topology) = topology_data {
        if topology.topology_update_needed {
            return update(
                txn,
                &machine_id,
                hardware_info,
                topology.topology.discovery_data.info.is_bf4_dpu(),
            )
            .await;
        }
        return Ok(topology.clone());
    }

    let topology_data = TopologyData {
        discovery_data: DiscoveryData {
            info: hardware_info.clone(),
        },
        bmc_info: BmcInfo {
            machine_interface_id: None,
            ip: None,
            port: None,
            mac: None,
            version: None,
            firmware_version: None,
        },
    };

    tracing::info!(
        %machine_id,
        "Discovery data for machine did not exist. Creating now.",
    );

    let query = format!(
        "INSERT INTO machine_topologies VALUES ($1, $2::json) RETURNING {}",
        MachineTopology::db_table_columns(),
    );
    let res = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(machine_id)
        .bind(sqlx::types::Json(&topology_data))
        .fetch_one(txn)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(db_err)
                if db_err.constraint() == Some("machine_topologies_machine_id_fkey") =>
            {
                tracing::error!(
                    %machine_id,
                    "Machine discovery failed: hardware reports a different machine id \
                    (Caused by installing a TPM without force-deleting the machine). Power off the machine, force-delete it, \
                    then re-ingest."
                );
                DatabaseError::FailedPrecondition(format!(
                    "Machine topology machine_id foreign key violation: {e}"
                ))
            }
            _ => DatabaseError::query(&query, e),
        })?;

    Ok(res)
}

//  Wrapper for create_or_update to set topology_update_needed to true if bom_validation is enabled and
//  the last update was older than 1 day.
pub async fn create_or_update_with_bom_validation(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    hardware_info: &HardwareInfo,
    bom_validation_enabled: bool,
) -> DatabaseResult<MachineTopology> {
    let topology_data = find_latest_by_machine_ids(&mut *txn, &[*machine_id]).await?;
    let topology_data = topology_data.get(machine_id);

    if let Some(topology) = topology_data {
        let age = Utc::now() - topology.updated;
        if bom_validation_enabled && age > TimeDelta::days(1) {
            tracing::debug!(
                machine_id = %machine_id,
                inventory_age_days = age.num_days(),
                "Received stale inventory update while BOM validation is enabled",
            );
            set_topology_update_needed(txn, machine_id, true).await?;
        }
    }

    create_or_update(txn, machine_id, hardware_info).await
}

// update_firmware_version_by_machine_id updates the stored firmware version info for a machine.
pub async fn update_firmware_version_by_machine_id(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    bmc_version: &str,
    bios_version: &str,
) -> DatabaseResult<()> {
    // The IS NOT NULL checks that we're not partially creating stuff under an Option when adding a bios_version.
    let query = r#"UPDATE machine_topologies mt SET topology =
                        jsonb_set(jsonb_set(topology, '{bmc_info}',
                            jsonb_set(topology->'bmc_info', '{firmware_version}', $2)),
                            '{discovery_data}',
                                 jsonb_set(topology->'discovery_data', '{Info}',
                                            jsonb_set(topology->'discovery_data'->'Info', '{dmi_data}',
                                                         jsonb_set(topology->'discovery_data'->'Info'->'dmi_data', '{bios_version}', $3))
                        ))
                    WHERE mt.machine_id = $1
                        AND topology->'discovery_data'->'Info'->'dmi_data'->'bios_version' IS NOT NULL;"#;

    sqlx::query(query)
        .bind(machine_id)
        .bind(sqlx::types::Json(bmc_version))
        .bind(sqlx::types::Json(bios_version))
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(())
}

/// Lock every topology row for a machine.
///
/// Site Explorer updates topology rows before the corresponding
/// `explored_endpoints` row. Callers that touch both tables must acquire them
/// in the same order to avoid deadlocks.
pub async fn lock_by_machine_id(
    txn: &mut PgConnection,
    machine_id: &MachineId,
) -> DatabaseResult<()> {
    let query = "SELECT machine_id FROM machine_topologies WHERE machine_id = $1 FOR UPDATE";
    sqlx::query(query)
        .bind(machine_id)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(())
}

// TODO: should this be HostMachineId-only instead of an arbitrary machine type?
pub async fn find_by_machine_ids<ID: MachineIdSubtypeTrait>(
    conn: impl DbReader<'_>,
    machine_ids: &[ID],
) -> Result<HashMap<ID, Vec<MachineTopology>>, DatabaseError> {
    // TODO: Actually this shouldn't be able to return multiple entries,
    // since there is a check in create that for existing interfaces
    // But due to race conditions we can likely still have multiple of those interfaces
    let query = format!(
        "SELECT {} FROM machine_topologies WHERE machine_id=ANY($1)",
        MachineTopology::db_table_columns(),
    );
    let topologies = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(machine_ids)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))?
        .into_iter()
        .filter_map(|t: MachineTopology| Some((ID::try_from(t.machine_id).ok()?, t)))
        .into_group_map();
    Ok(topologies)
}

pub async fn find_latest_by_machine_ids<ID: MachineIdSubtypeTrait>(
    conn: impl DbReader<'_>,
    machine_ids: &[ID],
) -> Result<HashMap<ID, MachineTopology>, DatabaseError> {
    // TODO: So far this just moved code around
    // This way of doing fetching the latest topology is inefficient, because it will still fetch all
    // information. We can change the query - however if we store information
    // later on directly as part of the Machine or instance this might
    // be unnecessary.
    let all = find_by_machine_ids(conn, machine_ids).await?;

    let mut result = HashMap::new();
    for (id, mut topos) in all {
        let topo = topos
            .drain(..)
            .reduce(|t1, t2| if t1.created() > t2.created() { t1 } else { t2 });
        if let Some(topo) = topo {
            result.insert(id, topo);
        }
    }

    Ok(result)
}

pub async fn find_machine_id_by_bmc_ip(
    txn: impl DbReader<'_>,
    address: IpAddr,
) -> Result<Option<MachineId>, DatabaseError> {
    let query = r#"
        SELECT mi.machine_id
        FROM machine_interfaces mi
        JOIN machine_interface_addresses mia ON mia.interface_id = mi.id
        WHERE mi.interface_type = 'Bmc'
            AND mi.machine_id IS NOT NULL
            AND mia.address = $1
    "#;
    sqlx::query_as(query)
        .bind(address)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Returns every BMC IP address that already belongs to an ingested machine.
///
/// Same predicate as [`find_machine_id_by_bmc_ip`] without the address filter, so
/// membership here is equivalent to that lookup returning `Some`. Callers that
/// need the answer for many addresses use this to avoid one round trip each.
///
/// The result is a snapshot: it does not track machines ingested after the read.
pub async fn find_all_ingested_bmc_ips(
    txn: impl DbReader<'_>,
) -> Result<HashSet<IpAddr>, DatabaseError> {
    // `machine_interface_addresses.address` is UNIQUE and constrained to a bare
    // host address, so no DISTINCT is needed and each row decodes into `IpAddr`.
    let query = r#"
        SELECT mia.address
        FROM machine_interfaces mi
        JOIN machine_interface_addresses mia ON mia.interface_id = mi.id
        WHERE mi.interface_type = 'Bmc'
            AND mi.machine_id IS NOT NULL
    "#;
    let rows: Vec<(IpAddr,)> = sqlx::query_as(query)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(rows.into_iter().map(|(addr,)| addr).collect())
}

pub async fn find_machine_id_by_bmc_mac<ID>(
    conn: impl DbReader<'_>,
    mac_address: mac_address::MacAddress,
) -> Result<Option<ID>, DatabaseError>
where
    ID: MachineIdSubtypeTrait,
    DatabaseError: From<<ID as TryFrom<MachineId>>::Error>,
{
    let query = r#"
        SELECT machine_id
        FROM machine_interfaces
        WHERE interface_type = 'Bmc'
            AND machine_id IS NOT NULL
            AND mac_address = $1::macaddr
    "#;
    let machine_id: Option<MachineId> = sqlx::query_as(query)
        .bind(mac_address)
        .fetch_optional(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(machine_id.map(ID::try_from).transpose()?)
}

/// `find_machine_bmc_pairs` matches BMC addresses by IP value and returns
/// PostgreSQL's formatted address text. Invalid or unknown inputs do not match.
pub async fn find_machine_bmc_pairs(
    txn: impl DbReader<'_>,
    bmc_ips: &[String],
) -> Result<Vec<(MachineId, String)>, DatabaseError> {
    // `machine_interface_addresses_host_address_check` requires /32 or /128,
    // so `inet` equality compares complete host addresses. Keep `host()` in
    // the result: saved Redfish actions use that text to look up their chassis
    // serials when they are applied.
    let query = r#"
        SELECT mi.machine_id, host(mia.address)
        FROM machine_interfaces mi
        JOIN machine_interface_addresses mia ON mia.interface_id = mi.id
        WHERE mi.interface_type = 'Bmc'
            AND mi.machine_id IS NOT NULL
            AND mia.address = ANY($1)
    "#;
    let bmc_ips: Vec<IpAddr> = bmc_ips.iter().filter_map(|ip| ip.parse().ok()).collect();
    sqlx::query_as(query)
        .bind(bmc_ips)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("machine_topologies find_machine_bmc_pairs", e))
}

/// `find_machine_bmc_pairs_by_machine_id` returns the BMC address for each
/// requested machine.
///
/// A topology `bmc_info.machine_interface_id` selects the interface. Without
/// an ID, the lookup selects an attached BMC interface. If the named interface
/// no longer exists, is not attached to this machine, or is not a BMC
/// interface, that machine is omitted instead of using a different BMC.
///
/// A returned address is `Some(ip)` when the selected interface has an address,
/// or `None` when the selected interface exists without one.
pub async fn find_machine_bmc_pairs_by_machine_id<ID>(
    conn: impl DbReader<'_>,
    machine_ids: Vec<ID>,
) -> Result<Vec<(ID, Option<String>)>, DatabaseError>
where
    ID: MachineIdSubtypeTrait,
    ID: TryFrom<MachineId>,
    DatabaseError: From<<ID as TryFrom<MachineId>>::Error>,
{
    let query = r#"
        SELECT DISTINCT ON (mi.machine_id) mi.machine_id, host(mia.address)
        FROM machine_interfaces mi
        LEFT JOIN machine_topologies mt ON mt.machine_id = mi.machine_id
        LEFT JOIN machine_interface_addresses mia ON mia.interface_id = mi.id
        WHERE mi.interface_type = 'Bmc'
            AND mi.machine_id = ANY($1)
            AND (
                mt.topology #>> '{bmc_info,machine_interface_id}' IS NULL
                OR mi.id::text = mt.topology #>> '{bmc_info,machine_interface_id}'
            )
        ORDER BY mi.machine_id, family(mia.address), mia.address
    "#;
    let results: Vec<(MachineId, Option<String>)> = sqlx::query_as(query)
        .bind(machine_ids)
        .fetch_all(conn)
        .await
        .map_err(|e| {
            DatabaseError::new("machine_topologies find_machine_bmc_pairs_by_machine_id", e)
        })?;

    Ok(results
        .into_iter()
        .map(|(machine_id, host)| {
            Ok::<_, <ID as TryFrom<MachineId>>::Error>((ID::try_from(machine_id)?, host))
        })
        .collect::<Result<Vec<_>, <ID as TryFrom<MachineId>>::Error>>()?)
}

/// Find any topology with a product, chassis, or board serial number exactly matching the input.
///
/// NOTE: This query must exactly match the index machine_topologies_serial_numbers_idx, which
/// will make this a fast operation that doesn't need to sequentially scan. DO NOT change this
/// query without also changing the index!
pub async fn find_by_serial(
    txn: impl DbReader<'_>,
    to_find: &str,
) -> Result<Vec<MachineId>, DatabaseError> {
    let query = r#"
            SELECT machine_id
            FROM   machine_topologies
            WHERE
            (
                jsonb_path_query_array(topology,
                    '$.discovery_data.Info.dmi_data.product_serial')
            ||
                jsonb_path_query_array(topology,
                    '$.discovery_data.Info.dmi_data.board_serial')
            ||
                jsonb_path_query_array(topology,
                    '$.discovery_data.Info.dmi_data.chassis_serial')
            ) @> to_jsonb(ARRAY[$1]);
        "#;
    sqlx::query_as::<_, MachineId>(query)
        .bind(to_find)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("machine_topologies find_by_serial", e))
}

/// Returns a machine's hardware serial -- product, then board, then chassis --
/// from its discovered topology, or `None` if no topology (or no serial) has
/// been recorded. Reads the same JSON path that [`find_by_serial`] matches.
pub async fn serial_for_machine(
    txn: impl DbReader<'_>,
    machine_id: &MachineId,
) -> DatabaseResult<Option<String>> {
    let query = r#"
        SELECT COALESCE(
            NULLIF(topology #>> '{discovery_data,Info,dmi_data,product_serial}', ''),
            NULLIF(topology #>> '{discovery_data,Info,dmi_data,board_serial}', ''),
            NULLIF(topology #>> '{discovery_data,Info,dmi_data,chassis_serial}', '')
        )
        FROM machine_topologies
        WHERE machine_id = $1
    "#;
    sqlx::query_scalar::<_, Option<String>>(query)
        .bind(machine_id)
        .fetch_optional(txn)
        .await
        .map(Option::flatten)
        .map_err(|e| DatabaseError::query(query, e))
}

/// Search the topologyfor a string anywhere in the JSON.
/// Used by the serial number finder for non-exact matches
pub async fn find_freetext(
    txn: impl DbReader<'_>,
    to_find: &str,
) -> Result<Vec<MachineId>, DatabaseError> {
    let query =
        "SELECT machine_id FROM machine_topologies WHERE topology::text ilike '%' || $1 || '%'";
    sqlx::query_as::<_, MachineId>(query)
        .bind(to_find)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("machine_topologies find_freetext", e))
}

pub async fn set_topology_update_needed(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    value: bool,
) -> Result<(), DatabaseError> {
    let query = "UPDATE machine_topologies SET topology_update_needed=$2 WHERE machine_id=$1 RETURNING machine_id";
    let _id = sqlx::query_as::<_, MachineId>(query)
        .bind(machine_id)
        .bind(value)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use carbide_uuid::machine::{MachineIdSource, MachineInterfaceId, MachineType};
    use carbide_uuid::network::NetworkSegmentId;
    use model::machine::ManagedHostState;

    use super::*;
    use crate::TransactionVending as _;

    /// The batch read has to select exactly the addresses for which the
    /// single-address lookup returns `Some`, because callers substitute set
    /// membership for that lookup. Covers each way a row can miss the predicate:
    /// a BMC with no machine, and a non-BMC interface that does have one.
    #[crate::sqlx_test]
    async fn ingested_bmc_ips_match_the_single_address_lookup(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version) VALUES ('ingested-bmc', 'V1-T0')
             RETURNING id",
        )
        .fetch_one(txn.as_mut())
        .await?;

        // (interface_type, owned by a machine, address)
        let rows = [
            ("Bmc", true, "192.0.2.1"),
            ("Bmc", true, "2001:db8::2"),
            // Discovered but not yet ingested.
            ("Bmc", false, "192.0.2.3"),
            // An ingested machine's data interface is not a BMC endpoint.
            ("Data", true, "192.0.2.4"),
        ];

        for (index, (interface_type, owned, address)) in rows.iter().enumerate() {
            let machine_id = if *owned {
                let mut hash = [0u8; 32];
                hash[..8].copy_from_slice(&(index as u64).to_be_bytes());
                let id = MachineId::new(
                    MachineIdSource::ProductBoardChassisSerial,
                    hash,
                    MachineType::Host,
                );
                // Use the production helper: `machines` has NOT NULL columns
                // without defaults, so a hand-rolled INSERT drifts from the schema.
                crate::machine::create(txn.as_mut(), None, &id, ManagedHostState::Ready, None, 1)
                    .await?;
                Some(id)
            } else {
                None
            };

            let interface_id: MachineInterfaceId = sqlx::query_scalar(
                "INSERT INTO machine_interfaces
                     (segment_id, mac_address, primary_interface, hostname, interface_type,
                      machine_id, association_type)
                 VALUES ($1, $2::macaddr, false, $3, $4::interface_type, $5,
                         CASE WHEN $5 IS NULL THEN 'None' ELSE 'Machine' END::association_type)
                 RETURNING id",
            )
            .bind(segment_id)
            .bind(format!("02:00:00:00:00:0{index}"))
            .bind(format!("ingested-bmc-{index}"))
            .bind(interface_type)
            .bind(machine_id)
            .fetch_one(txn.as_mut())
            .await?;

            sqlx::query(
                "INSERT INTO machine_interface_addresses (interface_id, address)
                 VALUES ($1, $2::inet)",
            )
            .bind(interface_id)
            .bind(address)
            .execute(txn.as_mut())
            .await?;
        }

        let batch = find_all_ingested_bmc_ips(txn.as_mut()).await?;

        for (_, _, address) in rows {
            let ip: IpAddr = address.parse()?;
            let single = find_machine_id_by_bmc_ip(txn.as_mut(), ip).await?;
            assert_eq!(
                batch.contains(&ip),
                single.is_some(),
                "batch and single-address lookup disagree for {address}"
            );
        }

        // Guard against both sides agreeing only because both are empty.
        assert_eq!(batch.len(), 2);

        txn.rollback().await?;
        Ok(())
    }
}
