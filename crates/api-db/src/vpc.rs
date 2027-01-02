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
use std::collections::HashMap;
use std::ops::DerefMut;

use carbide_uuid::DbTable;
use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::vpc::VpcId;
use config_version::ConfigVersion;
use model::dns::DnsZone;
use model::vpc::{
    ChangeVpcRoutingProfile, NewVpc, PowerResourceGroupUpdate, UpdateVpc, UpdateVpcVirtualization,
    Vpc, VpcRoutingProfileOverrides, VpcStatus,
};
use sqlx::PgConnection;

use super::{ColumnInfo, FilterableQueryBuilder, ObjectColumnFilter, network_segment, vpc};
use crate::db_read::DbReader;
use crate::dns::zone::DbDnsZone;
use crate::{DatabaseError, DatabaseResult};

#[cfg(test)]
mod test_explicit_columns;

#[derive(Clone, Copy)]
pub struct VniColumn;
impl ColumnInfo<'_> for crate::vpc::VniColumn {
    type TableType = Vpc;
    type ColumnType = i32;

    fn column_name(&self) -> &'static str {
        "vni"
    }
}

#[derive(Clone, Copy)]
pub struct IdColumn;
impl ColumnInfo<'_> for crate::vpc::IdColumn {
    type TableType = Vpc;
    type ColumnType = VpcId;

    fn column_name(&self) -> &'static str {
        "id"
    }
}

#[derive(Clone, Copy)]
pub struct NameColumn;
impl<'a> ColumnInfo<'a> for NameColumn {
    type TableType = Vpc;
    type ColumnType = &'a str;

    fn column_name(&self) -> &'static str {
        "name"
    }
}

pub async fn persist(
    value: NewVpc,
    status: VpcStatus,
    txn: &mut PgConnection,
) -> Result<Vpc, DatabaseError> {
    let query = format!(
        "INSERT INTO vpcs (id, name, organization_id, network_security_group_id, version, network_virtualization_type,
                description,
                labels, routing_profile_type, routing_profile_overrides, vni, status, power_resource_group,
                slaac_enabled, default_nvlink_logical_partition_id)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
                RETURNING {}",
        Vpc::db_table_columns(),
    );
    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(value.id)
        .bind(&value.metadata.name)
        .bind(&value.tenant_organization_id)
        .bind(&value.network_security_group_id)
        .bind(ConfigVersion::initial())
        .bind(value.network_virtualization_type)
        .bind(&value.metadata.description)
        .bind(sqlx::types::Json(&value.metadata.labels))
        .bind(value.routing_profile_type)
        .bind(value.routing_profile_overrides.map(sqlx::types::Json))
        .bind(value.vni)
        .bind(sqlx::types::Json(&status))
        .bind(value.power_resource_group)
        .bind(value.slaac_enabled)
        .bind(value.default_nvlink_logical_partition_id)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

