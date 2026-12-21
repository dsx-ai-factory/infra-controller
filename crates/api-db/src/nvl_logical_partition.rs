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

use carbide_uuid::nvlink::NvLinkLogicalPartitionId;
use config_version::ConfigVersion;
use model::metadata::Metadata;
use model::nvl_logical_partition::{
    LogicalPartition, LogicalPartitionSnapshotPgJson, LogicalPartitionState,
    MulticastGroupsLimitScope, NewLogicalPartition,
};
use sqlx::PgConnection;

use crate::db_read::DbReader;
use crate::{
    ColumnInfo, ConditionalWrite, DatabaseError, FilterableQueryBuilder, ObjectColumnFilter,
};

#[derive(Copy, Clone)]
pub struct IdColumn;
impl ColumnInfo<'_> for IdColumn {
    type TableType = LogicalPartition;
    type ColumnType = NvLinkLogicalPartitionId;

    fn column_name(&self) -> &'static str {
        "id"
    }
}

#[derive(Clone, Copy)]
pub struct NameColumn;
impl<'a> ColumnInfo<'a> for NameColumn {
    type TableType = LogicalPartition;
    type ColumnType = &'a str;

    fn column_name(&self) -> &'static str {
        "id"
    }
}

pub async fn create(
    value: &NewLogicalPartition,
    txn: &mut PgConnection,
) -> Result<LogicalPartition, DatabaseError> {
    let state = LogicalPartitionState::Ready;
    let config = &value.config;
    let config_version = ConfigVersion::initial();

    let query = "INSERT INTO nvlink_logical_partitions (
                id,
                name,
                description,
                labels,
                tenant_organization_id,
                config_version,
                partition_state)
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            RETURNING row_to_json(nvlink_logical_partitions.*)";

    let partition: LogicalPartitionSnapshotPgJson = sqlx::query_as(query)
        .bind(value.id)
        .bind(&config.metadata.name)
        .bind(&config.metadata.description)
        .bind(sqlx::types::Json(&config.metadata.labels))
        .bind(&config.tenant_organization_id)
        .bind(config_version)
        .bind(sqlx::types::Json(&state))
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::new(query, e))?;
    partition
        .try_into()
        .map_err(|e| DatabaseError::new(query, e))
}

/// Retrieves the IDs of all NvLink partitions
///
/// * `txn` - A reference to a currently open database transaction
pub async fn for_tenant(
    txn: impl DbReader<'_>,
    tenant_organization_id: String,
) -> Result<Vec<LogicalPartition>, DatabaseError> {
    let results: Vec<LogicalPartition> = {
        let query = "SELECT row_to_json(p.*) FROM nvlink_logical_partitions p
                     WHERE tenant_organization_id=$1";
        let partitions: Vec<LogicalPartitionSnapshotPgJson> = sqlx::query_as(query)
            .bind(tenant_organization_id)
            .fetch_all(txn)
            .await
            .map_err(|e| DatabaseError::new(query, e))?;

        partitions
            .into_iter()
            .map(|p| p.try_into())
            .collect::<Result<Vec<LogicalPartition>, sqlx::Error>>()
            .map_err(|e| DatabaseError::new(query, e))?
    };

    Ok(results)
}

pub async fn find_ids(
    txn: impl DbReader<'_>,
    filter: model::nvl_logical_partition::NvLinkLogicalPartitionSearchFilter,
) -> Result<Vec<NvLinkLogicalPartitionId>, DatabaseError> {
    // build query
    let mut builder = sqlx::QueryBuilder::new("SELECT id FROM nvlink_logical_partitions");
    if let Some(name) = &filter.name {
        builder.push(" WHERE name = ");
        builder.push_bind(name);
    }

    let query = builder.build_query_as();
    let ids: Vec<NvLinkLogicalPartitionId> = query
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("nvlink_logical_partition::find_ids", e))?;

    Ok(ids)
}

pub async fn find_by<'a, C: ColumnInfo<'a, TableType = LogicalPartition>>(
    txn: impl DbReader<'_>,
    filter: ObjectColumnFilter<'a, C>,
) -> Result<Vec<LogicalPartition>, DatabaseError> {
    let mut query = FilterableQueryBuilder::new(
        "SELECT row_to_json(p.*) FROM (SELECT * FROM nvlink_logical_partitions) p",
    )
    .filter(&filter);

    let partitions: Vec<LogicalPartitionSnapshotPgJson> = query
        .build_query_as()
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new(query.sql(), e))?;

    partitions
        .into_iter()
        .map(|p| p.try_into())
        .collect::<Result<Vec<LogicalPartition>, sqlx::Error>>()
        .map_err(|e| DatabaseError::new(query.sql(), e))
}

