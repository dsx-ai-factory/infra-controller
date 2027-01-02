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
//! Database operations for holds on released public addresses.
//!
//! A released address can still be translated and announced by a DPU that has not applied a GW
//! config without it. Its hold keeps the address from other VPCs until every DPU on the hold
//! applied a later config and `public_address_reuse_delay` passed. Holds are written and read
//! under [`crate::public_ip::lock`], so a create never takes an address whose release has not
//! committed its hold.

use std::collections::HashSet;
use std::net::IpAddr;

use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::vpc::VpcId;
use chrono::{DateTime, Utc};
use ipnetwork::IpNetwork;
use sqlx::PgConnection;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

/// Puts `address` of `vpc_id` on hold with the DPUs that may render it: the DPUs of the VPC's
/// internet links to `target` and the GW DPUs with an internet slot of the VPC, released or not.
/// Of those, only the DPUs [`crate::dpu_gw_config::lock_waited`] returns are waited for.
pub async fn hold(
    txn: &mut PgConnection,
    address: IpNetwork,
    vpc_id: VpcId,
    target: Option<InstanceId>,
) -> DatabaseResult<()> {
    let query = "SELECT dpu_machine_id FROM tray_internet_links
            WHERE vpc_id = $1 AND instance_id = $2
        UNION
        SELECT gw_dpu_machine_id FROM gw_slot_assignments
            WHERE vpc_id = $1 AND kind = 'internet'";
    let renderers: Vec<DpuMachineId> = sqlx::query_scalar(query)
        .bind(vpc_id)
        .bind(target)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    let waited = crate::dpu_gw_config::lock_waited(&mut *txn, &renderers).await?;

    let query = "INSERT INTO public_address_holds (address, vpc_id) VALUES ($1, $2) RETURNING id";
    let hold_id: i64 = sqlx::query_scalar(query)
        .bind(address)
        .bind(vpc_id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if waited.is_empty() {
        return Ok(());
    }
    let (dpus, versions): (Vec<DpuMachineId>, Vec<i64>) = waited.into_iter().unzip();
    let query = "INSERT INTO public_address_hold_dpus (hold_id, dpu_machine_id, released_version)
        SELECT $1, * FROM UNNEST($2::text[], $3::bigint[])";
    sqlx::query(query)
        .bind(hold_id)
        .bind(dpus)
        .bind(versions)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::query(query, error))
}

/// The DPU with the lowest id that is still on a hold of `address`, in `vpc_id` when one is
/// given.
pub async fn holding_dpu(
    db: impl DbReader<'_>,
    address: IpNetwork,
    vpc_id: Option<VpcId>,
) -> DatabaseResult<Option<DpuMachineId>> {
    let query = "SELECT d.dpu_machine_id FROM public_address_hold_dpus d
        JOIN public_address_holds h ON h.id = d.hold_id
        WHERE h.address = $1 AND ($2::uuid IS NULL OR h.vpc_id = $2)
        ORDER BY d.dpu_machine_id LIMIT 1";
    sqlx::query_scalar(query)
        .bind(address)
        .bind(vpc_id)
        .fetch_optional(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Which of `addresses` a DPU is still on a hold of. Such an address stays out of every DPU's
/// config, so the DPU that had it and a new one never translate it at the same time.
pub async fn held_addresses(
    db: impl DbReader<'_>,
    addresses: &[IpNetwork],
) -> DatabaseResult<HashSet<IpNetwork>> {
    if addresses.is_empty() {
        return Ok(HashSet::new());
    }
    let query = "SELECT DISTINCT h.address FROM public_address_holds h
        WHERE h.address = ANY($1)
            AND EXISTS (SELECT 1 FROM public_address_hold_dpus d WHERE d.hold_id = h.id)";
    sqlx::query_scalar(query)
        .bind(addresses)
        .fetch_all(db)
        .await
        .map(|held: Vec<IpNetwork>| held.into_iter().collect())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Whether a hold keeps `address` from `vpc_id`: a hold of another VPC that still has a DPU on
/// it or was made after `reuse_cutoff`. The VPC that released an address takes it back at once.
pub async fn keeps_from(
    txn: &mut PgConnection,
    address: IpNetwork,
    vpc_id: VpcId,
    reuse_cutoff: DateTime<Utc>,
) -> DatabaseResult<bool> {
    let query = "SELECT EXISTS (SELECT 1 FROM public_address_holds h
        WHERE h.address = $1 AND h.vpc_id <> $2
            AND (h.released_at > $3
                OR EXISTS (SELECT 1 FROM public_address_hold_dpus d WHERE d.hold_id = h.id)))";
    sqlx::query_scalar(query)
        .bind(address)
        .bind(vpc_id)
        .bind(reuse_cutoff)
        .fetch_one(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// The addresses under a hold that still has a DPU on it or was made after `reuse_cutoff`. The
/// pool gives none of them.
pub async fn active_addresses(
    txn: &mut PgConnection,
    reuse_cutoff: DateTime<Utc>,
) -> DatabaseResult<HashSet<IpAddr>> {
    let query = "SELECT DISTINCT h.address FROM public_address_holds h
        WHERE h.released_at > $1
            OR EXISTS (SELECT 1 FROM public_address_hold_dpus d WHERE d.hold_id = h.id)";
    sqlx::query_scalar(query)
        .bind(reuse_cutoff)
        .fetch_all(txn)
        .await
        .map(|held: Vec<IpNetwork>| held.into_iter().map(|address| address.ip()).collect())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Removes holds that have no DPU left and were made at or before `reuse_cutoff`.
pub async fn remove_ended(
    txn: &mut PgConnection,
    reuse_cutoff: DateTime<Utc>,
) -> DatabaseResult<()> {
    let query = "DELETE FROM public_address_holds h
        WHERE h.released_at <= $1
            AND NOT EXISTS (SELECT 1 FROM public_address_hold_dpus d WHERE d.hold_id = h.id)";
    sqlx::query(query)
        .bind(reuse_cutoff)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Takes the DPU off its holds: those it was put on below `applied`, the GW config version it
/// just applied, or all of them when it is fenced (`None`). Returns the address and VPC of each
/// hold it left. Only public IPs of that VPC can wait on such a hold: no other VPC takes the
/// address while a DPU is on it.
pub async fn leave(
    txn: &mut PgConnection,
    dpu_machine_id: &DpuMachineId,
    applied: Option<i64>,
) -> DatabaseResult<Vec<(IpNetwork, VpcId)>> {
    let query = "WITH left_holds AS (
            DELETE FROM public_address_hold_dpus
            WHERE dpu_machine_id = $1 AND ($2::bigint IS NULL OR released_version < $2)
            RETURNING hold_id)
        SELECT DISTINCT h.address, h.vpc_id FROM public_address_holds h
        JOIN left_holds ON left_holds.hold_id = h.id";
    sqlx::query_as(query)
        .bind(dpu_machine_id)
        .bind(applied)
        .fetch_all(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}
