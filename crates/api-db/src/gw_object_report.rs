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
//! Database operations for the stored reports of GW objects.
//!
//! A DPU's report is stored only against the GW config version Core would send it now (see
//! [`crate::dpu_gw_config::record_applied`]), and a stored report replaces the DPU's previous one.

use std::collections::{HashMap, HashSet};

use carbide_uuid::machine::DpuMachineId;
use model::gw_object::{GwObjectKind, GwObjectReport, GwObjectState, StoredGwObjectReport};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

/// Replaces the DPU's stored report with `reports` and returns the objects whose stored status
/// changed, appeared or went away. An agent reports every few seconds and its statuses rarely
/// change, so only the difference is written.
pub async fn replace_for_dpu(
    txn: &mut PgConnection,
    dpu_machine_id: &DpuMachineId,
    reports: &[GwObjectReport],
) -> DatabaseResult<HashSet<(GwObjectKind, Uuid)>> {
    let query = "SELECT kind, object_id, state, message FROM gw_object_reports
        WHERE dpu_machine_id = $1";
    let mut stored: HashMap<(GwObjectKind, Uuid), (GwObjectState, String)> =
        sqlx::query_as::<_, (GwObjectKind, Uuid, GwObjectState, String)>(query)
            .bind(dpu_machine_id)
            .fetch_all(&mut *txn)
            .await
            .map_err(|error| DatabaseError::query(query, error))?
            .into_iter()
            .map(|(kind, object_id, state, message)| ((kind, object_id), (state, message)))
            .collect();

    let mut changed = HashSet::new();
    let mut listed = HashSet::new();
    let (mut kinds, mut ids, mut states, mut messages) = (vec![], vec![], vec![], vec![]);
    for report in reports {
        let key = (report.kind, report.object_id);
        // An agent that lists an object twice keeps its first status.
        if !listed.insert(key) {
            continue;
        }
        let unchanged = stored
            .remove(&key)
            .is_some_and(|(state, message)| state == report.state && message == report.message);
        if unchanged {
            continue;
        }
        changed.insert(key);
        kinds.push(report.kind);
        ids.push(report.object_id);
        states.push(report.state);
        messages.push(report.message.as_str());
    }

    // What is left was only in the previous report.
    if !stored.is_empty() {
        let (gone_kinds, gone_ids): (Vec<GwObjectKind>, Vec<Uuid>) = stored.into_keys().unzip();
        let query = "DELETE FROM gw_object_reports
            WHERE dpu_machine_id = $1
            AND (kind, object_id) IN (SELECT * FROM UNNEST($2::gw_object_kind[], $3::uuid[]))";
        sqlx::query(query)
            .bind(dpu_machine_id)
            .bind(&gone_kinds)
            .bind(&gone_ids)
            .execute(&mut *txn)
            .await
            .map_err(|error| DatabaseError::query(query, error))?;
        changed.extend(gone_kinds.into_iter().zip(gone_ids));
    }
    if !kinds.is_empty() {
        let query = "INSERT INTO gw_object_reports (dpu_machine_id, kind, object_id, state, message)
            SELECT $1, * FROM UNNEST($2::gw_object_kind[], $3::uuid[], $4::gw_object_state[], $5::text[])
            ON CONFLICT (dpu_machine_id, kind, object_id)
            DO UPDATE SET state = EXCLUDED.state, message = EXCLUDED.message";
        sqlx::query(query)
            .bind(dpu_machine_id)
            .bind(kinds)
            .bind(ids)
            .bind(states)
            .bind(messages)
            .execute(&mut *txn)
            .await
            .map_err(|error| DatabaseError::query(query, error))?;
    }
    Ok(changed)
}

/// The stored statuses of one object, one per DPU that reported it, with the time of each DPU's
/// last stored report.
pub async fn find_for_object(
    db: impl DbReader<'_>,
    kind: GwObjectKind,
    object_id: Uuid,
) -> DatabaseResult<Vec<StoredGwObjectReport>> {
    let query = "SELECT r.dpu_machine_id, r.state, r.message, c.reported_at
        FROM gw_object_reports r
        JOIN dpu_gw_configs c ON c.dpu_machine_id = r.dpu_machine_id
        WHERE r.kind = $1 AND r.object_id = $2 AND c.reported_at IS NOT NULL
        ORDER BY r.dpu_machine_id";
    sqlx::query_as(query)
        .bind(kind)
        .bind(object_id)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

#[cfg(test)]
mod tests {
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};

    use super::*;

    fn dpu() -> DpuMachineId {
        MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [0x22; 32],
            MachineType::Dpu,
        )
        .try_into()
        .unwrap()
    }

    fn report(object_id: Uuid, state: GwObjectState) -> GwObjectReport {
        GwObjectReport {
            kind: GwObjectKind::PublicIp,
            object_id,
            state,
            message: String::new(),
        }
    }

    #[crate::sqlx_test]
    async fn only_objects_whose_status_changed_are_returned(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dpu = dpu();
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut txn = crate::Transaction::begin(&pool).await?;
        let first = [
            report(a, GwObjectState::Pending),
            report(b, GwObjectState::Ready),
        ];
        let changed = replace_for_dpu(txn.as_pgconn(), &dpu, &first).await?;
        assert_eq!(changed.len(), 2);
        assert!(
            replace_for_dpu(txn.as_pgconn(), &dpu, &first)
                .await?
                .is_empty()
        );

        // a turns ready, b goes away and c is new.
        let second = [
            report(a, GwObjectState::Ready),
            report(c, GwObjectState::Pending),
        ];
        let changed = replace_for_dpu(txn.as_pgconn(), &dpu, &second).await?;
        let kind = GwObjectKind::PublicIp;
        assert_eq!(changed, HashSet::from([(kind, a), (kind, b), (kind, c)]));

        let stored: Vec<(Uuid, GwObjectState)> = sqlx::query_as(
            "SELECT object_id, state FROM gw_object_reports WHERE dpu_machine_id = $1",
        )
        .bind(dpu)
        .fetch_all(txn.as_pgconn())
        .await?;
        assert_eq!(stored.len(), 2);
        assert!(stored.contains(&(a, GwObjectState::Ready)));
        assert!(stored.contains(&(c, GwObjectState::Pending)));
        Ok(())
    }
}