/// Updates the partition state that is owned by the state controller
/// under the premise that the curren controller state version didn't change.
pub async fn try_update_partition_state(
    txn: &mut PgConnection,
    partition_id: NvLinkLogicalPartitionId,
    expected_version: ConfigVersion,
    new_state: &LogicalPartitionState,
) -> Result<bool, DatabaseError> {
    let next_version = expected_version.increment();

    let query = "UPDATE nvlink_logical_partitions SET partition_state_version=$1, partition_state=$2::json WHERE id=$3::uuid AND partition_state_version=$4 RETURNING id";
    let query_result = sqlx::query_as::<_, NvLinkLogicalPartitionId>(query)
        .bind(next_version)
        .bind(sqlx::types::Json(new_state))
        .bind(partition_id)
        .bind(expected_version)
        .fetch_one(txn)
        .await;

    match query_result {
        Ok(_partition_id) => Ok(true),
        Err(sqlx::Error::RowNotFound) => Ok(false),
        Err(e) => Err(DatabaseError::new(query, e)),
    }
}
pub async fn mark_as_deleted(
    partition: &LogicalPartition,
    txn: &mut PgConnection,
) -> Result<NvLinkLogicalPartitionId, DatabaseError> {
    let query = "UPDATE nvlink_logical_partitions SET updated=NOW(), deleted=NOW() WHERE id=$1::uuid RETURNING id";
    let partition: NvLinkLogicalPartitionId = sqlx::query_as(query)
        .bind(partition.id)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::new(query, e))?;

    Ok(partition)
}

/// `LogicalPartitionNotCurrent` means the partition is missing or its config
/// version no longer matches the snapshot. The write does not distinguish these
/// cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalPartitionNotCurrent;

/// `update` changes metadata and advances the config version only while the
/// partition still has the snapshot's version.
///
/// Returns `Applied(partition_id)` on success, or
/// `NotApplied(LogicalPartitionNotCurrent)` for a missing or changed partition.
/// Database failures remain errors; the caller must commit the transaction.
pub async fn update(
    partition: &LogicalPartition,
    metadata: &Metadata,
    txn: &mut PgConnection,
) -> Result<ConditionalWrite<NvLinkLogicalPartitionId, LogicalPartitionNotCurrent>, DatabaseError> {
    let next_version = partition.config_version.increment();
    let query = "UPDATE nvlink_logical_partitions SET name=$1, description=$2, labels=$3, updated=NOW(), config_version=$4
                 WHERE id=$5::uuid AND config_version=$6 RETURNING id";

    let updated_id: Option<NvLinkLogicalPartitionId> = sqlx::query_as(query)
        .bind(&metadata.name)
        .bind(&metadata.description)
        .bind(sqlx::types::Json(&metadata.labels))
        .bind(next_version)
        .bind(partition.id)
        .bind(partition.config_version)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new(query, e))?;

    Ok(match updated_id {
        Some(partition_id) => ConditionalWrite::Applied(partition_id),
        None => ConditionalWrite::NotApplied(LogicalPartitionNotCurrent),
    })
}

