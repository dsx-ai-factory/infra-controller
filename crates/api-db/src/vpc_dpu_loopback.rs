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
use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::{DpuMachineId, HostMachineId, MachineInterfaceId};
use carbide_uuid::vpc::VpcId;
use model::hardware_info::{HardwareInfo, NetworkInterface};
use model::instance::snapshot::InstanceSnapshot;
use model::machine::HostMachine;
use model::vpc::VpcDpuLoopback;
use sqlx::PgConnection;

use crate::DatabaseError;
use crate::db_read::DbReader;

#[cfg(test)]
mod test_explicit_columns;

/// Resolve the non-BMC host link, then lock its interfaces before its machine group.
/// Return the exact host to reload, retaining interface and machine locks through commit.
/// A missing, ambiguous, busy, or changed attachment requires a fresh render.
pub async fn lock_host_for_render(
    txn: &mut crate::Transaction<'_>,
    dpu: DpuMachineId,
) -> Result<HostMachineId, DatabaseError> {
    let retry = || {
        DatabaseError::FailedPrecondition(format!(
            "DPU {dpu} host interfaces are busy or changed; retry network configuration"
        ))
    };
    let query = "SELECT DISTINCT machine_id FROM machine_interfaces
        WHERE attached_dpu_machine_id = $1 AND machine_id != $1
          AND interface_type != 'Bmc'";
    let hosts: Vec<HostMachineId> = sqlx::query_scalar(query)
        .bind(dpu)
        .fetch_all(&mut **txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    let [host] = hosts.as_slice() else {
        return Err(retry());
    };
    let query = "SELECT id FROM machine_interfaces
        WHERE (machine_id = $1 OR attached_dpu_machine_id = $2)
        ORDER BY id FOR SHARE SKIP LOCKED";
    let locked: Vec<MachineInterfaceId> = sqlx::query_scalar(query)
        .bind(host)
        .bind(dpu)
        .fetch_all(&mut **txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if !crate::machine::try_lock_group_for_update(txn, &(*host).into()).await? {
        return Err(retry());
    }
    // Include unowned and BMC interfaces: changing only ownership or type need
    // not recheck the unchanged DPU foreign key. Machine locks exclude new links;
    // this read also rejects earlier insertions, skipped rows, and another host.
    let query = "SELECT mi.id FROM machine_interfaces mi
        WHERE (mi.machine_id = $1 OR mi.attached_dpu_machine_id = $2)
          AND EXISTS (
              SELECT 1 FROM machine_interfaces link
              WHERE link.machine_id = $1 AND link.attached_dpu_machine_id = $2
                AND link.interface_type != 'Bmc'
          )
          AND NOT EXISTS (
              SELECT 1 FROM machine_interfaces other
              WHERE other.attached_dpu_machine_id = $2
                AND other.machine_id != $2 AND other.machine_id != $1
                AND other.interface_type != 'Bmc'
          )
        ORDER BY mi.id";
    let current: Vec<MachineInterfaceId> = sqlx::query_scalar(query)
        .bind(host)
        .bind(dpu)
        .fetch_all(&mut **txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if current.is_empty() || current != locked {
        return Err(retry());
    }
    Ok(*host)
}

pub async fn persist(
    value: VpcDpuLoopback,
    txn: &mut PgConnection,
) -> Result<VpcDpuLoopback, DatabaseError> {
    let query = format!(
        "INSERT INTO vpc_dpu_loopbacks (dpu_id, vpc_id, loopback_ip)
                           VALUES ($1, $2, $3) RETURNING {}",
        VpcDpuLoopback::db_table_columns(),
    );
    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(value.dpu_id)
        .bind(value.vpc_id)
        .bind(value.loopback_ip)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

/// Return the associations removed from this DPU so the caller can release their IPs before commit.
/// With `delete_admin_loopback_also` disabled, keep VPCs referenced by Admin segments.
/// If no Admin segment references a VPC, all of the DPU's associations are removed.
pub async fn delete_for_dpu(
    dpu_id: &DpuMachineId,
    txn: &mut PgConnection,
    delete_admin_loopback_also: bool,
) -> Result<Vec<VpcDpuLoopback>, DatabaseError> {
    let mut query = sqlx::QueryBuilder::new("DELETE FROM vpc_dpu_loopbacks WHERE TRUE ");

    query.push(" AND dpu_id= ");
    query.push_bind(dpu_id);

    if !delete_admin_loopback_also {
        let admin_segments = crate::network_segment::admin(&mut *txn).await?;
        let admin_vpcs = admin_segments
            .iter()
            .filter_map(|s| s.config.vpc_id)
            .collect::<Vec<VpcId>>();

        if admin_vpcs.is_empty() {
            tracing::warn!(
                ?admin_segments,
                "No VPC attached to one or more admin segments.",
            );
        } else {
            // We only allow a single admin VPC, so it seems this could easily be
            // vpc_id != admin_vpc_id, but the ALL seems cheap enough based on that
            // and would ensure we don't have to worry later if we introduce multiple
            // admin VPCs.
            query.push(" AND vpc_id != ALL( ");
            query.push_bind(admin_vpcs);
            query.push(" )");
        }
    };

    query.push("  RETURNING ");
    query.push(VpcDpuLoopback::db_table_columns());

    query
        .build_query_as()
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query.sql(), e))
}

/// Remove only the named VPC associations from this DPU, retaining Admin VPCs.
async fn delete_for_vpcs(
    dpu_id: &DpuMachineId,
    vpc_ids: &[VpcId],
    txn: &mut PgConnection,
) -> Result<Vec<VpcDpuLoopback>, DatabaseError> {
    if vpc_ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut query = sqlx::QueryBuilder::new("DELETE FROM vpc_dpu_loopbacks WHERE dpu_id = ");
    query.push_bind(dpu_id);
    query.push(" AND vpc_id = ANY(");
    query.push_bind(vpc_ids);
    // Draining Admin segments retain their loopbacks just like active ones.
    query.push(
        ") AND NOT EXISTS (SELECT 1 FROM network_segments
            WHERE network_segment_type = 'admin'
              AND network_segments.vpc_id = vpc_dpu_loopbacks.vpc_id) RETURNING ",
    );
    query.push(VpcDpuLoopback::db_table_columns());

    query
        .build_query_as()
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query.sql(), e))
}

