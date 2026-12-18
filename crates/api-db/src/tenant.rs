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

use config_version::ConfigVersion;
use model::metadata::Metadata;
use model::nic_firmware::NicFirmwareProfileId;
use model::tenant::{
    Tenant, TenantNicFirmwareConfig, TenantOrganizationId, TenantPublicKeyValidationRequest,
};
use sqlx::PgConnection;

use super::ObjectFilter;
use crate::db_read::{AsDbReader, DbReader};
use crate::{DatabaseError, DatabaseResult};

type OrganizationID = String;

#[cfg(test)]
mod nic_firmware_tests;

pub async fn create_and_persist(
    organization_id: String,
    metadata: Metadata,
    routing_profile_type: Option<String>,
    txn: &mut PgConnection,
) -> Result<Tenant, DatabaseError> {
    let version = ConfigVersion::initial();
    let query = "INSERT INTO tenants (organization_id, organization_name, version, routing_profile_type) VALUES ($1, $2, $3, $4)
        RETURNING organization_id, organization_name, version, routing_profile_type";

    sqlx::query_as(query)
        .bind(&organization_id)
        .bind(metadata.name)
        .bind(version)
        .bind(routing_profile_type)
        .fetch_one(txn)
        .await
        .map_err(|error| match error {
            sqlx::Error::Database(db_error) if db_error.is_unique_violation() => {
                DatabaseError::AlreadyFoundError {
                    kind: "Tenant",
                    id: organization_id,
                }
            }
            error => DatabaseError::query(query, error),
        })
}

pub async fn find<S: AsRef<str>>(
    organization_id: S,
    for_update: bool,
    txn: &mut PgConnection,
) -> Result<Option<Tenant>, DatabaseError> {
    const FIND_TENANT: &str =
        "SELECT organization_id, organization_name, version, routing_profile_type
         FROM tenants WHERE organization_id = $1";
    let sql = if for_update {
        const_format::concatcp!(FIND_TENANT, " FOR UPDATE ")
    } else {
        FIND_TENANT
    };

    sqlx::query_as(sql)
        .bind(organization_id.as_ref())
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(sql, error))
}