/// Sets or clears the multicast groups limit an admin chose for a logical
/// partition in one scope (rack or chassis serial), leaving its other scopes
/// alone. Skips partitions marked deleted. The config version is left alone, so
/// a concurrent tenant update is not rejected.
///
/// Returns the updated partition, or `None` if there is no such partition.
pub async fn set_multicast_groups_limit(
    partition_id: NvLinkLogicalPartitionId,
    scope: &MulticastGroupsLimitScope,
    multicast_groups_limit: Option<u32>,
    txn: &mut PgConnection,
) -> Result<Option<LogicalPartition>, DatabaseError> {
    let (query, key) = match scope {
        MulticastGroupsLimitScope::Rack(rack_id) => (
            "UPDATE nvlink_logical_partitions SET
                 rack_multicast_groups_limits = CASE
                     WHEN $1::integer IS NULL THEN rack_multicast_groups_limits - $2::text
                     ELSE jsonb_set(rack_multicast_groups_limits, ARRAY[$2::text], to_jsonb($1::integer))
                 END,
                 updated=NOW()
             WHERE id=$3 AND deleted IS NULL
             RETURNING row_to_json(nvlink_logical_partitions.*)",
            rack_id.as_str(),
        ),
        MulticastGroupsLimitScope::ChassisSerial(serial) => (
            "UPDATE nvlink_logical_partitions SET
                 chassis_serial_multicast_groups_limits = CASE
                     WHEN $1::integer IS NULL THEN chassis_serial_multicast_groups_limits - $2::text
                     ELSE jsonb_set(chassis_serial_multicast_groups_limits, ARRAY[$2::text], to_jsonb($1::integer))
                 END,
                 updated=NOW()
             WHERE id=$3 AND deleted IS NULL
             RETURNING row_to_json(nvlink_logical_partitions.*)",
            serial.as_str(),
        ),
    };
    let partition: Option<LogicalPartitionSnapshotPgJson> = sqlx::query_as(query)
        .bind(multicast_groups_limit.map(i64::from))
        .bind(key)
        .bind(partition_id)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new(query, e))?;
    partition
        .map(TryInto::try_into)
        .transpose()
        .map_err(|e| DatabaseError::new(query, e))
}

