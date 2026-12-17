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
use std::ops::DerefMut;

use carbide_uuid::DbTable;
use carbide_uuid::dpu_remediations::RemediationId;
use carbide_uuid::machine::DpuMachineId;
use model::dpu_remediation::{
    AppliedRemediation, ApproveRemediation, DisableRemediation, EnableRemediation,
    NewAppliedRemediation, NewRemediation, Remediation, RemediationApplicationStatus,
    RevokeRemediation,
};

use super::{ColumnInfo, FilterableQueryBuilder, ObjectColumnFilter};
use crate::db_read::{AsDbReader, DbReader};
use crate::{DatabaseError, DatabaseResult};

#[cfg(test)]
mod test_decode;
#[cfg(test)]
mod test_explicit_columns;
#[cfg(test)]
mod test_retry_budget;

pub async fn persist_remediation(
    value: NewRemediation,
    txn: &mut crate::Transaction<'_>,
) -> DatabaseResult<Remediation> {
    let (query, intermediate_query) = if let Some(metadata) = value.metadata.as_ref() {
        let query = "INSERT INTO dpu_remediations (metadata_name, metadata_description, metadata_labels, script, retries, script_author) VALUES ($1, $2, $3, $4, $5, $6)
        RETURNING
            id, script, retries, enabled, script_reviewed_by, script_author, creation_time,
            metadata_name, metadata_description, metadata_labels";
        (
            query,
            sqlx::query_as(query)
                .bind(&metadata.name)
                .bind(&metadata.description)
                .bind(sqlx::types::Json(&metadata.labels)),
        )
    } else {
        let query =
            "INSERT INTO dpu_remediations (script, retries, script_author) VALUES ($1, $2, $3)
        RETURNING
            id, script, retries, enabled, script_reviewed_by, script_author, creation_time,
            metadata_name, metadata_description, metadata_labels";
        (query, sqlx::query_as(query))
    };

    intermediate_query
        .bind(&value.script)
        .bind(value.retries)
        .bind(value.author.as_str())
        .fetch_one(txn.deref_mut())
        .await
        .map_err(|err| DatabaseError::new(query, err))
}

#[derive(Clone, Copy)]
pub struct RemediationIdColumn;
impl ColumnInfo<'_> for RemediationIdColumn {
    type TableType = Remediation;
    type ColumnType = RemediationId;

    fn column_name(&self) -> &'static str {
        "id"
    }
}

#[derive(Clone, Copy)]
pub struct EnabledColumn;

impl ColumnInfo<'_> for EnabledColumn {
    type TableType = Remediation;
    type ColumnType = bool;

    fn column_name(&self) -> &'static str {
        "enabled"
    }
}

/// `find_remediation_ids` returns every remediation ID, including disabled and
/// unapproved remediations, in no particular order. An empty table returns no IDs.
/// Only `id` is read, so incompatible `metadata_labels` JSON does not fail this
/// lookup. [`find_remediations_by_ids`] still reports that data as an error.
pub async fn find_remediation_ids(
    conn: impl DbReader<'_>,
) -> Result<Vec<RemediationId>, DatabaseError> {
    let query = "SELECT id FROM dpu_remediations";
    sqlx::query_scalar::<_, RemediationId>(query)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::new(query, e))
}

pub async fn find_remediations_by_ids(
    conn: impl DbReader<'_>,
    remediation_ids: &[RemediationId],
) -> Result<Vec<Remediation>, DatabaseError> {
    let remediations = find_remediations_by(
        conn,
        ObjectColumnFilter::List(RemediationIdColumn, remediation_ids),
    )
    .await?;
    Ok(remediations)
}
pub async fn find_remediations_by<'a, C: ColumnInfo<'a, TableType = Remediation>>(
    conn: impl DbReader<'_>,
    filter: ObjectColumnFilter<'a, C>,
) -> Result<Vec<Remediation>, DatabaseError> {
    let mut query = FilterableQueryBuilder::new(
        "SELECT
            id, script, retries, enabled, script_reviewed_by, script_author, creation_time,
            metadata_name, metadata_description, metadata_labels
        FROM dpu_remediations",
    )
    .filter(&filter);
    query
        .build_query_as()
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::new(query.sql(), e))
}