/// Remove candidate loopbacks whose last host or service membership went away.
/// Hold the Instance lock through deletion and release the returned values in
/// the same transaction. Supply the host memberships retained by this update.
pub async fn delete_unretained_instance_loopbacks(
    txn: &mut PgConnection,
    instance_id: InstanceId,
    candidate_memberships: &HashSet<(DpuMachineId, VpcId)>,
    retained_host_memberships: &HashSet<(DpuMachineId, VpcId)>,
) -> Result<Vec<VpcDpuLoopback>, DatabaseError> {
    if candidate_memberships.is_empty() {
        return Ok(Vec::new());
    }

    // Read service memberships from the locked Instance so a concurrent service-interface write
    // cannot follow this loopback-release decision.
    let retained_memberships =
        crate::instance::find_service_vpc_memberships(&mut *txn, instance_id)
            .await?
            .into_iter()
            .chain(retained_host_memberships.iter().copied())
            .collect::<HashSet<_>>();
    let mut releasable_by_dpu = HashMap::<DpuMachineId, Vec<VpcId>>::new();
    for &(dpu_id, vpc_id) in candidate_memberships {
        if !retained_memberships.contains(&(dpu_id, vpc_id)) {
            releasable_by_dpu.entry(dpu_id).or_default().push(vpc_id);
        }
    }

    let mut removed = Vec::new();
    for (dpu_id, vpc_ids) in releasable_by_dpu {
        removed.extend(delete_for_vpcs(&dpu_id, &vpc_ids, txn).await?);
    }
    Ok(removed)
}

