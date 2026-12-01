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
use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::vpc::VpcId;
use model::instance::snapshot::InstanceSnapshot;
use model::vpc::VpcDpuLoopback;
use sqlx::PgConnection;

use crate::DatabaseError;
use crate::db_read::DbReader;

#[cfg(test)]
mod test_explicit_columns;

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

/// Remove only the named VPC associations from this DPU.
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
    query.push(") RETURNING ");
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

/// Allocate loopback ip for a vpc and dpu if not allocated yet.
/// If already allocated, return the value.
/// Allocation failure events use the caller's `instrumentation`.
/// Callers rendering a service interface must pass its captured `service_instance` so a missing
/// loopback is allocated only while that Instance's live network and attachment configurations
/// remain current. Busy or changed Instances return a failed precondition; callers must roll back
/// the transaction before retrying. Existing loopbacks do not acquire an Instance lock.
pub async fn get_or_allocate_loopback_ip_for_vpc(
    common_pools: &model::resource_pool::common::CommonPools,
    txn: &mut PgConnection,
    dpu_id: &DpuMachineId,
    vpc_id: &VpcId,
    service_instance: Option<&InstanceSnapshot>,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Result<IpAddr, DatabaseError> {
    let loopback_ip = match find(&mut *txn, dpu_id, vpc_id).await? {
        Some(x) => x.loopback_ip,
        None => {
            if let Some(instance) = service_instance {
                // Avoid waiting for cleanup that holds the Instance while earlier rendering may
                // hold DPU or pool locks; successful readers retain the shared lock through commit.
                let query = "SELECT id FROM instances
                    WHERE id = $1 AND machine_id = $2 AND deleted IS NULL
                      AND network_config_version = $3 AND extension_services_config_version = $4
                    FOR SHARE SKIP LOCKED";
                let current_id: Option<InstanceId> = sqlx::query_scalar(query)
                    .bind(instance.id)
                    .bind(instance.machine_id)
                    .bind(instance.network_config_version)
                    .bind(instance.extension_services_config_version)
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
                        "service VPC configuration for instance {} is busy or changed; retry",
                        instance.id,
                    )));
                }
            }
            let loopback_ip = crate::machine::allocate_vpc_dpu_loopback(
                common_pools,
                txn,
                &dpu_id.to_string(),
                instrumentation,
            )
            .await?;
            let vpc_dpu_loopback = VpcDpuLoopback::new(*dpu_id, *vpc_id, loopback_ip);
            persist(vpc_dpu_loopback, txn).await?;

            loopback_ip
        }
    };

    Ok(loopback_ip)
}
