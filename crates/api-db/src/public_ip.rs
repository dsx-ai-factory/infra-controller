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

//! Database operations for tenant public IP reservations.
//!
//! Explicit result columns keep this table's queries working across column
//! additions, matching the convention used by the other network tables.

use carbide_uuid::instance::InstanceId;
use carbide_uuid::public_ip::PublicIpId;
use carbide_uuid::vpc::VpcId;
use config_version::ConfigVersion;
use model::public_ip::{NewPublicIp, PublicIp, PublicIpSearchFilter, PublicIpState};
use sqlx::{PgConnection, QueryBuilder};

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

const ADDRESS_UNIQUE: &str = "public_ips_address_unique";
const TARGET_UNIQUE: &str = "public_ips_target_private_address_unique";

pub async fn create(value: NewPublicIp, txn: &mut PgConnection) -> DatabaseResult<PublicIp> {
    value.validate()?;

    let version = ConfigVersion::initial();
    let query = r#"
        INSERT INTO public_ips (
            id,
            vpc_id,
            address,
            target_instance_id,
            target_private_address,
            state,
            name,
            description,
            labels,
            version
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9::jsonb, $10)
        RETURNING id, vpc_id, address, target_instance_id, target_private_address, state,
            name, description, labels, version, created_at, updated_at
    "#;

    sqlx::query_as(query)
        .bind(value.id)
        .bind(value.config.vpc_id)
        .bind(value.config.address)
        .bind(value.config.target.map(|target| target.instance_id))
        .bind(value.config.target.map(|target| target.private_address))
        .bind(PublicIpState::Pending)
        .bind(&value.metadata.name)
        .bind(&value.metadata.description)
        .bind(sqlx::types::Json(&value.metadata.labels))
        .bind(version)
        .fetch_one(txn)
        .await
        .map_err(|error| {
            let constraint = match &error {
                sqlx::Error::Database(database_error) => database_error.constraint(),
                _ => None,
            };
            match constraint {
                Some(ADDRESS_UNIQUE) => DatabaseError::AlreadyFoundError {
                    kind: "public IP",
                    id: value.config.address.to_string(),
                },
                Some(TARGET_UNIQUE) => DatabaseError::AlreadyFoundError {
                    kind: "public IP for private address",
                    id: value
                        .config
                        .target
                        .map(|target| target.private_address.to_string())
                        .unwrap_or_default(),
                },
                _ => DatabaseError::query(query, error),
            }
        })
}

pub async fn find_ids(
    db: impl DbReader<'_>,
    filter: PublicIpSearchFilter,
) -> DatabaseResult<Vec<PublicIpId>> {
    let PublicIpSearchFilter {
        vpc_id,
        target_instance_id,
        state,
    } = filter;

    let mut query = QueryBuilder::new("SELECT id FROM public_ips WHERE true");
    if let Some(vpc_id) = vpc_id {
        query.push(" AND vpc_id = ");
        query.push_bind(vpc_id);
    }
    if let Some(target_instance_id) = target_instance_id {
        query.push(" AND target_instance_id = ");
        query.push_bind(target_instance_id);
    }
    if let Some(state) = state {
        query.push(" AND state = ");
        query.push_bind(state);
    }
    query.push(" ORDER BY id");

    query
        .build_query_as()
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query.sql(), error))
}