/// Returns an enabled remediation for this DPU, or `None` if none are eligible.
/// A successful latest attempt, an exhausted retry budget, or a negative budget
/// makes a remediation ineligible. `retries` excludes the initial attempt.
/// Eligible remediations have no priority order.
///
/// Each query borrows the supplied [`AsDbReader`]; this does not start a
/// transaction or make pool reads a shared snapshot. Query and decoding errors
/// propagate as [`DatabaseError`].
pub async fn find_next_remediation_for_machine<DB: AsDbReader>(
    conn: &mut DB,
    machine_id: DpuMachineId,
) -> Result<Option<Remediation>, DatabaseError> {
    for remediation in find_remediations_by(
        conn.as_db_reader(),
        ObjectColumnFilter::List(EnabledColumn, &[true]),
    )
    .await?
    .into_iter()
    {
        let remediations_applied = find_remediations_by_remediation_id_and_machine(
            conn.as_db_reader(),
            remediation.id,
            &machine_id,
        )
        .await?;

        let attempted_so_far = remediations_applied.len();
        // `retries` excludes the initial attempt, so equality permits one more.
        // Compare directly to avoid overflowing at i32::MAX; negative counts stay ineligible.
        if usize::try_from(remediation.retries).is_ok_and(|retries| attempted_so_far <= retries) {
            if let Some(last_attempted) = remediations_applied.first()
                && last_attempted.succeeded
            {
                continue;
            }
            return Ok(Some(remediation));
        }
    }
    Ok(None)
}

pub async fn remediation_applied(
    txn: &mut crate::Transaction<'_>,
    machine_id: DpuMachineId,
    remediation_id: RemediationId,
    status: RemediationApplicationStatus,
) -> Result<(), DatabaseError> {
    let remediations_applied_so_far =
        find_remediations_by_remediation_id_and_machine(&mut *txn, remediation_id, &machine_id)
            .await?;

    let attempt_for_this_remediation = match remediations_applied_so_far.first() {
        Some(last_applied_remediation) => last_applied_remediation.attempt + 1,
        None => 1,
    };
    let metadata = status.metadata.unwrap_or_default();

    let new_applied_remediation = NewAppliedRemediation {
        dpu_machine_id: machine_id,
        id: remediation_id,
        succeeded: status.succeeded,
        status: metadata.labels,
        attempt: attempt_for_this_remediation,
    };

    let _ = persist_applied_remediation(new_applied_remediation, txn).await?;

    Ok(())
}

pub async fn persist_applied_remediation(
    value: NewAppliedRemediation,
    txn: &mut crate::Transaction<'_>,
) -> Result<AppliedRemediation, DatabaseError> {
    let query = format!(
        "INSERT INTO applied_dpu_remediations (id, dpu_machine_id, attempt, succeeded, status) VALUES ($1, $2, $3, $4, $5)
        RETURNING {}",
        AppliedRemediation::db_table_columns(),
    );

    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(value.id)
        .bind(value.dpu_machine_id)
        .bind(value.attempt)
        .bind(value.succeeded)
        .bind(sqlx::types::Json(&value.status))
        .fetch_one(txn.deref_mut())
        .await
        .map_err(|err| DatabaseError::new(&query, err))
}

pub enum AppliedRemediationIdQueryType {
    Machine(DpuMachineId),
    RemediationId(RemediationId),
}

/// `find_applied_remediation_ids` returns IDs for attempts matching the supplied ID.
/// `AppliedRemediationIdQueryType::Machine` returns
/// `(matching remediation IDs, [supplied machine ID])`.
/// `AppliedRemediationIdQueryType::RemediationId` returns
/// `([supplied remediation ID], matching DPU IDs)`.
///
/// The supplied ID is returned even when no attempts match. Matching IDs have one
/// entry per attempt, in no particular order, so retries can repeat an ID.
/// Only ID columns are read, so incompatible `status` JSON does not fail this
/// lookup. [`find_remediations_by_remediation_id_and_machine`] still reports it
/// as an error.
pub async fn find_applied_remediation_ids(
    conn: impl DbReader<'_>,
    id_query_args: AppliedRemediationIdQueryType,
) -> Result<(Vec<RemediationId>, Vec<DpuMachineId>), DatabaseError> {
    let ids = match id_query_args {
        AppliedRemediationIdQueryType::Machine(machine_id) => {
            let query = "SELECT id FROM applied_dpu_remediations WHERE dpu_machine_id = $1";
            let remediation_ids = sqlx::query_scalar::<_, RemediationId>(query)
                .bind(machine_id)
                .fetch_all(conn)
                .await
                .map_err(|e| DatabaseError::new(query, e))?;

            (remediation_ids, vec![machine_id])
        }
        AppliedRemediationIdQueryType::RemediationId(remediation_id) => {
            let query = "SELECT dpu_machine_id FROM applied_dpu_remediations WHERE id = $1";
            let machine_ids = sqlx::query_scalar::<_, DpuMachineId>(query)
                .bind(remediation_id)
                .fetch_all(conn)
                .await
                .map_err(|e| DatabaseError::new(query, e))?;

            (vec![remediation_id], machine_ids)
        }
    };

    Ok(ids)
}

