/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::collections::HashMap;

use carbide_uuid::DbTable;
use carbide_uuid::rack::{RackGroupId, RackId};
use model::expected_rack_group::{
    ExpectedRackGroup, ExpectedRackGroupRack, RackGroupProtocol, RackGroupTopology,
};
use model::metadata::Metadata;
use sqlx::{FromRow, PgConnection};

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

#[derive(FromRow, carbide_macros::DbTable)]
#[db_table(name = "expected_rack_groups")]
struct GroupRow {
    rack_group_id: RackGroupId,
    topology: String,
    protocol: Option<String>,
    racks: sqlx::types::Json<Vec<ExpectedRackGroupRack>>,
    metadata_name: String,
    metadata_description: String,
    metadata_labels: sqlx::types::Json<HashMap<String, String>>,
}

impl GroupRow {
    fn into_group(self) -> ExpectedRackGroup {
        ExpectedRackGroup {
            rack_group_id: self.rack_group_id,
            topology: RackGroupTopology::new(self.topology),
            protocol: self.protocol.map(RackGroupProtocol::new),
            racks: self.racks.0,
            metadata: Metadata {
                name: self.metadata_name,
                description: self.metadata_description,
                labels: self.metadata_labels.0,
            },
        }
    }
}

pub async fn find_by_rack_group_id(
    conn: impl DbReader<'_>,
    rack_group_id: &RackGroupId,
) -> DatabaseResult<Option<ExpectedRackGroup>> {
    let query = format!(
        "SELECT {} FROM expected_rack_groups WHERE rack_group_id=$1",
        GroupRow::db_table_columns()
    );
    let Some(row): Option<GroupRow> = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(rack_group_id)
        .fetch_optional(conn)
        .await
        .map_err(|err| DatabaseError::query(&query, err))?
    else {
        return Ok(None);
    };
    Ok(Some(row.into_group()))
}

/// Locks up to two matching groups for reading so callers can reject ambiguous membership.
pub async fn find_by_rack_id(
    txn: &mut PgConnection,
    rack_id: &RackId,
) -> DatabaseResult<Vec<ExpectedRackGroup>> {
    let query = format!(
        "SELECT {} FROM expected_rack_groups WHERE racks @> $1 ORDER BY rack_group_id LIMIT 2 FOR SHARE",
        GroupRow::db_table_columns()
    );
    let rows: Vec<GroupRow> = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(sqlx::types::Json(
            serde_json::json!([{"rack_id": rack_id.as_str()}]),
        ))
        .fetch_all(txn)
        .await
        .map_err(|err| DatabaseError::query(&query, err))?;
    Ok(rows.into_iter().map(GroupRow::into_group).collect())
}

/// Returns all expected rack groups ordered by their external ID.
pub async fn find_all(conn: impl DbReader<'_>) -> DatabaseResult<Vec<ExpectedRackGroup>> {
    let query = format!(
        "SELECT {} FROM expected_rack_groups ORDER BY rack_group_id",
        GroupRow::db_table_columns()
    );
    let rows: Vec<GroupRow> = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .fetch_all(conn)
        .await
        .map_err(|err| DatabaseError::query(&query, err))?;

    Ok(rows.into_iter().map(GroupRow::into_group).collect())
}

pub async fn find_ids(conn: impl DbReader<'_>) -> DatabaseResult<Vec<RackGroupId>> {
    let query = "SELECT rack_group_id FROM expected_rack_groups ORDER BY rack_group_id";
    sqlx::query_scalar(query)
        .fetch_all(conn)
        .await
        .map_err(|err| DatabaseError::query(query, err))
}

pub async fn find_by_ids(
    conn: impl DbReader<'_>,
    ids: &[RackGroupId],
) -> DatabaseResult<Vec<ExpectedRackGroup>> {
    let query = format!(
        "SELECT {} FROM expected_rack_groups WHERE rack_group_id = ANY($1) ORDER BY rack_group_id",
        GroupRow::db_table_columns()
    );
    let values: Vec<&str> = ids.iter().map(RackGroupId::as_str).collect();
    let rows: Vec<GroupRow> = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(values)
        .fetch_all(conn)
        .await
        .map_err(|err| DatabaseError::query(&query, err))?;
    Ok(rows.into_iter().map(GroupRow::into_group).collect())
}

pub(crate) async fn check_rack_ownership(
    conn: impl DbReader<'_>,
    group: &ExpectedRackGroup,
) -> DatabaseResult<()> {
    let ids: Vec<_> = group
        .racks
        .iter()
        .map(|rack| rack.rack_id.as_str())
        .collect();
    let query = "SELECT member->>'rack_id', rack_group_id FROM expected_rack_groups
        CROSS JOIN LATERAL jsonb_array_elements(racks) AS member
        WHERE rack_group_id <> $1 AND member->>'rack_id' = ANY($2)
        ORDER BY rack_group_id, member->>'rack_id' LIMIT 1";
    let conflict: Option<(String, RackGroupId)> = sqlx::query_as(query)
        .bind(&group.rack_group_id)
        .bind(ids)
        .fetch_optional(conn)
        .await
        .map_err(|err| DatabaseError::query(query, err))?;
    if let Some((rack_id, owner)) = conflict {
        return Err(DatabaseError::InvalidArgument(format!(
            "rack {rack_id} already belongs to expected rack group {owner}"
        )));
    }
    Ok(())
}