/// `find_nic_firmware_config` reads the selection and shared tenant version
/// without locking the row. A missing tenant returns `None`.
pub async fn find_nic_firmware_config(
    db: impl DbReader<'_>,
    organization_id: &TenantOrganizationId,
) -> DatabaseResult<Option<TenantNicFirmwareConfig>> {
    let query = "SELECT organization_id, nic_firmware_profile_id, version
        FROM tenants WHERE organization_id = $1";
    sqlx::query_as(query)
        .bind(organization_id)
        .fetch_optional(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// `set_nic_firmware_config` sets or clears a selection on an existing tenant.
/// Every successful write increments the shared tenant version, including a
/// repeated selection or a clear when no profile is selected.
///
/// A selected profile's existence is checked before the tenant and its token.
/// Missing profiles or tenants return `NotFoundError`; stale tokens return
/// `ConcurrentModificationError`. No tenant hardware is bound here.
///
/// The connection must belong to an open `READ COMMITTED` transaction held
/// through commit. The locking reads recheck committed row state after waiting,
/// so a completed profile deletion returns `NotFoundError` and a tenant update
/// is compared against its new token. Autocommit does not retain these locks.
pub async fn set_nic_firmware_config(
    txn: &mut PgConnection,
    organization_id: &TenantOrganizationId,
    profile_id: Option<&NicFirmwareProfileId>,
    expected_version: ConfigVersion,
) -> DatabaseResult<TenantNicFirmwareConfig> {
    if let Some(profile_id) = profile_id {
        // Check the profile before the tenant token and retain it through commit.
        // If a concurrent deletion commits first, report NotFoundError here.
        let query = "SELECT id FROM nic_firmware_profiles WHERE id = $1 FOR SHARE";
        sqlx::query_scalar::<_, NicFirmwareProfileId>(query)
            .bind(profile_id)
            .fetch_optional(&mut *txn)
            .await
            .map_err(|error| DatabaseError::query(query, error))?
            .ok_or_else(|| DatabaseError::NotFoundError {
                kind: "NIC firmware profile",
                id: profile_id.to_string(),
            })?;
    }

    let query = "SELECT version FROM tenants WHERE organization_id = $1 FOR UPDATE";
    let version: ConfigVersion = sqlx::query_scalar(query)
        .bind(organization_id)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "tenant",
            id: organization_id.to_string(),
        })?;
    if version != expected_version {
        return Err(DatabaseError::ConcurrentModificationError(
            "tenant",
            expected_version.to_string(),
        ));
    }

    let query = "UPDATE tenants SET nic_firmware_profile_id = $1, version = $2
        WHERE organization_id = $3
        RETURNING organization_id, nic_firmware_profile_id, version";
    sqlx::query_as(query)
        .bind(profile_id)
        .bind(expected_version.increment())
        .bind(organization_id)
        .fetch_one(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Expects locking/coordination and the check for organization_id's
/// existence to be handled by the caller.
pub async fn update(
    organization_id: String,
    metadata: Metadata,
    expected_version: ConfigVersion,
    routing_profile_type: Option<String>,
    txn: &mut PgConnection,
) -> DatabaseResult<Tenant> {
    let next_version = expected_version.increment();

    let query = "UPDATE tenants
            SET
                version=$1,
                organization_name=$2,
                routing_profile_type=$3
            WHERE
                organization_id=$4
                AND
                version=$5
            RETURNING organization_id, organization_name, version, routing_profile_type";

    sqlx::query_as(query)
        .bind(next_version)
        .bind(metadata.name)
        .bind(routing_profile_type)
        .bind(organization_id)
        .bind(expected_version)
        .fetch_one(txn)
        .await
        .map_err(|err| match err {
            sqlx::Error::RowNotFound => {
                DatabaseError::ConcurrentModificationError("tenant", expected_version.to_string())
            }
            error => DatabaseError::query(query, error),
        })
}

/// Increments the tenant version. Used when identity config or token delegation changes.
/// Caller must hold a transaction. Returns error if tenant not found.
pub async fn increment_version<S: AsRef<str>>(
    organization_id: S,
    txn: &mut PgConnection,
) -> DatabaseResult<()> {
    let tenant = find(organization_id.as_ref(), true, txn)
        .await?
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "Tenant",
            id: organization_id.as_ref().to_string(),
        })?;
    let next_version = tenant.version.increment();
    let query = "UPDATE tenants SET version=$1 WHERE organization_id=$2 AND version=$3";
    let result = sqlx::query(query)
        .bind(next_version)
        .bind(organization_id.as_ref())
        .bind(tenant.version)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    if result.rows_affected() == 0 {
        return Err(DatabaseError::ConcurrentModificationError(
            "tenant",
            tenant.version.to_string(),
        ));
    }
    Ok(())
}

pub async fn find_tenant_organization_ids(
    txn: impl DbReader<'_>,
    search_config: model::tenant::TenantSearchFilter,
) -> Result<Vec<OrganizationID>, DatabaseError> {
    let mut qb = sqlx::QueryBuilder::new("SELECT organization_id FROM tenants");

    if let Some(tenant_org_name) = &search_config.tenant_organization_name {
        qb.push(" WHERE organization_name = ");
        qb.push_bind(tenant_org_name);
    }

    let tenant_organization_ids: Vec<OrganizationID> = qb
        .build_query_as::<(String,)>()
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("find_tenant_organization_ids", e))?
        .into_iter()
        .map(|row| row.0)
        .collect();

    Ok(tenant_organization_ids)
}

/// Validate a key against the instance's selected keysets within its tenant.
///
/// A missing instance returns `NotFoundError`; an unmatched key returns
/// `TenantError::PublickeyValidationFailed`. Database errors propagate.
/// `request.public_key` is the stored key blob, not a full SSH public-key line.
///
/// Both queries borrow the supplied [`AsDbReader`]; no transaction is started
/// here. A shared snapshot depends on the caller's handle and isolation level.
pub async fn validate_public_key<DB: AsDbReader>(
    request: &TenantPublicKeyValidationRequest,
    conn: &mut DB,
) -> Result<(), DatabaseError> {
    let instance = crate::instance::find_by_id(conn.as_db_reader(), request.instance_id)
        .await?
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "instance",
            id: request.instance_id.to_string(),
        })?;

    let keysets = crate::tenant_keyset::find(
        Some(&instance.config.tenant.tenant_organization_id),
        ObjectFilter::List(&instance.config.tenant.tenant_keyset_ids),
        true,
        conn.as_db_reader(),
    )
    .await?;

    request.validate_key(keysets).map_err(DatabaseError::from)
}