pub async fn find(
    conn: impl DbReader<'_>,
    dpu_id: &DpuMachineId,
    vpc_id: &VpcId,
) -> Result<Option<VpcDpuLoopback>, DatabaseError> {
    let query = format!(
        "SELECT {} from vpc_dpu_loopbacks WHERE dpu_id=$1 AND vpc_id=$2",
        VpcDpuLoopback::db_table_columns(),
    );

    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(dpu_id)
        .bind(vpc_id)
        .fetch_optional(conn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

/// Lock the Instance while adding a loopback from its rendered configuration.
/// A concurrent network update may have removed the last interface using this pair.
/// A terminating Instance can still use its tenant network until the host switches
/// to Admin. Service ports require a live Instance when their renderer selects them.
/// Roll back and retry rendering if the Instance changed or its writer holds the lock.
pub async fn lock_rendered_instance(
    txn: &mut crate::Transaction<'_>,
    instance: &InstanceSnapshot,
) -> Result<(), DatabaseError> {
    check_and_lock_instance(txn, instance).await
}

/// Retain host topology when an explicit tenant locator authorizes a new pair.
/// Call after locking the host's interfaces and Machine group. Insecure discovery
/// can replace this topology without locking an interface. Compare only this DPU's
/// derived locator so unrelated hardware changes do not reject the render.
pub async fn lock_rendered_host_topology(
    txn: &mut crate::Transaction<'_>,
    host: &HostMachine,
    dpu: DpuMachineId,
) -> Result<(), DatabaseError> {
    let query =
        "SELECT COALESCE(topology #> '{discovery_data,Info,network_interfaces}', '[]'::jsonb)
        FROM machine_topologies
        WHERE machine_id = $1 FOR SHARE SKIP LOCKED";
    let network_interfaces: Option<sqlx::types::Json<Vec<NetworkInterface>>> =
        sqlx::query_scalar(query)
            .bind(host.id)
            .fetch_optional(&mut **txn)
            .await
            .map_err(|error| DatabaseError::query(query, error))?;
    let Some(network_interfaces) = network_interfaces else {
        return Err(DatabaseError::FailedPrecondition(format!(
            "host topology for DPU {dpu} is busy or missing; retry network configuration"
        )));
    };
    let rendered_locator = host.get_device_locator_for_dpu_id(&dpu).ok();
    let mut current_host = host.clone();
    current_host.status.hardware_info = Some(HardwareInfo {
        network_interfaces: network_interfaces.0,
        ..Default::default()
    });
    if rendered_locator.is_none()
        || rendered_locator != current_host.get_device_locator_for_dpu_id(&dpu).ok()
    {
        return Err(DatabaseError::FailedPrecondition(format!(
            "device locator for DPU {dpu} changed; retry network configuration"
        )));
    }
    Ok(())
}

// The Integrated test fixture already holds a transaction and passes its connection.
async fn check_and_lock_instance(
    txn: &mut PgConnection,
    instance: &InstanceSnapshot,
) -> Result<(), DatabaseError> {
    // Avoid waiting for cleanup that holds the Instance while earlier rendering may
    // hold DPU or pool locks; successful readers retain the shared lock through commit.
    let query = "SELECT id FROM instances
        WHERE id = $1 AND machine_id = $2 AND deleted IS NOT DISTINCT FROM $5
          AND network_config_version = $3 AND extension_services_config_version = $4
        FOR SHARE SKIP LOCKED";
    let current_id: Option<InstanceId> = sqlx::query_scalar(query)
        .bind(instance.id)
        .bind(instance.machine_id)
        .bind(instance.network_config_version)
        .bind(instance.extension_services_config_version)
        .bind(instance.deleted)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    // Read decoded configurations after locking the base row so defaulted fields
    // retain their accepted meaning and a completed writer cannot leave stale JSON.
    let current = if current_id.is_some() {
        crate::instance::find_by_id(&mut *txn, instance.id).await?
    } else {
        None
    };
    // Reject stale snapshots before allocation so reclaimed endpoints cannot recreate a loopback.
    if !current.is_some_and(|current| {
        current.config.network == instance.config.network
            && current.config.extension_services == instance.config.extension_services
    }) {
        return Err(DatabaseError::FailedPrecondition(format!(
            "network configuration for instance {} is busy or changed; retry",
            instance.id,
        )));
    }
    Ok(())
}

/// Keep the native allocator's failure counter and its existing exhaustion diagnostic.
pub fn allocation_error(
    pool: &model::resource_pool::ResourcePool<IpAddr>,
    owner_id: &str,
    instrumentation: &carbide_instrument::Instrumentation,
    error: crate::resource_pool::ResourcePoolDatabaseError,
) -> DatabaseError {
    crate::resource_pool::emit_allocation_failure(
        instrumentation,
        pool.value_type,
        owner_id,
        false,
        "vpc-dpu-lo-ip",
        &error,
    );
    match error {
        crate::resource_pool::ResourcePoolDatabaseError::ResourcePool(
            model::resource_pool::ResourcePoolError::Empty,
        ) => DatabaseError::ResourceExhausted("pool vpc-dpu-lo-ip".into()),
        error => error.into(),
    }
}

/// Set up an Integrated association for callers testing rendering or cleanup.
#[cfg(any(test, feature = "test-support"))]
pub async fn get_or_allocate_loopback_ip_for_vpc(
    common_pools: &model::resource_pool::common::CommonPools,
    txn: &mut PgConnection,
    dpu_id: &DpuMachineId,
    vpc_id: &VpcId,
    service_instance: Option<&InstanceSnapshot>,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Result<IpAddr, DatabaseError> {
    if let Some(association) = find(&mut *txn, dpu_id, vpc_id).await? {
        return Ok(association.loopback_ip);
    }
    if let Some(instance) = service_instance {
        check_and_lock_instance(txn, instance).await?;
    }
    let pool = &common_pools.ethernet.pool_vpc_dpu_loopback_ip;
    let owner = dpu_id.to_string();
    let ip = crate::resource_pool::allocate(
        pool,
        txn,
        model::resource_pool::OwnerType::Machine,
        &owner,
        None,
    )
    .await
    .map_err(|error| allocation_error(pool, &owner, instrumentation, error))?;
    persist(VpcDpuLoopback::new(*dpu_id, *vpc_id, ip), txn).await?;
    Ok(ip)
}