pub async fn find_ids(
    txn: impl DbReader<'_>,
    filter: model::vpc::VpcSearchFilter,
) -> Result<Vec<VpcId>, DatabaseError> {
    // build query
    let mut builder = sqlx::QueryBuilder::new("SELECT id FROM vpcs WHERE ");
    let mut has_filter = false;
    if let Some(name) = &filter.name {
        builder.push("name = ");
        builder.push_bind(name);
        has_filter = true;
    }
    if let Some(tenant_org_id) = &filter.tenant_org_id {
        if has_filter {
            builder.push(" AND ");
        }
        builder.push("organization_id = ");
        builder.push_bind(tenant_org_id);
        has_filter = true;
    }
    if let Some(network_virtualization_type) = filter.network_virtualization_type {
        if has_filter {
            builder.push(" AND ");
        }
        builder.push("network_virtualization_type = ");
        builder.push_bind(network_virtualization_type);
        has_filter = true;
    }
    if let Some(label) = filter.label {
        if has_filter {
            builder.push(" AND ");
        }
        match (label.key.is_empty(), label.value) {
            // Label key is empty, label value is set.
            (true, Some(value)) => {
                builder.push(
                    " EXISTS (
                        SELECT 1
                        FROM jsonb_each_text(labels) AS kv
                        WHERE kv.value = ",
                );
                builder.push_bind(value);
                builder.push(")");
                has_filter = true;
            }
            // Label key is empty, label value is not set.
            (true, None) => {
                return Err(DatabaseError::InvalidArgument(
                    "finding VPCs based on label needs either key or a value.".to_string(),
                ));
            }
            // Label key is not empty, label value is not set.
            (false, None) => {
                builder.push(" labels ->> ");
                builder.push_bind(label.key);
                builder.push(" IS NOT NULL");
                has_filter = true;
            }
            // Label key is not empty, label value is set.
            (false, Some(value)) => {
                builder.push(" labels ->> ");
                builder.push_bind(label.key);
                builder.push(" = ");
                builder.push_bind(value);
                has_filter = true;
            }
        }
    }
    if has_filter {
        builder.push(" AND ");
    }
    builder.push("deleted IS NULL");

    let query = builder.build_query_as();
    let ids: Vec<VpcId> = query
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("vpc::find_ids", e))?;

    Ok(ids)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VpcRowLock {
    #[default]
    None,
    /// Coordinates parent VPC mutations with VPC-attached child mutations.
    ///
    /// Callers that need this lock to protect later statements must use a
    /// connection from an explicit transaction and keep the transaction open until
    /// the coordinated mutation is committed or rolled back.
    Mutation,
}

// Note: Following find function should not be used to search based on vpc labels.
// Recommended approach to filter by labels is to first find VPC ids.
async fn find_by_inner<'a, C: ColumnInfo<'a, TableType = Vpc>>(
    txn: impl DbReader<'_>,
    filter: ObjectColumnFilter<'a, C>,
    row_lock: VpcRowLock,
    include_deleted: bool,
) -> Result<Vec<Vpc>, DatabaseError> {
    let mut query =
        FilterableQueryBuilder::new(format!("SELECT {} FROM vpcs", Vpc::db_table_columns()))
            .filter(&filter);

    if !include_deleted {
        query.push(" AND deleted IS NULL");
    }
    if matches!(row_lock, VpcRowLock::Mutation) {
        query.push(" FOR NO KEY UPDATE");
    }
    query
        .build_query_as()
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(query.sql(), e))
}

// Note: Following find function should not be used to search based on vpc labels.
// Recommended approach to filter by labels is to first find VPC ids.
pub async fn find_by_with_lock<'a, C: ColumnInfo<'a, TableType = Vpc>>(
    txn: &mut PgConnection,
    filter: ObjectColumnFilter<'a, C>,
    row_lock: VpcRowLock,
) -> Result<Vec<Vpc>, DatabaseError> {
    find_by_inner(&mut *txn, filter, row_lock, false).await
}

pub async fn find_by<'a, C: ColumnInfo<'a, TableType = Vpc>>(
    txn: impl DbReader<'_>,
    filter: ObjectColumnFilter<'a, C>,
) -> Result<Vec<Vpc>, DatabaseError> {
    find_by_inner(txn, filter, VpcRowLock::None, false).await
}

/// Finds one VPC by ID while retaining a soft-deleted row so allocation validation can distinguish
/// a deleted VPC from an identifier that never existed.
///
/// Callers that serialize with deletion must lock the `instance_addresses` table before this read.
pub async fn find_by_id_including_deleted(
    txn: impl DbReader<'_>,
    id: VpcId,
) -> Result<Option<Vpc>, DatabaseError> {
    Ok(find_by_inner(
        txn,
        ObjectColumnFilter::One(IdColumn, &id),
        VpcRowLock::None,
        true,
    )
    .await?
    .pop())
}