pub async fn find_remediations_by_remediation_id_and_machine(
    conn: impl DbReader<'_>,
    remediation_id: RemediationId,
    machine_id: &DpuMachineId,
) -> Result<Vec<AppliedRemediation>, DatabaseError> {
    let query = format!(
        "SELECT {}
        FROM applied_dpu_remediations WHERE id=$1 AND dpu_machine_id=$2 ORDER BY attempt DESC",
        AppliedRemediation::db_table_columns(),
    );
    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(remediation_id)
        .bind(machine_id)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::new(&query, e))
}

/// Records the script's approver in `script_reviewed_by`. Locks the remediation
/// until the transaction ends so another approval cannot change that field
/// between the check and the write.
///
/// `FOR NO KEY UPDATE` permits the foreign-key checks used when inserting
/// remediation results while preventing competing changes to this row.
pub async fn persist_approve_remediation(
    value: ApproveRemediation,
    txn: &mut crate::Transaction<'_>,
) -> Result<(), DatabaseError> {
    let existing_query = "SELECT
            id, script, retries, enabled, script_reviewed_by, script_author, creation_time,
            metadata_name, metadata_description, metadata_labels
        FROM dpu_remediations WHERE id=$1 FOR NO KEY UPDATE";
    let existing_remediation: Remediation = sqlx::query_as(existing_query)
        .bind(value.id)
        .fetch_optional(txn.deref_mut())
        .await
        .map_err(|e| DatabaseError::new(existing_query, e))?
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "dpu_remediations.id",
            id: value.id.to_string(),
        })?;

    if existing_remediation.author.as_str() == value.reviewer.as_str() {
        return Err(DatabaseError::InvalidArgument("Reviewer cannot be the same person as Author for remediation, must be different person.".to_string()));
    } else if let Some(reviewer) = existing_remediation.reviewer.as_ref() {
        let reviewer = reviewer.as_str();
        if !reviewer.is_empty() {
            return Err(DatabaseError::InvalidArgument(format!(
                "Reviewer is already set to '{reviewer}', cannot overwrite.  Revoke if necessary.",
            )));
        }
    }

    let update_query = "UPDATE dpu_remediations SET script_reviewed_by=$1 WHERE id=$2";
    let _ = sqlx::query(update_query)
        .bind(value.reviewer.as_str())
        .bind(value.id)
        .execute(txn.deref_mut())
        .await
        .map_err(|e| DatabaseError::new(update_query, e))?;

    Ok(())
}

pub async fn persist_revoke_remediation(
    value: RevokeRemediation,
    txn: &mut crate::Transaction<'_>,
) -> Result<(), DatabaseError> {
    let update_query =
        "UPDATE dpu_remediations SET script_reviewed_by=NULL,enabled=false WHERE id=$1";
    let _ = sqlx::query(update_query)
        .bind(value.id)
        .execute(txn.deref_mut())
        .await
        .map_err(|e| DatabaseError::new(update_query, e))?;

    Ok(())
}

/// Sets `enabled` after checking that `script_reviewed_by` records an approval.
/// Locks the remediation until the transaction ends so revocation cannot clear
/// that approval between the check and the write.
pub async fn persist_enable_remediation(
    value: EnableRemediation,
    txn: &mut crate::Transaction<'_>,
) -> Result<(), DatabaseError> {
    let existing_query = "SELECT
            id, script, retries, enabled, script_reviewed_by, script_author, creation_time,
            metadata_name, metadata_description, metadata_labels
        FROM dpu_remediations WHERE id=$1 FOR NO KEY UPDATE";
    let existing_remediation: Remediation = sqlx::query_as(existing_query)
        .bind(value.id)
        .fetch_optional(txn.deref_mut())
        .await
        .map_err(|e| DatabaseError::new(existing_query, e))?
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "dpu_remediations.id",
            id: value.id.to_string(),
        })?;

    if existing_remediation.reviewer.is_none() {
        return Err(DatabaseError::InvalidArgument(
            "Cannot enable a remediation that has not been approved.".to_string(),
        ));
    }

    let update_query = "UPDATE dpu_remediations SET enabled=true WHERE id=$1";
    let _ = sqlx::query(update_query)
        .bind(value.id)
        .execute(txn.deref_mut())
        .await
        .map_err(|e| DatabaseError::new(update_query, e))?;

    Ok(())
}

pub async fn persist_disable_remediation(
    value: DisableRemediation,
    txn: &mut crate::Transaction<'_>,
) -> Result<(), DatabaseError> {
    let update_query = "UPDATE dpu_remediations SET enabled=false WHERE id=$1";
    let _ = sqlx::query(update_query)
        .bind(value.id)
        .execute(txn.deref_mut())
        .await
        .map_err(|e| DatabaseError::new(update_query, e))?;

    Ok(())
}
