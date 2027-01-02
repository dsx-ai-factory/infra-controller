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
//! Database operations for GW slot assignments.
//!
//! Assignment and release take one transaction-scoped advisory lock, so two
//! creates cannot take the same slot or place one VPC on two GW groups. The
//! unique indexes back this up.

use std::collections::HashMap;

use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::vpc::VpcId;
use ipnetwork::IpNetwork;
use model::gw_slot::{GwSlotAssignment, GwSlotKind};
use sqlx::PgConnection;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

const LOCK_KEY: &str = "gw_slot_assignments";

const COLUMNS: &str = "gw_dpu_machine_id, kind, uplink, vlan_id, gw_group, vpc_id, l3vni_vlan";

/// The prefixes of every VPC: its VPC prefixes and the prefixes of its
/// segments that have no VPC prefix.
const VPC_ADDRESS_SPACE: &str = "WITH space AS NOT MATERIALIZED (
        SELECT vpc_id, prefix FROM network_vpc_prefixes
        UNION ALL
        SELECT ns.vpc_id, np.prefix FROM network_prefixes np
        JOIN network_segments ns ON ns.id = np.segment_id
        WHERE np.vpc_prefix_id IS NULL AND ns.vpc_id IS NOT NULL
    )";

/// Serializes slot assignment and release until the transaction ends.
pub async fn lock(txn: &mut PgConnection) -> DatabaseResult<()> {
    let query = "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))";
    sqlx::query(query)
        .bind(LOCK_KEY)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Returns every assignment a VPC holds, ordered by GW DPU.
pub async fn find_all(db: impl DbReader<'_>) -> DatabaseResult<Vec<GwSlotAssignment>> {
    let query = format!(
        "SELECT {COLUMNS} FROM gw_slot_assignments
        WHERE released_version IS NULL ORDER BY gw_dpu_machine_id, vpc_id"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(&query, error))
}

/// Returns the assignments the VPCs hold on one GW DPU, ordered by VPC.
pub async fn find_for_dpu(
    db: impl DbReader<'_>,
    dpu_machine_id: &DpuMachineId,
) -> DatabaseResult<Vec<GwSlotAssignment>> {
    let query = format!(
        "SELECT {COLUMNS} FROM gw_slot_assignments
        WHERE gw_dpu_machine_id = $1 AND released_version IS NULL ORDER BY vpc_id"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(dpu_machine_id)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(&query, error))
}

/// Returns the VPC's assignments, ordered by GW DPU.
pub async fn find_for_vpc(
    db: impl DbReader<'_>,
    vpc_id: VpcId,
) -> DatabaseResult<Vec<GwSlotAssignment>> {
    let query = format!(
        "SELECT {COLUMNS} FROM gw_slot_assignments
        WHERE vpc_id = $1 AND released_version IS NULL ORDER BY gw_dpu_machine_id"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(vpc_id)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(&query, error))
}

/// Returns whether the VPC holds a slot on any GW DPU.
pub async fn vpc_holds_slot(db: impl DbReader<'_>, vpc_id: VpcId) -> DatabaseResult<bool> {
    let query = "SELECT EXISTS (SELECT 1 FROM gw_slot_assignments
        WHERE vpc_id = $1 AND released_version IS NULL)";
    sqlx::query_scalar(query)
        .bind(vpc_id)
        .fetch_one(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Returns the slots of each GW DPU that are taken, as uplink and VLAN. A
/// released slot stays taken until its row is removed.
pub async fn find_taken_slots(
    txn: &mut PgConnection,
) -> DatabaseResult<HashMap<DpuMachineId, Vec<(String, u16)>>> {
    let query = "SELECT gw_dpu_machine_id, uplink, vlan_id FROM gw_slot_assignments";
    let rows: Vec<(DpuMachineId, String, i32)> = sqlx::query_as(query)
        .fetch_all(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    let mut taken: HashMap<DpuMachineId, Vec<(String, u16)>> = HashMap::new();
    for (dpu, uplink, vlan_id) in rows {
        if let Ok(vlan_id) = u16::try_from(vlan_id) {
            taken.entry(dpu).or_default().push((uplink, vlan_id));
        }
    }
    Ok(taken)
}

/// Returns the L3 VNI VLAN each VPC holds on each GW DPU. A released
/// assignment keeps its VLAN until its row is removed.
pub async fn find_l3vni_vlans(
    txn: &mut PgConnection,
) -> DatabaseResult<HashMap<DpuMachineId, Vec<(VpcId, u16)>>> {
    let query = "SELECT DISTINCT gw_dpu_machine_id, vpc_id, l3vni_vlan FROM gw_slot_assignments";
    let rows: Vec<(DpuMachineId, VpcId, i32)> = sqlx::query_as(query)
        .fetch_all(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    let mut vlans: HashMap<DpuMachineId, Vec<(VpcId, u16)>> = HashMap::new();
    for (dpu, vpc_id, vlan) in rows {
        if let Ok(vlan) = u16::try_from(vlan) {
            vlans.entry(dpu).or_default().push((vpc_id, vlan));
        }
    }
    Ok(vlans)
}

/// Records a slot taken by a VPC.
pub async fn assign(txn: &mut PgConnection, assignment: &GwSlotAssignment) -> DatabaseResult<()> {
    let query = "INSERT INTO gw_slot_assignments
            (gw_dpu_machine_id, kind, uplink, vlan_id, gw_group, vpc_id, l3vni_vlan)
        VALUES ($1, $2, $3, $4, $5, $6, $7)";
    sqlx::query(query)
        .bind(assignment.gw_dpu_machine_id)
        .bind(assignment.kind)
        .bind(&assignment.uplink)
        .bind(i32::from(assignment.vlan_id))
        .bind(&assignment.gw_group)
        .bind(assignment.vpc_id)
        .bind(i32::from(assignment.l3vni_vlan))
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Releases the VPC's internet slots. Returns how many were released.
pub async fn release_internet(txn: &mut PgConnection, vpc_id: VpcId) -> DatabaseResult<usize> {
    lock(txn).await?;
    let query = "SELECT id, gw_dpu_machine_id FROM gw_slot_assignments
        WHERE vpc_id = $1 AND kind = $2 AND released_version IS NULL";
    let slots = sqlx::query_as(query)
        .bind(vpc_id)
        .bind(GwSlotKind::Internet)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    release(txn, slots).await
}

/// Releases the slots of GW DPUs that are not in `configured`. Such a DPU gets no GW rows from
/// now on and keeps its slots until it applied a config without them.
pub async fn release_unconfigured(
    txn: &mut PgConnection,
    configured: &[DpuMachineId],
) -> DatabaseResult<usize> {
    lock(txn).await?;
    let query = "SELECT id, gw_dpu_machine_id FROM gw_slot_assignments
        WHERE released_version IS NULL AND NOT (gw_dpu_machine_id = ANY($1))";
    let slots = sqlx::query_as(query)
        .bind(configured)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    release(txn, slots).await
}

/// Releases `slots`. A slot whose GW DPU is waited for (see
/// [`crate::dpu_gw_config::lock_waited`]) stays taken with the DPU's current number until the DPU
/// applied a later one. The others go at once.
async fn release(txn: &mut PgConnection, slots: Vec<(i64, DpuMachineId)>) -> DatabaseResult<usize> {
    if slots.is_empty() {
        return Ok(0);
    }
    let dpus: Vec<DpuMachineId> = slots.iter().map(|(_, dpu)| *dpu).collect();
    let waited = crate::dpu_gw_config::lock_waited(&mut *txn, &dpus).await?;
    let (mut held, mut held_versions, mut gone) = (Vec::new(), Vec::new(), Vec::new());
    for (id, dpu) in &slots {
        match waited.get(dpu) {
            Some(version) => {
                held.push(*id);
                held_versions.push(*version);
            }
            None => gone.push(*id),
        }
    }
    let query = "UPDATE gw_slot_assignments slot SET released_version = released.version
        FROM UNNEST($1::bigint[], $2::bigint[]) AS released(id, version)
        WHERE slot.id = released.id";
    sqlx::query(query)
        .bind(held)
        .bind(held_versions)
        .execute(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    let query = "DELETE FROM gw_slot_assignments WHERE id = ANY($1)";
    sqlx::query(query)
        .bind(gone)
        .execute(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(slots.len())
}

/// Removes the GW DPU's released slots: those released below `applied`, the GW config version
/// it just applied, or all of them when it is fenced (`None`).
pub async fn remove_released(
    txn: &mut PgConnection,
    dpu_machine_id: &DpuMachineId,
    applied: Option<i64>,
) -> DatabaseResult<()> {
    let query = "DELETE FROM gw_slot_assignments
        WHERE gw_dpu_machine_id = $1 AND released_version IS NOT NULL
            AND ($2::bigint IS NULL OR released_version < $2)";
    sqlx::query(query)
        .bind(dpu_machine_id)
        .bind(applied)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Whether a prefix of the VPC overlaps a prefix of another VPC.
pub async fn vpc_shares_address_space(
    db: impl DbReader<'_>,
    vpc_id: VpcId,
) -> DatabaseResult<bool> {
    let query = format!(
        "{VPC_ADDRESS_SPACE}
        SELECT EXISTS (SELECT 1 FROM space a JOIN space b
            ON a.prefix && b.prefix AND a.vpc_id <> b.vpc_id WHERE a.vpc_id = $1)"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(query.as_str()))
        .bind(vpc_id)
        .fetch_one(db)
        .await
        .map_err(|error| DatabaseError::query(&query, error))
}

/// Whether `prefix`, as a new prefix of `vpc_id`, would overlap another VPC's
/// prefix while one of the two VPCs holds a GW slot.
pub async fn prefix_would_share_gw_space(
    db: impl DbReader<'_>,
    vpc_id: VpcId,
    prefix: IpNetwork,
) -> DatabaseResult<bool> {
    let query = format!(
        "{VPC_ADDRESS_SPACE}
        SELECT EXISTS (SELECT 1 FROM space
            WHERE space.vpc_id <> $1 AND space.prefix && $2
                AND EXISTS (SELECT 1 FROM gw_slot_assignments slot
                    WHERE slot.vpc_id = space.vpc_id OR slot.vpc_id = $1))"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(query.as_str()))
        .bind(vpc_id)
        .bind(prefix)
        .fetch_one(db)
        .await
        .map_err(|error| DatabaseError::query(&query, error))
}

/// Returns a stored VPC or segment prefix that overlaps one of `pools`, with
/// its VPC.
pub async fn find_prefix_in(
    db: impl DbReader<'_>,
    pools: &[IpNetwork],
) -> DatabaseResult<Option<(VpcId, IpNetwork)>> {
    let query = format!(
        "{VPC_ADDRESS_SPACE}
        SELECT vpc_id, prefix FROM space WHERE prefix && ANY($1) ORDER BY vpc_id, prefix LIMIT 1"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(pools)
        .fetch_optional(db)
        .await
        .map_err(|error| DatabaseError::query(&query, error))
}

#[cfg(test)]
mod tests {
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};

    use super::*;

    fn dpu(seed: u8) -> DpuMachineId {
        MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [seed; 32],
            MachineType::Dpu,
        )
        .try_into()
        .unwrap()
    }

    async fn insert_vpc(pool: &sqlx::PgPool, name: &str) -> VpcId {
        let id = VpcId::new();
        sqlx::query("INSERT INTO vpcs (id, name, version) VALUES ($1, $2, 'V1-T0')")
            .bind(id)
            .bind(name)
            .execute(pool)
            .await
            .unwrap();
        id
    }

    fn internet_slot(dpu: DpuMachineId, vlan_id: u16, vpc_id: VpcId) -> GwSlotAssignment {
        GwSlotAssignment {
            gw_dpu_machine_id: dpu,
            kind: GwSlotKind::Internet,
            uplink: "p0_if".to_string(),
            vlan_id,
            gw_group: "a".to_string(),
            vpc_id,
            l3vni_vlan: 1000,
        }
    }

    #[crate::sqlx_test]
    async fn a_slot_goes_to_one_vpc_and_a_vpc_holds_one_internet_slot_per_gw_dpu(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (vpc_a, vpc_b) = (
            insert_vpc(&pool, "vpc-a").await,
            insert_vpc(&pool, "vpc-b").await,
        );
        let mut txn = crate::Transaction::begin(&pool).await?;
        assign(txn.as_pgconn(), &internet_slot(dpu(1), 3001, vpc_a)).await?;
        assign(txn.as_pgconn(), &internet_slot(dpu(2), 3001, vpc_a)).await?;
        txn.commit().await?;

        let mut txn = crate::Transaction::begin(&pool).await?;
        assert!(
            assign(txn.as_pgconn(), &internet_slot(dpu(1), 3001, vpc_b))
                .await
                .is_err(),
            "a slot goes to one VPC"
        );
        txn.rollback().await?;
        let mut txn = crate::Transaction::begin(&pool).await?;
        assert!(
            assign(txn.as_pgconn(), &internet_slot(dpu(1), 3002, vpc_a))
                .await
                .is_err(),
            "a VPC holds one internet slot per GW DPU"
        );
        txn.rollback().await?;

        let mut txn = crate::Transaction::begin(&pool).await?;
        let taken = find_taken_slots(txn.as_pgconn()).await?;
        assert_eq!(taken[&dpu(1)], vec![("p0_if".to_string(), 3001)]);
        let l3vni_vlans = find_l3vni_vlans(txn.as_pgconn()).await?;
        assert_eq!(l3vni_vlans[&dpu(1)], vec![(vpc_a, 1000)]);
        assert_eq!(release_internet(txn.as_pgconn(), vpc_a).await?, 2);
        txn.commit().await?;
        assert!(find_all(&pool).await?.is_empty());
        Ok(())
    }
}