/// Returns the private DNS zone of each live VPC in `vpc_ids` that holds one,
/// keyed by VPC id.
pub async fn find_private_dns_zones_by_vpc_ids(
    txn: impl DbReader<'_>,
    vpc_ids: &[VpcId],
) -> Result<HashMap<VpcId, DnsZone>, DatabaseError> {
    let query = format!(
        "SELECT {} FROM dns_zones
         WHERE vpc_id = ANY($1) AND EXISTS (
             SELECT 1 FROM vpcs WHERE vpcs.id = dns_zones.vpc_id AND vpcs.deleted IS NULL)",
        DbDnsZone::db_table_columns()
    );
    let rows = sqlx::query_as::<_, DbDnsZone>(sqlx::AssertSqlSafe(query.as_str()))
        .bind(vpc_ids)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))?;

    let mut zones = HashMap::new();
    for row in rows {
        if let Some(vpc_id) = row.vpc_id {
            zones.insert(vpc_id, DnsZone::try_from(row)?);
        }
    }
    Ok(zones)
}

/// Returns the routing-profile overrides of every live VPC that has them.
pub async fn find_routing_profile_overrides(
    db: impl DbReader<'_>,
) -> DatabaseResult<Vec<(VpcId, VpcRoutingProfileOverrides)>> {
    let query = "SELECT id, routing_profile_overrides FROM vpcs
        WHERE deleted IS NULL AND routing_profile_overrides IS NOT NULL";
    let rows: Vec<(VpcId, sqlx::types::Json<VpcRoutingProfileOverrides>)> = sqlx::query_as(query)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(rows
        .into_iter()
        .map(|(vpc_id, overrides)| (vpc_id, overrides.0))
        .collect())
}