pub async fn find_by_ids(
    db: impl DbReader<'_>,
    public_ip_ids: &[PublicIpId],
) -> DatabaseResult<Vec<PublicIp>> {
    let query = "SELECT id, vpc_id, address, target_instance_id, target_private_address, state,
        name, description, labels, version, created_at, updated_at
        FROM public_ips WHERE id = ANY($1) ORDER BY id";
    sqlx::query_as(query)
        .bind(public_ip_ids)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Returns the public IPs of the VPC attached to the instance, ordered by
/// public address so a DPU gets them in a stable order.
pub async fn find_by_target_instance(
    db: impl DbReader<'_>,
    vpc_id: VpcId,
    instance_id: InstanceId,
) -> DatabaseResult<Vec<PublicIp>> {
    let query = "SELECT id, vpc_id, address, target_instance_id, target_private_address, state,
        name, description, labels, version, created_at, updated_at
        FROM public_ips WHERE vpc_id = $1 AND target_instance_id = $2 ORDER BY address";
    sqlx::query_as(query)
        .bind(vpc_id)
        .bind(instance_id)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

pub async fn find_by_id_for_update(
    txn: &mut PgConnection,
    public_ip_id: PublicIpId,
) -> DatabaseResult<Option<PublicIp>> {
    let query = "SELECT id, vpc_id, address, target_instance_id, target_private_address, state,
        name, description, labels, version, created_at, updated_at
        FROM public_ips WHERE id = $1 FOR UPDATE";
    sqlx::query_as(query)
        .bind(public_ip_id)
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

pub async fn delete(
    txn: &mut PgConnection,
    public_ip_id: PublicIpId,
) -> DatabaseResult<Option<PublicIpId>> {
    let query = "DELETE FROM public_ips WHERE id = $1 RETURNING id";
    sqlx::query_scalar(query)
        .bind(public_ip_id)
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

#[cfg(test)]
mod tests {
    use carbide_uuid::instance::InstanceId;
    use carbide_uuid::public_ip::PublicIpId;
    use carbide_uuid::vpc::VpcId;
    use model::metadata::Metadata;
    use model::public_ip::{
        NewPublicIp, PublicIpConfig, PublicIpSearchFilter, PublicIpState, PublicIpTarget,
    };

    use super::*;

    /// Inserts a minimal VPC so a PublicIp has a valid owner. Only id, name and
    /// version are non-defaulted NOT NULL columns.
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

    fn new_public_ip(vpc_id: VpcId, address: &str) -> NewPublicIp {
        NewPublicIp {
            id: PublicIpId::new(),
            config: PublicIpConfig {
                vpc_id,
                address: address.parse().unwrap(),
                target: None,
            },
            metadata: Metadata {
                name: "test-public-ip".to_string(),
                ..Metadata::default()
            },
        }
    }

    #[crate::sqlx_test]
    async fn create_find_and_delete_round_trip(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let vpc_id = insert_vpc(&pool, "vpc-a").await;

        let value = new_public_ip(vpc_id, "203.0.113.10/32");
        let id = value.id;

        let mut txn = crate::Transaction::begin(&pool).await?;
        let created = create(value, txn.as_pgconn()).await?;
        txn.commit().await?;
        assert_eq!(created.id, id);
        assert_eq!(created.status.state, PublicIpState::Pending);
        assert_eq!(created.config.vpc_id, vpc_id);

        let ids = find_ids(
            &pool,
            PublicIpSearchFilter {
                vpc_id: Some(vpc_id),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(ids, vec![id]);

        let found = find_by_ids(&pool, &[id]).await?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].config.address.to_string(), "203.0.113.10/32");

        // The same public address cannot be reserved twice.
        let duplicate = new_public_ip(vpc_id, "203.0.113.10/32");
        let mut txn = crate::Transaction::begin(&pool).await?;
        let error = create(duplicate, txn.as_pgconn()).await.unwrap_err();
        assert!(matches!(error, DatabaseError::AlreadyFoundError { .. }));
        drop(txn);

        let mut txn = crate::Transaction::begin(&pool).await?;
        let deleted = delete(txn.as_pgconn(), id).await?;
        txn.commit().await?;
        assert_eq!(deleted, Some(id));

        let ids = find_ids(&pool, PublicIpSearchFilter::default()).await?;
        assert!(ids.is_empty());

        Ok(())
    }

    #[crate::sqlx_test]
    async fn a_private_address_gets_at_most_one_public_ip(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let vpc_id = insert_vpc(&pool, "vpc-a").await;
        let target = PublicIpTarget {
            instance_id: InstanceId::new(),
            private_address: "10.0.1.5".parse()?,
        };

        let mut first = new_public_ip(vpc_id, "203.0.113.10/32");
        first.config.target = Some(target);
        let mut txn = crate::Transaction::begin(&pool).await?;
        let created = create(first, txn.as_pgconn()).await?;
        txn.commit().await?;
        assert_eq!(created.config.target, Some(target));

        let found = find_ids(
            &pool,
            PublicIpSearchFilter {
                target_instance_id: Some(target.instance_id),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(found, vec![created.id]);

        let mut second = new_public_ip(vpc_id, "203.0.113.11/32");
        second.config.target = Some(target);
        let mut txn = crate::Transaction::begin(&pool).await?;
        let error = create(second, txn.as_pgconn()).await.unwrap_err();
        assert!(matches!(error, DatabaseError::AlreadyFoundError { .. }));

        Ok(())
    }

    #[crate::sqlx_test]
    async fn find_by_target_instance_is_scoped_to_the_vpc_and_ordered_by_address(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let vpc_a = insert_vpc(&pool, "vpc-a").await;
        let vpc_b = insert_vpc(&pool, "vpc-b").await;
        let instance_id = InstanceId::new();

        let mut txn = crate::Transaction::begin(&pool).await?;
        for (vpc_id, address, target_instance, private_address) in [
            (vpc_a, "203.0.113.12/32", Some(instance_id), "10.0.1.6"),
            (vpc_a, "203.0.113.11/32", Some(instance_id), "10.0.1.5"),
            (vpc_b, "203.0.113.13/32", Some(instance_id), "10.0.2.5"),
            (
                vpc_a,
                "203.0.113.14/32",
                Some(InstanceId::new()),
                "10.0.1.7",
            ),
            (vpc_a, "203.0.113.15/32", None, "10.0.1.8"),
        ] {
            let mut value = new_public_ip(vpc_id, address);
            value.config.target = target_instance.map(|instance_id| PublicIpTarget {
                instance_id,
                private_address: private_address.parse().unwrap(),
            });
            create(value, txn.as_pgconn()).await?;
        }

        let found = find_by_target_instance(txn.as_pgconn(), vpc_a, instance_id).await?;
        assert_eq!(
            found
                .iter()
                .map(|public_ip| public_ip.config.address.to_string())
                .collect::<Vec<_>>(),
            vec!["203.0.113.11/32", "203.0.113.12/32"]
        );

        Ok(())
    }
}