pub async fn create(
    txn: &mut PgConnection,
    group: &ExpectedRackGroup,
) -> DatabaseResult<ExpectedRackGroup> {
    lock_for_write(txn).await?;
    let query = "INSERT INTO expected_rack_groups
        (rack_group_id, topology, protocol, racks, metadata_name, metadata_description, metadata_labels)
        VALUES ($1, $2, $3, $4, $5, $6, $7)";
    let mut insert = crate::Transaction::begin_inner(txn).await?;
    sqlx::query(query)
        .bind(&group.rack_group_id)
        .bind(group.topology.as_str())
        .bind(group.protocol.as_ref().map(RackGroupProtocol::as_str))
        .bind(sqlx::types::Json(&group.racks))
        .bind(&group.metadata.name)
        .bind(&group.metadata.description)
        .bind(sqlx::types::Json(&group.metadata.labels))
        .execute(&mut *insert)
        .await
        .map_err(|err| match err {
            sqlx::Error::Database(ref error)
                if error.constraint() == Some("expected_rack_groups_pkey") =>
            {
                DatabaseError::AlreadyFoundError {
                    kind: "expected_rack_group",
                    id: group.rack_group_id.to_string(),
                }
            }
            _ => DatabaseError::query(query, err),
        })?;
    check_rack_ownership(&mut insert, group).await?;
    insert.commit().await?;
    Ok(group.clone())
}

pub async fn update(txn: &mut PgConnection, group: &ExpectedRackGroup) -> DatabaseResult<()> {
    lock_for_write(txn).await?;
    let lock = "SELECT rack_group_id FROM expected_rack_groups WHERE rack_group_id=$1 FOR UPDATE";
    sqlx::query(lock)
        .bind(&group.rack_group_id)
        .execute(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(lock, e))?;
    if let Some(existing) = find_by_rack_group_id(&mut *txn, &group.rack_group_id).await?
        && existing.racks != group.racks
    {
        let query = "SELECT EXISTS (SELECT 1 FROM nvlink_domains WHERE rack_group_id=$1)";
        let used: bool = sqlx::query_scalar(query)
            .bind(&group.rack_group_id)
            .fetch_one(&mut *txn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?;
        if used {
            return Err(DatabaseError::FailedPrecondition(
                "delete NVLink domains before changing their rack group's racks".into(),
            ));
        }
        check_rack_ownership(&mut *txn, group).await?;
    }
    let query = "UPDATE expected_rack_groups SET topology=$1, protocol=$2, racks=$3, metadata_name=$4, metadata_description=$5, metadata_labels=$6 WHERE rack_group_id=$7";
    let result = sqlx::query(query)
        .bind(group.topology.as_str())
        .bind(group.protocol.as_ref().map(RackGroupProtocol::as_str))
        .bind(sqlx::types::Json(&group.racks))
        .bind(&group.metadata.name)
        .bind(&group.metadata.description)
        .bind(sqlx::types::Json(&group.metadata.labels))
        .bind(&group.rack_group_id)
        .execute(&mut *txn)
        .await
        .map_err(|err| DatabaseError::query(query, err))?;
    if result.rows_affected() == 0 {
        return Err(DatabaseError::NotFoundError {
            kind: "expected_rack_group",
            id: group.rack_group_id.to_string(),
        });
    }

    Ok(())
}

pub async fn delete(txn: &mut PgConnection, rack_group_id: &RackGroupId) -> DatabaseResult<()> {
    let query = "DELETE FROM expected_rack_groups WHERE rack_group_id=$1";
    let result = sqlx::query(query)
        .bind(rack_group_id)
        .execute(txn)
        .await
        .map_err(|err| group_dependency_error(query, err))?;
    if result.rows_affected() == 0 {
        return Err(DatabaseError::NotFoundError {
            kind: "expected_rack_group",
            id: rack_group_id.to_string(),
        });
    }
    Ok(())
}

pub async fn clear(txn: &mut PgConnection) -> DatabaseResult<()> {
    lock_for_write(txn).await?;
    let query = "DELETE FROM expected_rack_groups";
    sqlx::query(query)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|err| group_dependency_error(query, err))
}

async fn lock_for_write(txn: &mut PgConnection) -> DatabaseResult<()> {
    // Serialize ownership checks and replacements, including claims on previously absent racks.
    let lock = "LOCK TABLE expected_rack_groups IN SHARE ROW EXCLUSIVE MODE";
    sqlx::query(lock)
        .execute(&mut *txn)
        .await
        .map_err(|err| DatabaseError::query(lock, err))?;
    Ok(())
}

fn group_dependency_error(query: &str, error: sqlx::Error) -> DatabaseError {
    if error
        .as_database_error()
        .is_some_and(|e| e.is_foreign_key_violation())
    {
        DatabaseError::FailedPrecondition(
            "cannot delete or replace rack groups while dependent records exist".into(),
        )
    } else {
        DatabaseError::query(query, error)
    }
}

#[cfg(test)]
mod tests;