pub async fn find_by_vni(conn: impl DbReader<'_>, vni: i32) -> Result<Vec<Vpc>, DatabaseError> {
    let query = format!(
        "SELECT {} from vpcs WHERE (status->>'vni')::integer = $1 AND DELETED IS NULL",
        Vpc::db_table_columns(),
    );

    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(vni)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

/// Pins the configured admin VPC's requested and active VNI together.
/// Routing-profile transitions preserve creation intent with [`change_routing_profile`].
pub async fn set_vni(value: &Vpc, txn: &mut PgConnection, vni: i32) -> DatabaseResult<Vpc> {
    let query = format!(
        "UPDATE vpcs
            SET vni=$1, status=jsonb_set(status, '{{vni}}', to_jsonb($1::integer), true), updated=NOW()
            WHERE id=$2 AND deleted is null
            RETURNING {}",
        Vpc::db_table_columns(),
    );
    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(vni)
        .bind(value.id)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

/// Changes a VPC's named routing profile and active VNI, advancing its version.
///
/// The caller must hold [`VpcRowLock::Mutation`] on the live VPC, check the
/// observed version, and validate profile access and VNI ownership in this
/// transaction. Only the profile, status VNI, version, and update time change;
/// the creation-time VNI request remains intact. A version mismatch returns
/// [`DatabaseError::ConcurrentModificationError`].
pub async fn change_routing_profile(
    value: &ChangeVpcRoutingProfile,
    txn: &mut PgConnection,
    vni: i32,
) -> DatabaseResult<Vpc> {
    let query = format!(
        "UPDATE vpcs
        SET routing_profile_type = $1,
            status = jsonb_set(status, '{{vni}}', to_jsonb($2::integer), true),
            version = $3, updated = NOW()
        WHERE id = $4 AND version = $5 AND deleted IS NULL
        RETURNING {}",
        Vpc::db_table_columns(),
    );
    let result = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(&value.routing_profile_type)
        .bind(vni)
        .bind(value.if_version_match.increment())
        .bind(value.id)
        .bind(value.if_version_match)
        .fetch_one(txn)
        .await;

    match result {
        Ok(vpc) => Ok(vpc),
        Err(sqlx::Error::RowNotFound) => Err(DatabaseError::ConcurrentModificationError(
            "vpc",
            value.if_version_match.to_string(),
        )),
        Err(error) => Err(DatabaseError::query(&query, error)),
    }
}

/// Serializes configured VPC insertion for one name across startup instances.
/// Recheck the name after taking this transaction-scoped lock. API-created
/// VPCs can still share names and do not participate in this startup-only lock.
pub async fn lock_initial_name(txn: &mut crate::Transaction<'_>, name: &str) -> DatabaseResult<()> {
    let query = "SELECT pg_advisory_xact_lock(hashtextextended('initial-vpc:' || $1, 0))";
    sqlx::query(query)
        .bind(name)
        .execute(&mut **txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

pub async fn find_by_name(txn: impl DbReader<'_>, name: &str) -> Result<Vec<Vpc>, DatabaseError> {
    find_by(txn, ObjectColumnFilter::One(NameColumn, &name)).await
}

/// Finds the VPC attached to `segment_id`, including a soft-deleted VPC while
/// its segment is retained for controller cleanup.
pub async fn find_by_segment(
    txn: impl DbReader<'_>,
    segment_id: NetworkSegmentId,
) -> Result<Option<Vpc>, DatabaseError> {
    let mut query = FilterableQueryBuilder::new(format!(
        "SELECT {} FROM {} INNER JOIN network_segments s ON v.id = s.vpc_id",
        Vpc::db_aliased_columns(),
        Vpc::db_aliased_table(),
    ))
    .filter_relation(
        &ObjectColumnFilter::One(network_segment::IdColumn, &segment_id),
        Some("s"),
    );
    query.push(" LIMIT 1");

    query
        .build_query_as()
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(query.sql(), e))
}

/// Tries to delete a VPC.
///
/// If the VPC existed at the point of deletion, this returns the last known information about the VPC.
/// If the VPC was already deleted, this returns Ok(`None`), even if historical
/// records still reference it.
///
/// Callers that coordinate VPC-attached child mutations must acquire
/// [`VpcRowLock::Mutation`] on this VPC before calling this function.
pub async fn try_delete(txn: &mut PgConnection, id: VpcId) -> Result<Option<Vpc>, DatabaseError> {
    let active_vpc_query = "SELECT EXISTS(SELECT 1 FROM vpcs WHERE id=$1 AND deleted IS NULL)";
    let is_active: bool = sqlx::query_scalar(active_vpc_query)
        .bind(id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(active_vpc_query, e))?;
    if !is_active {
        return Ok(None);
    }

    // Block deletion while any active or soft-deleted prefix row still
    // references this active VPC.
    let vpc_prefix_count_query = "SELECT count(*) FROM network_vpc_prefixes WHERE vpc_id=$1";
    let vpc_prefix_count: i64 = sqlx::query_scalar(vpc_prefix_count_query)
        .bind(id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(vpc_prefix_count_query, e))?;
    if vpc_prefix_count > 0 {
        return Err(DatabaseError::FailedPrecondition(format!(
            "VPC {id} cannot be deleted while {vpc_prefix_count} VPC prefixes still exist or are pending deletion"
        )));
    }

    // No need to check "deleted IS NULL" because there are no "legacy" cases (this field was
    // introduced at the same time as this check: deleted will not be set unless there are no
    // instance_addresses in the first place.)
    let instance_address_count_query = "SELECT count(*) FROM instance_addresses WHERE vpc_id=$1";
    let instance_address_count: i64 = sqlx::query_scalar(instance_address_count_query)
        .bind(id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(instance_address_count_query, e))?;
    if instance_address_count > 0 {
        return Err(DatabaseError::FailedPrecondition(format!(
            "VPC {id} cannot be deleted while {instance_address_count} instance addresses still reference it"
        )));
    }

    let instance_config_reference_count =
        crate::instance::count_vpc_references(&mut *txn, &id).await?;
    if instance_config_reference_count > 0 {
        return Err(DatabaseError::FailedPrecondition(format!(
            "VPC {id} cannot be deleted while {instance_config_reference_count} instance network configurations still reference it"
        )));
    }

    // A soft-deleted VPC never cascades, so its public IPs have to go first.
    let public_ip_count_query = "SELECT count(*) FROM public_ips WHERE vpc_id=$1";
    let public_ip_count: i64 = sqlx::query_scalar(public_ip_count_query)
        .bind(id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(public_ip_count_query, e))?;
    if public_ip_count > 0 {
        return Err(DatabaseError::FailedPrecondition(format!(
            "VPC {id} cannot be deleted while {public_ip_count} public IPs still exist; delete them and retry"
        )));
    }

    let query = format!(
        "UPDATE vpcs SET updated=NOW(), deleted=NOW() WHERE id=$1 AND deleted IS NULL
        RETURNING {}",
        Vpc::db_table_columns(),
    );
    match sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(id)
        .fetch_one(txn)
        .await
    {
        Ok(vpc) => Ok(Some(vpc)),
        Err(sqlx::Error::RowNotFound) => Ok(None),
        Err(e) => Err(DatabaseError::query(&query, e)),
    }
}

pub async fn update(value: &UpdateVpc, txn: &mut PgConnection) -> DatabaseResult<Vpc> {
    // TODO: Should this check for deletion?
    let current_version = match value.if_version_match {
        Some(version) => version,
        None => {
            let vpcs =
                find_by(&mut *txn, ObjectColumnFilter::One(vpc::IdColumn, &value.id)).await?;
            if vpcs.len() != 1 {
                return Err(DatabaseError::FindOneReturnedManyResultsError(
                    value.id.into(),
                ));
            }
            vpcs[0].version
        }
    };
    let next_version = current_version.increment();

    // An omitted override preserves the current definition. A present message
    // replaces it so its unset properties inherit from the named base profile.
    // An omitted power resource group operation preserves the current value.
    // Set replaces it and clear stores NULL.
    // network_virtualization_type cannot be changed currently
    // TODO check number of changed rows
    let query = format!(
        "UPDATE vpcs
            SET name=$1, version=$2, description=$3, network_security_group_id=$4,
                default_nvlink_logical_partition_id=$5,
                labels=$6::json,
                routing_profile_overrides=COALESCE($7::jsonb, routing_profile_overrides),
                power_resource_group=CASE WHEN $8 THEN $9 ELSE power_resource_group END,
                updated=NOW()
            WHERE id=$10 AND version=$11 AND deleted is null
            RETURNING {}",
        Vpc::db_table_columns(),
    );
    let (update_power_resource_group, power_resource_group) =
        match value.power_resource_group.as_ref() {
            Some(PowerResourceGroupUpdate::Set(resource_group)) => {
                (true, Some(resource_group.as_str()))
            }
            Some(PowerResourceGroupUpdate::Clear) => (true, None),
            None => (false, None),
        };
    let query_result = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(&value.metadata.name)
        .bind(next_version)
        .bind(&value.metadata.description)
        .bind(&value.network_security_group_id)
        .bind(value.default_nvlink_logical_partition_id)
        .bind(sqlx::types::Json(&value.metadata.labels))
        .bind(
            value
                .routing_profile_overrides
                .as_ref()
                .map(sqlx::types::Json),
        )
        .bind(update_power_resource_group)
        .bind(power_resource_group)
        .bind(value.id)
        .bind(current_version)
        .fetch_one(txn)
        .await;

    match query_result {
        Ok(r) => Ok(r),
        Err(sqlx::Error::RowNotFound) => {
            // TODO: This can actually happen on both invalid ID and invalid version
            // So maybe this should be `ObjectNotFoundOrModifiedError`
            Err(DatabaseError::ConcurrentModificationError(
                "vpc",
                current_version.to_string(),
            ))
        }
        Err(e) => Err(DatabaseError::query(&query, e)),
    }
}

pub async fn update_virtualization(
    value: &UpdateVpcVirtualization,
    // Note: This is a crate::Transaction, not a PgConnection, because we will be doing table locking,
    // which must happen in a transaction.
    txn: &mut crate::Transaction<'_>,
) -> DatabaseResult<Vpc> {
    let query = format!(
        "UPDATE vpcs
            SET version=$1, network_virtualization_type=$2, updated=NOW()
            WHERE id=$3 AND version=$4 AND deleted is null
            RETURNING {}",
        Vpc::db_table_columns(),
    );

    let current_version = match value.if_version_match {
        Some(version) => version,
        None => {
            let vpcs = find_by(
                txn.as_mut(),
                ObjectColumnFilter::One(vpc::IdColumn, &value.id),
            )
            .await?;
            if vpcs.len() != 1 {
                return Err(DatabaseError::FindOneReturnedManyResultsError(
                    value.id.into(),
                ));
            }
            vpcs[0].version
        }
    };
    let next_version = current_version.increment();

    let query_result = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(next_version)
        .bind(value.network_virtualization_type)
        .bind(value.id)
        .bind(current_version)
        .fetch_one(txn.deref_mut())
        .await;

    let vpc: Vpc = match query_result {
        Ok(r) => Ok(r),
        Err(sqlx::Error::RowNotFound) => {
            // TODO(chet): This can actually happen on both invalid ID and invalid
            // version, so maybe this should be `ObjectNotFoundOrModifiedError`
            // or similar.
            Err(DatabaseError::ConcurrentModificationError(
                "vpc",
                current_version.to_string(),
            ))
        }
        Err(e) => Err(DatabaseError::query(&query, e)),
    }?;

    // Update SVI IP for stretchable segments.
    let network_segments = crate::network_segment::find_by(
        txn.as_mut(),
        ObjectColumnFilter::One(network_segment::VpcColumn, &vpc.id),
        model::network_segment::NetworkSegmentSearchConfig::default(),
    )
    .await?;

    for network_segment in network_segments {
        if !network_segment.status.can_stretch.unwrap_or_default() {
            continue;
        }

        if network_segment.prefixes.is_empty()
            || network_segment
                .prefixes
                .iter()
                .any(|prefix| prefix.svi_ip.is_none())
        {
            // If we can't update SVI IP in any of these segment, we have to fail whole operation.
            crate::network_segment::allocate_svi_ip(&network_segment, txn).await?;
        }
    }

    Ok(vpc)
}

// Increments the VPC version field. This is used when modifying resources that
// are attached to this VPC but are not directly part of the `vpcs` table (e.g.
// VPC prefixes).
pub async fn increment_vpc_version(
    txn: &mut PgConnection,
    id: VpcId,
    expected_version: ConfigVersion,
) -> Result<ConfigVersion, DatabaseError> {
    let next_version = expected_version.increment();

    let update_query = "UPDATE vpcs SET version = $1 WHERE id = $2 AND version = $3 AND deleted IS NULL RETURNING version";
    let updated: Result<(ConfigVersion,), _> = sqlx::query_as(update_query)
        .bind(next_version)
        .bind(id)
        .bind(expected_version)
        .fetch_one(&mut *txn)
        .await;

    match updated {
        Ok((version,)) => Ok(version),
        Err(sqlx::Error::RowNotFound) => Err(DatabaseError::ConcurrentModificationError(
            "vpc",
            expected_version.to_string(),
        )),
        Err(e) => Err(DatabaseError::query(update_query, e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TransactionVending as _;

    #[crate::sqlx_test]
    async fn routing_profile_migration_preserves_rows_and_active_vni_uniqueness(
        pool: sqlx::PgPool,
    ) {
        // The harness applies every migration before this test. Restore the
        // one removed index to exercise the populated predecessor schema.
        sqlx::raw_sql(
            "CREATE UNIQUE INDEX vpcs_unique_active_vni ON vpcs (vni)
                 WHERE deleted IS NULL;
             INSERT INTO vpcs (name, version, vni, status, deleted) VALUES
                 ('explicit', 'V1-T0', 20001, '{\"vni\":20001}', NULL),
                 ('automatic', 'V1-T0', NULL, '{\"vni\":20002}', NULL),
                 ('deleted', 'V1-T0', 20001, '{\"vni\":20001}', NOW());",
        )
        .execute(&pool)
        .await
        .unwrap();
        let snapshot = "SELECT to_jsonb(vpcs) FROM vpcs ORDER BY id";
        let before: Vec<serde_json::Value> =
            sqlx::query_scalar(snapshot).fetch_all(&pool).await.unwrap();

        sqlx::raw_sql(include_str!(
            "../migrations/20260910185712_vpc_vni_creation_intent.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let after: Vec<serde_json::Value> =
            sqlx::query_scalar(snapshot).fetch_all(&pool).await.unwrap();
        assert_eq!(after, before);

        // Once the explicit VPC moves, its original request must not prevent
        // another VPC from using the released VNI.
        sqlx::raw_sql(
            "UPDATE vpcs SET status = '{\"vni\":51000}' WHERE name = 'explicit';
             INSERT INTO vpcs (name, version, vni, status)
                 VALUES ('reused', 'V1-T0', 20001, '{\"vni\":20001}');",
        )
        .execute(&pool)
        .await
        .unwrap();
        let error = sqlx::query(
            "INSERT INTO vpcs (name, version, vni, status)
             VALUES ('duplicate-active', 'V1-T0', 20003, '{\"vni\":51000}')",
        )
        .execute(&pool)
        .await
        .unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().constraint(),
            Some("unique_active_vpc_status_vni")
        );
    }

    /// Repeating deletion preserves its `Ok(None)` contract even if retained
    /// instance JSON still references the historical VPC.
    #[crate::sqlx_test]
    async fn try_delete_ignores_references_to_already_deleted_vpc(pool: sqlx::PgPool) {
        let vpc_id = VpcId::new();
        let machine_id = uuid::Uuid::new_v4();
        let mut txn = pool.txn_begin().await.unwrap();
        sqlx::query(
            "INSERT INTO vpcs (id, name, version, deleted) \
             VALUES ($1, 'already-deleted-vpc', 'V1-T0', NOW())",
        )
        .bind(vpc_id)
        .execute(txn.as_mut())
        .await
        .unwrap();
        sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
            .bind(machine_id)
            .execute(txn.as_mut())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO instances (machine_id, network_config) \
             VALUES ($1, jsonb_build_object( \
                 'interfaces', jsonb_build_array(jsonb_build_object('vpc_id', $2::text))))",
        )
        .bind(machine_id)
        .bind(vpc_id)
        .execute(txn.as_mut())
        .await
        .unwrap();

        assert!(try_delete(txn.as_mut(), vpc_id).await.unwrap().is_none());
        txn.rollback().await.unwrap();
    }

    #[crate::sqlx_test]
    async fn find_private_dns_zones_by_vpc_ids_skips_deleted_vpcs(pool: sqlx::PgPool) {
        // Two live VPCs and a soft-deleted VPC each hold a zone.
        let (live, deleted, unrequested) = (VpcId::new(), VpcId::new(), VpcId::new());
        sqlx::query(
            "INSERT INTO vpcs (id, name, version, deleted) VALUES \
                 ($1, 'live', 'V1-T0', NULL), ($2, 'deleted', 'V1-T0', NOW()), \
                 ($3, 'unrequested', 'V1-T0', NULL)",
        )
        .bind(live)
        .bind(deleted)
        .bind(unrequested)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO dns_zones \
                 (vpc_id, name, primary_ns, contact, serial, minimum, soa_ttl, default_ttl) \
             VALUES \
                 ($1, 'live.example', 'ns.other.test', 'admin.other.test', 7, 30, 900, 60), \
                 ($2, 'deleted.example', 'ns.other.test', 'admin.other.test', 7, 30, 900, 60), \
                 ($3, 'unrequested.example', 'ns.other.test', 'admin.other.test', 7, 30, 900, 60)",
        )
        .bind(live)
        .bind(deleted)
        .bind(unrequested)
        .execute(&pool)
        .await
        .unwrap();

        let zones = find_private_dns_zones_by_vpc_ids(&pool, &[live, deleted])
            .await
            .unwrap();

        // Only the requested live VPC's zone is returned, with each column in its field.
        assert_eq!(zones.keys().collect::<Vec<_>>(), [&live]);
        let zone = &zones[&live];
        assert_eq!(zone.name.as_str(), "live.example.");
        assert_eq!(zone.vpc_id, Some(live));
        assert_eq!(
            zone.soa.to_string(),
            "ns.other.test. admin.other.test. 7 3600 3600 604800 30"
        );
        assert_eq!(zone.soa.ttl.0, 900);
        assert_eq!(zone.default_ttl.map(|ttl| ttl.as_secs()), Some(60));
    }
}