pub async fn load_by_organization_ids(
    conn: impl DbReader<'_>,
    organization_ids: &[String],
) -> Result<Vec<Tenant>, DatabaseError> {
    let query = "SELECT organization_id, organization_name, version, routing_profile_type
        from tenants WHERE organization_id = ANY($1)";
    sqlx::query_as(query)
        .bind(organization_ids)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

#[cfg(test)]
mod tests {

    use sqlx::Connection;

    use super::*;
    use crate::TransactionVending as _;

    #[crate::sqlx_test]
    async fn tenant_queries_survive_added_columns(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut api_connection = pool.acquire().await?;
        exercise_tenant_queries(&mut api_connection).await?;
        assert!(api_connection.cached_statements_size() > 0);

        // Keep the API connection and its prepared statements while another
        // connection applies the schema change, just as a migration would.
        let mut migration = pool.txn_begin().await?;
        sqlx::raw_sql(
            "SET LOCAL lock_timeout = '5s';
             ALTER TABLE tenants ADD COLUMN test_added_column text;",
        )
        .execute(&mut *migration)
        .await?;
        migration.commit().await?;

        exercise_tenant_queries(&mut api_connection).await?;
        Ok(())
    }

    async fn exercise_tenant_queries(
        connection: &mut PgConnection,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = crate::Transaction::begin_inner(&mut *connection).await?;
        let metadata = Metadata {
            name: "projection tenant".to_string(),
            ..Default::default()
        };
        let tenant = create_and_persist(
            "projection-tenant".to_string(),
            metadata.clone(),
            Some("external".to_string()),
            &mut txn,
        )
        .await?;
        assert_eq!(tenant.organization_id.as_str(), "projection-tenant");
        assert_eq!(tenant.metadata, metadata);
        assert_eq!(tenant.routing_profile_type.as_deref(), Some("external"));
        assert_eq!(tenant.version.version_nr(), 1);

        let metadata = Metadata {
            name: "renamed tenant".to_string(),
            ..Default::default()
        };
        let updated = update(
            tenant.organization_id.to_string(),
            metadata.clone(),
            tenant.version,
            Some("internal".to_string()),
            &mut txn,
        )
        .await?;
        assert_eq!(updated.organization_id, tenant.organization_id);
        assert_eq!(updated.metadata, metadata);
        assert_eq!(updated.routing_profile_type.as_deref(), Some("internal"));
        assert_eq!(updated.version.version_nr(), 2);
        assert_eq!(
            find(updated.organization_id.as_str(), true, &mut txn).await?,
            Some(updated.clone())
        );
        assert_eq!(
            load_by_organization_ids(&mut txn, &[updated.organization_id.to_string()]).await?,
            vec![updated]
        );

        // Roll back the fixture so both passes decode an inserted row.
        // The connection retains its prepared statements after the rollback.
        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn find_locks_the_tenant_only_when_requested(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut seed = pool.txn_begin().await?;
        let tenant =
            create_and_persist("lookup".into(), Metadata::default(), None, &mut seed).await?;
        seed.commit().await?;

        let id = tenant.organization_id.as_str();
        for for_update in [false, true] {
            let mut txn = pool.txn_begin().await?;
            assert_eq!(
                find(id, for_update, &mut txn).await?.as_ref(),
                Some(&tenant)
            );
            let available: Option<String> = sqlx::query_scalar(
                "SELECT organization_id FROM tenants WHERE organization_id = $1 FOR KEY SHARE SKIP LOCKED",
            )
            .bind(id)
            .fetch_optional(&pool)
            .await?;
            assert_eq!(
                available.as_deref(),
                (!for_update).then_some(id),
                "for_update={for_update}"
            );
            txn.rollback().await?;
        }
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_null_organization_name(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        let result = sqlx::query(
            r#"
            INSERT INTO tenants (organization_id, version, organization_name)
            VALUES
            ('zqrrhxea4ktv', 'V1-T1733777281821769', NULL)
            "#,
        )
        .execute(txn.as_mut())
        .await;
        let Err(sqlx::Error::Database(e)) = result else {
            panic!("Inserting a NULL should have failed");
        };
        assert!(matches!(e.kind(), sqlx::error::ErrorKind::NotNullViolation));
    }
}