/// Hard-deletes the given logical partitions, except those an
/// `nvlink_partitions` row still references, and returns the ids it deleted.
/// Ids with no row are ignored.
///
/// The candidate rows are locked first. A concurrent insert of a referencing
/// `nvlink_partitions` row takes a key-share lock on its parent, so an insert
/// in flight commits before the lock is granted and is then visible to the
/// reference check, and one that starts later waits for this transaction.
/// Without the lock, the check could miss an uncommitted insert, the delete
/// would block on it, and the foreign key would fail the whole statement,
/// rolling back every other eligible deletion.
pub async fn final_delete_unreferenced(
    partition_ids: &[NvLinkLogicalPartitionId],
    txn: &mut PgConnection,
) -> Result<Vec<NvLinkLogicalPartitionId>, DatabaseError> {
    let lock = "SELECT id FROM nvlink_logical_partitions WHERE id = ANY($1) FOR UPDATE";
    sqlx::query(lock)
        .bind(partition_ids)
        .execute(&mut *txn)
        .await
        .map_err(|e| DatabaseError::new(lock, e))?;

    let query = "DELETE FROM nvlink_logical_partitions lp
                 WHERE lp.id = ANY($1)
                   AND NOT EXISTS (
                       SELECT 1 FROM nvlink_partitions p WHERE p.logical_partition_id = lp.id
                   )
                 RETURNING lp.id";
    sqlx::query_scalar(query)
        .bind(partition_ids)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new(query, e))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use model::nvl_logical_partition::LogicalPartitionConfig;
    use tokio::sync::Barrier;

    use super::*;
    use crate::TransactionVending as _;

    const MULTICAST_SCALE_MIGRATION: &str =
        include_str!("../migrations/20261202101500_nvlink_multicast_scale_with_gpu_count.sql");

    #[crate::sqlx_test]
    async fn for_tenant_returns_only_matching_partitions(pool: sqlx::PgPool) {
        let expected = create(
            &NewLogicalPartition {
                id: uuid::Uuid::new_v4().into(),
                config: LogicalPartitionConfig {
                    metadata: Metadata {
                        name: "partition".to_string(),
                        labels: [("team".to_string(), "compute".to_string())].into(),
                        ..Default::default()
                    },
                    tenant_organization_id: "example".parse().unwrap(),
                },
            },
            &mut pool.acquire().await.unwrap(),
        )
        .await
        .unwrap();

        let matches = for_tenant(&pool, "example".to_string()).await.unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, expected.id);
        assert_eq!(matches[0].labels, expected.labels);

        let other = for_tenant(&pool, "other".to_string()).await.unwrap();
        assert!(other.is_empty());
    }

    // sqlx_test applies every migration on empty tables, which never exercises the
    // new column defaults against existing rows. Rewind to the predecessor schema first.
    #[crate::sqlx_test]
    async fn multicast_scale_migration_leaves_existing_rows_unscaled(pool: sqlx::PgPool) {
        sqlx::raw_sql(
            "ALTER TABLE nvlink_logical_partitions
                 DROP COLUMN scale_multicast_with_gpu_count;
             ALTER TABLE nvlink_partitions
                 DROP COLUMN multicast_groups_limit;",
        )
        .execute(&pool)
        .await
        .unwrap();

        let logical_partition_id: NvLinkLogicalPartitionId = sqlx::query_scalar(
            "INSERT INTO nvlink_logical_partitions (name, tenant_organization_id, config_version)
             VALUES ('existing', 'tenant-a', $1) RETURNING id",
        )
        .bind(ConfigVersion::initial())
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO nvlink_partitions (nmx_c_partition_id, name, domain_uuid, logical_partition_id)
             VALUES (7, 'existing', gen_random_uuid(), $1)",
        )
        .bind(logical_partition_id)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::raw_sql(MULTICAST_SCALE_MIGRATION)
            .execute(&pool)
            .await
            .unwrap();

        let scaled: bool = sqlx::query_scalar(
            "SELECT scale_multicast_with_gpu_count FROM nvlink_logical_partitions WHERE id = $1",
        )
        .bind(logical_partition_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            !scaled,
            "an existing logical partition keeps the flat limit"
        );

        let partitions = crate::nvl_partition::find_by(
            &pool,
            ObjectColumnFilter::<crate::nvl_partition::IdColumn>::All,
        )
        .await
        .unwrap();
        assert_eq!(partitions.len(), 1);
        assert_eq!(
            partitions[0].multicast_groups_limit, None,
            "the limit of an existing partition is unknown"
        );
    }

    #[crate::sqlx_test]
    async fn labels_default_for_existing_partitions_and_older_writers(pool: sqlx::PgPool) {
        sqlx::query("ALTER TABLE nvlink_logical_partitions DROP COLUMN labels")
            .execute(&pool)
            .await
            .unwrap();
        let old_insert =
            "INSERT INTO nvlink_logical_partitions (tenant_organization_id, config_version)
                          VALUES ('example', 'V1-T0')";
        sqlx::query(old_insert).execute(&pool).await.unwrap();
        sqlx::raw_sql(include_str!(
            "../migrations/20261203033041_nvlink_logical_partition_labels.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(old_insert).execute(&pool).await.unwrap();

        let partitions = find_by(&pool, ObjectColumnFilter::<IdColumn>::All)
            .await
            .unwrap();
        assert_eq!(partitions.len(), 2);
        assert!(
            partitions
                .iter()
                .all(|partition| partition.labels.is_empty())
        );
    }

    #[crate::sqlx_test]
    async fn concurrent_metadata_updates_require_current_version(pool: sqlx::PgPool) {
        async fn update_metadata(
            pool: &sqlx::PgPool,
            barrier: &Barrier,
            id: NvLinkLogicalPartitionId,
            name: &str,
        ) -> ConditionalWrite<NvLinkLogicalPartitionId, LogicalPartitionNotCurrent> {
            let mut txn = pool.txn_begin().await.unwrap();
            let partition = find_by(txn.as_mut(), ObjectColumnFilter::One(IdColumn, &id))
                .await
                .unwrap()
                .remove(0);

            // Both transactions must read the same revision before either writes.
            barrier.wait().await;
            let result = update(
                &partition,
                &Metadata {
                    name: name.to_string(),
                    description: format!("{name} description"),
                    ..Default::default()
                },
                &mut txn,
            )
            .await
            .unwrap();
            txn.commit().await.unwrap();
            result
        }

        let mut txn = pool.txn_begin().await.unwrap();
        let partition = create(
            &NewLogicalPartition {
                id: uuid::Uuid::new_v4().into(),
                config: LogicalPartitionConfig {
                    metadata: Metadata {
                        name: "initial".to_string(),
                        ..Default::default()
                    },
                    tenant_organization_id: "example".parse().unwrap(),
                },
            },
            &mut txn,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();

        let barrier = Barrier::new(2);
        let results = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                update_metadata(&pool, &barrier, partition.id, "first"),
                update_metadata(&pool, &barrier, partition.id, "second"),
            )
        })
        .await
        .expect("competing metadata updates must finish");

        let (name, applied_id) = match results {
            (
                ConditionalWrite::Applied(id),
                ConditionalWrite::NotApplied(LogicalPartitionNotCurrent),
            ) => ("first", id),
            (
                ConditionalWrite::NotApplied(LogicalPartitionNotCurrent),
                ConditionalWrite::Applied(id),
            ) => ("second", id),
            results => panic!("expected one applied update and one rejected update: {results:?}"),
        };
        assert_eq!(applied_id, partition.id);
        let persisted = find_by(&pool, ObjectColumnFilter::One(IdColumn, &partition.id))
            .await
            .unwrap()
            .remove(0);
        assert_eq!(persisted.name, name);
        assert_eq!(persisted.description, format!("{name} description"));
        assert_eq!(
            persisted.config_version.version_nr(),
            partition.config_version.version_nr() + 1
        );
    }

    /// The purge deletes only the requested partitions that no
    /// `nvlink_partitions` row references, in one statement, and reports
    /// which ones it deleted.
    #[crate::sqlx_test]
    async fn final_delete_unreferenced_keeps_referenced_partitions(pool: sqlx::PgPool) {
        async fn create_logical(txn: &mut PgConnection, name: &str) -> NvLinkLogicalPartitionId {
            create(
                &NewLogicalPartition {
                    id: uuid::Uuid::new_v4().into(),
                    config: LogicalPartitionConfig {
                        metadata: Metadata {
                            name: name.to_string(),
                            ..Default::default()
                        },
                        tenant_organization_id: "example".parse().unwrap(),
                    },
                },
                txn,
            )
            .await
            .unwrap()
            .id
        }

        let mut txn = pool.txn_begin().await.unwrap();
        let referenced = create_logical(&mut txn, "referenced").await;
        let unreferenced = create_logical(&mut txn, "unreferenced").await;
        let unrequested = create_logical(&mut txn, "unrequested").await;
        crate::nvl_partition::create(
            &model::nvl_partition::NewNvlPartition {
                id: carbide_uuid::nvlink::NvLinkPartitionId::new(),
                name: model::nvl_partition::NvlPartitionName::try_from("stale".to_string())
                    .unwrap(),
                logical_partition_id: referenced,
                domain_uuid: carbide_uuid::nvlink::NvLinkFabricId::new(),
                nmx_c_partition_id: 1,
                multicast_groups_limit: None,
            },
            &mut txn,
        )
        .await
        .unwrap();
        let missing: NvLinkLogicalPartitionId = uuid::Uuid::new_v4().into();

        let deleted = final_delete_unreferenced(&[referenced, unreferenced, missing], &mut txn)
            .await
            .unwrap();
        assert_eq!(deleted, vec![unreferenced]);

        let mut remaining: Vec<_> = find_by(txn.as_mut(), ObjectColumnFilter::<IdColumn>::All)
            .await
            .unwrap()
            .into_iter()
            .map(|lp| lp.id)
            .collect();
        remaining.sort();
        let mut expected = vec![referenced, unrequested];
        expected.sort();
        assert_eq!(remaining, expected);
        txn.rollback().await.unwrap();
    }

    /// A physical partition row inserted but not yet committed when the purge
    /// starts must not fail the purge: the purge waits for the insert, then
    /// keeps the partition it references and deletes the other one.
    #[crate::sqlx_test]
    async fn final_delete_unreferenced_waits_for_in_flight_reference(pool: sqlx::PgPool) {
        async fn create_logical(txn: &mut PgConnection, name: &str) -> NvLinkLogicalPartitionId {
            create(
                &NewLogicalPartition {
                    id: uuid::Uuid::new_v4().into(),
                    config: LogicalPartitionConfig {
                        metadata: Metadata {
                            name: name.to_string(),
                            ..Default::default()
                        },
                        tenant_organization_id: "example".parse().unwrap(),
                    },
                },
                txn,
            )
            .await
            .unwrap()
            .id
        }

        let mut setup = pool.txn_begin().await.unwrap();
        let referenced = create_logical(&mut setup, "referenced").await;
        let unreferenced = create_logical(&mut setup, "unreferenced").await;
        setup.commit().await.unwrap();

        // The insert holds its transaction open until the purge is blocked on it.
        let mut inserting = pool.txn_begin().await.unwrap();
        crate::nvl_partition::create(
            &model::nvl_partition::NewNvlPartition {
                id: carbide_uuid::nvlink::NvLinkPartitionId::new(),
                name: model::nvl_partition::NvlPartitionName::try_from("in-flight".to_string())
                    .unwrap(),
                logical_partition_id: referenced,
                domain_uuid: carbide_uuid::nvlink::NvLinkFabricId::new(),
                nmx_c_partition_id: 1,
                multicast_groups_limit: None,
            },
            &mut inserting,
        )
        .await
        .unwrap();

        let (mut txn, purge_pid) = tokio::time::timeout(Duration::from_secs(10), async {
            let mut txn = pool.txn_begin().await.unwrap();
            let purge_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *txn)
                .await
                .unwrap();
            (txn, purge_pid)
        })
        .await
        .expect("could not prepare the purge transaction");
        let mut purge = tokio::spawn(async move {
            let deleted = final_delete_unreferenced(&[referenced, unreferenced], &mut txn)
                .await
                .unwrap();
            txn.commit().await.unwrap();
            deleted
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            // Observe from the held insert connection so the two transactions
            // don't need a third pool slot to prove their lock ordering.
            tokio::select! {
                result = &mut purge => panic!("purge finished before the insert committed: {result:?}"),
                _ = async {
                    loop {
                        let blocked: bool = sqlx::query_scalar(
                            "SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))",
                        )
                        .bind(purge_pid)
                        .fetch_one(&mut *inserting)
                        .await
                        .expect("could not observe the purge's lock wait");
                        if blocked {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                } => {}
            }
        })
        .await
        .expect("purge did not wait for the in-flight insert");
        inserting.commit().await.unwrap();

        let deleted = tokio::time::timeout(Duration::from_secs(10), purge)
            .await
            .expect("purge completes once the insert commits")
            .unwrap();
        assert_eq!(deleted, vec![unreferenced]);
    }

    /// Each scope is set and cleared on its own; a tenant metadata update and the
    /// config version are left alone, and a deleted partition is not updated.
    #[crate::sqlx_test]
    async fn multicast_groups_limits_survive_metadata_updates_and_skip_deleted(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        let partition = create(
            &NewLogicalPartition {
                id: uuid::Uuid::new_v4().into(),
                config: LogicalPartitionConfig {
                    metadata: Metadata {
                        name: "rack-tenant".to_string(),
                        ..Default::default()
                    },
                    tenant_organization_id: "example".parse().unwrap(),
                },
            },
            &mut txn,
        )
        .await
        .unwrap();
        let rack_a = MulticastGroupsLimitScope::Rack("rack-a".parse().unwrap());
        let rack_b = MulticastGroupsLimitScope::Rack("rack-b".parse().unwrap());
        let chassis = MulticastGroupsLimitScope::ChassisSerial("1821220000001".to_string());
        let limits = |partition: &LogicalPartition| {
            [&rack_a, &rack_b, &chassis].map(|scope| partition.multicast_groups_limit(scope))
        };
        assert_eq!(limits(&partition), [None, None, None]);

        let mut latest = partition.clone();
        for (scope, limit) in [(&rack_a, 1020), (&rack_b, 512), (&chassis, 256)] {
            latest = set_multicast_groups_limit(partition.id, scope, Some(limit), &mut txn)
                .await
                .unwrap()
                .expect("the partition exists");
        }
        assert_eq!(limits(&latest), [Some(1020), Some(512), Some(256)]);
        assert_eq!(
            latest.config_version, partition.config_version,
            "an admin limit change leaves the tenant config version alone"
        );

        let renamed = update(
            &latest,
            &Metadata {
                name: "renamed".to_string(),
                ..Default::default()
            },
            &mut txn,
        )
        .await
        .unwrap();
        assert!(matches!(renamed, ConditionalWrite::Applied(_)));
        let after_update = find_by(
            txn.as_mut(),
            ObjectColumnFilter::One(IdColumn, &partition.id),
        )
        .await
        .unwrap()
        .remove(0);
        assert_eq!(
            limits(&after_update),
            [Some(1020), Some(512), Some(256)],
            "a tenant metadata update keeps the admin limits"
        );

        for scope in [&rack_a, &chassis] {
            latest = set_multicast_groups_limit(partition.id, scope, None, &mut txn)
                .await
                .unwrap()
                .expect("the partition exists");
        }
        assert_eq!(
            limits(&latest),
            [None, Some(512), None],
            "clearing a scope leaves the others"
        );

        mark_as_deleted(&latest, &mut txn).await.unwrap();
        assert!(
            set_multicast_groups_limit(partition.id, &rack_a, Some(56), &mut txn)
                .await
                .unwrap()
                .is_none(),
            "a deleted partition is not updated"
        );
    }
}
