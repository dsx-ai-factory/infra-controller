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

//! Database operations for public IPs.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};

use carbide_uuid::instance::InstanceId;
use carbide_uuid::public_ip::PublicIpId;
use carbide_uuid::vpc::VpcId;
use chrono::{DateTime, Utc};
use config_version::ConfigVersion;
use ipnetwork::{IpNetwork, Ipv4Network};
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::public_ip::{NewPublicIp, PublicIp, PublicIpSearchFilter, PublicIpState};
use sqlx::{PgConnection, QueryBuilder};

use crate::db_read::DbReader;
use crate::{ConditionalWrite, ControllerStateNotCurrent, DatabaseError, DatabaseResult};

const ADDRESS_UNIQUE: &str = "public_ips_address_key";
const TARGET_UNIQUE: &str = "public_ips_vpc_target_key";

pub async fn create(value: NewPublicIp, txn: &mut PgConnection) -> DatabaseResult<PublicIp> {
    value.validate()?;

    let version = ConfigVersion::initial();
    let query = r#"
        INSERT INTO public_ips (
            id,
            vpc_id,
            address,
            target_instance_id,
            release_with_instance,
            state,
            name,
            description,
            labels,
            version
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9::jsonb, $10)
        RETURNING id, vpc_id, address, target_instance_id, release_with_instance, state,
            controller_state_version, controller_state_outcome, deleted, name, description,
            labels, version, created_at, updated_at
    "#;

    sqlx::query_as(query)
        .bind(value.id)
        .bind(value.config.vpc_id)
        .bind(value.config.address)
        .bind(value.config.target_instance_id)
        .bind(value.config.release_with_instance)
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
            match (constraint, value.config.target_instance_id) {
                (Some(ADDRESS_UNIQUE), _) => DatabaseError::AlreadyFoundError {
                    kind: "public IP",
                    id: value.config.address.to_string(),
                },
                (Some(TARGET_UNIQUE), Some(instance_id)) => {
                    DatabaseError::FailedPrecondition(format!(
                        "another public IP in VPC {} already targets instance {instance_id}",
                        value.config.vpc_id
                    ))
                }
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
    // A deleted public IP reads deleting from its delete request, before the controller moves
    // it there.
    match state {
        Some(PublicIpState::Deleting) => {
            query.push(" AND deleted IS NOT NULL");
        }
        Some(state) => {
            query.push(" AND deleted IS NULL AND state = ");
            query.push_bind(state);
        }
        None => {}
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
    let query = "SELECT id, vpc_id, address, target_instance_id, release_with_instance, state,
        controller_state_version, controller_state_outcome, deleted, name, description, labels,
        version, created_at, updated_at
        FROM public_ips WHERE id = ANY($1) ORDER BY id";
    sqlx::query_as(query)
        .bind(public_ip_ids)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

pub async fn find_by_id_for_update(
    txn: &mut PgConnection,
    public_ip_id: PublicIpId,
) -> DatabaseResult<Option<PublicIp>> {
    let query = "SELECT id, vpc_id, address, target_instance_id, release_with_instance, state,
        controller_state_version, controller_state_outcome, deleted, name, description, labels,
        version, created_at, updated_at
        FROM public_ips WHERE id = $1 FOR UPDATE";
    sqlx::query_as(query)
        .bind(public_ip_id)
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Records the delete request. The row stays until every DPU that rendered the public IP dropped
/// it, and the controller removes it.
pub async fn mark_deleted(txn: &mut PgConnection, public_ip_id: PublicIpId) -> DatabaseResult<()> {
    let query = "UPDATE public_ips SET deleted = now(), updated_at = now()
        WHERE id = $1 AND deleted IS NULL";
    sqlx::query(query)
        .bind(public_ip_id)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Whether the VPC has a public IP that is not deleted.
pub async fn vpc_has_public_ips(txn: &mut PgConnection, vpc_id: VpcId) -> DatabaseResult<bool> {
    let query = "SELECT EXISTS (SELECT 1 FROM public_ips WHERE vpc_id = $1 AND deleted IS NULL)";
    sqlx::query_scalar(query)
        .bind(vpc_id)
        .fetch_one(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// The public IPs, deleted or not, with one of the addresses in its VPC. Looked up through the
/// VPC, since the address index covers only public IPs that are not deleted.
pub async fn find_ids_by_vpc_addresses(
    db: impl DbReader<'_>,
    addresses: &[(IpNetwork, VpcId)],
) -> DatabaseResult<Vec<PublicIpId>> {
    if addresses.is_empty() {
        return Ok(Vec::new());
    }
    let (ips, vpcs): (Vec<IpNetwork>, Vec<VpcId>) = addresses.iter().copied().unzip();
    let query = "SELECT DISTINCT p.id FROM public_ips p
        JOIN UNNEST($1::inet[], $2::uuid[]) AS held(address, vpc_id)
            ON p.vpc_id = held.vpc_id AND p.address = held.address
        ORDER BY p.id";
    sqlx::query_scalar(query)
        .bind(ips)
        .bind(vpcs)
        .fetch_all(db)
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

/// Every public IP, for the controller's periodic pass.
pub async fn find_all_ids(db: impl DbReader<'_>) -> DatabaseResult<Vec<PublicIpId>> {
    let query = "SELECT id FROM public_ips ORDER BY id";
    sqlx::query_scalar(query)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Moves the public IP to `state` if its controller state is still at `expected`.
pub async fn try_update_state(
    txn: &mut PgConnection,
    public_ip_id: PublicIpId,
    expected: ConfigVersion,
    new: ConfigVersion,
    state: PublicIpState,
) -> DatabaseResult<ConditionalWrite<(), ControllerStateNotCurrent>> {
    let query = "UPDATE public_ips
        SET state = $3, controller_state_version = $4, updated_at = now()
        WHERE id = $1 AND controller_state_version = $2 RETURNING id";
    let updated: Option<PublicIpId> = sqlx::query_scalar(query)
        .bind(public_ip_id)
        .bind(expected)
        .bind(state)
        .bind(new)
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(match updated {
        Some(_) => ConditionalWrite::Applied(()),
        None => ConditionalWrite::NotApplied(ControllerStateNotCurrent),
    })
}

/// Stores the outcome of the controller's last pass, which the status message comes from.
pub async fn update_controller_state_outcome(
    txn: &mut PgConnection,
    public_ip_id: PublicIpId,
    outcome: PersistentStateHandlerOutcome,
) -> DatabaseResult<()> {
    let query = "UPDATE public_ips SET controller_state_outcome = $2 WHERE id = $1";
    sqlx::query(query)
        .bind(public_ip_id)
        .bind(sqlx::types::Json(outcome))
        .execute(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// Serializes address allocation from the site's public IP pool until the transaction ends.
pub async fn lock(txn: &mut PgConnection) -> DatabaseResult<()> {
    let query = "SELECT pg_advisory_xact_lock(hashtextextended('public_ip_pool', 0))";
    sqlx::query(query)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Returns the lowest address of `pool` that no public IP holds and no hold keeps, leaving out
/// the pool's first and last address. A hold keeps its address while a DPU is on it or until
/// `reuse_cutoff`. Call it under [`lock`], in the transaction that stores the public IP.
pub async fn lowest_free_address(
    txn: &mut PgConnection,
    pool: Ipv4Network,
    reuse_cutoff: DateTime<Utc>,
) -> DatabaseResult<Option<Ipv4Addr>> {
    let query = "SELECT address FROM public_ips";
    let mut used: HashSet<IpAddr> = sqlx::query_scalar::<_, IpNetwork>(query)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?
        .into_iter()
        .map(|address| address.ip())
        .collect();
    used.extend(crate::public_address_hold::active_addresses(txn, reuse_cutoff).await?);
    let edges = if pool.prefix() < 31 {
        vec![pool.network(), pool.broadcast()]
    } else {
        Vec::new()
    };
    Ok(pool
        .iter()
        .find(|address| !edges.contains(address) && !used.contains(&IpAddr::V4(*address))))
}

/// Deletes the public IPs that are released with `instance_id` and puts their addresses on hold,
/// as a delete of each would. Public IPs that only target it stay reserved. Call it under
/// [`crate::tray_internet_link::lock`], before the instance's links are released.
pub async fn release_for_instance(
    txn: &mut PgConnection,
    instance_id: InstanceId,
) -> DatabaseResult<Vec<PublicIpId>> {
    lock(&mut *txn).await?;
    let query = "UPDATE public_ips SET deleted = now(), updated_at = now()
        WHERE target_instance_id = $1 AND release_with_instance AND deleted IS NULL
        RETURNING id, vpc_id, address";
    let released: Vec<(PublicIpId, VpcId, IpNetwork)> = sqlx::query_as(query)
        .bind(instance_id)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    let mut ids = Vec::with_capacity(released.len());
    for (id, vpc_id, address) in released {
        crate::public_address_hold::hold(&mut *txn, address, vpc_id, Some(instance_id)).await?;
        ids.push(id);
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use carbide_uuid::instance::InstanceId;
    use carbide_uuid::public_ip::PublicIpId;
    use carbide_uuid::vpc::VpcId;
    use model::metadata::Metadata;
    use model::public_ip::{NewPublicIp, PublicIpConfig, PublicIpSearchFilter, PublicIpState};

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
                target_instance_id: None,
                release_with_instance: false,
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
    async fn a_release_with_an_instance_keeps_public_ips_that_only_target_it(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let vpc_id = insert_vpc(&pool, "vpc-a").await;
        let second_vpc_id = insert_vpc(&pool, "vpc-b").await;
        let instance_id = InstanceId::new();

        let mut released = new_public_ip(vpc_id, "203.0.113.10/32");
        released.config.target_instance_id = Some(instance_id);
        released.config.release_with_instance = true;
        let mut kept = new_public_ip(second_vpc_id, "203.0.113.11/32");
        kept.config.target_instance_id = Some(instance_id);
        let mut other = new_public_ip(vpc_id, "203.0.113.12/32");
        other.config.target_instance_id = Some(InstanceId::new());
        other.config.release_with_instance = true;
        let (released_id, kept_id, other_id) = (released.id, kept.id, other.id);

        let mut txn = crate::Transaction::begin(&pool).await?;
        for value in [released, kept, other] {
            create(value, txn.as_pgconn()).await?;
        }
        assert_eq!(
            release_for_instance(txn.as_pgconn(), instance_id).await?,
            vec![released_id]
        );
        txn.commit().await?;

        let deleting = PublicIpSearchFilter {
            state: Some(PublicIpState::Deleting),
            ..Default::default()
        };
        assert_eq!(find_ids(&pool, deleting).await?, vec![released_id]);
        let pending: HashSet<PublicIpId> = find_ids(
            &pool,
            PublicIpSearchFilter {
                state: Some(PublicIpState::Pending),
                ..Default::default()
            },
        )
        .await?
        .into_iter()
        .collect();
        assert_eq!(pending, HashSet::from([kept_id, other_id]));

        // The released address is on hold, away from other VPCs.
        let mut txn = crate::Transaction::begin(&pool).await?;
        assert!(
            crate::public_address_hold::keeps_from(
                txn.as_pgconn(),
                "203.0.113.10/32".parse()?,
                second_vpc_id,
                Utc::now() - chrono::Duration::minutes(5),
            )
            .await?
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn the_pool_gives_its_lowest_free_address_and_never_its_edges(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let vpc_id = insert_vpc(&pool, "vpc-a").await;
        let site_pool: Ipv4Network = "203.0.113.16/30".parse()?;
        let cutoff = Utc::now() - chrono::Duration::minutes(5);

        let mut txn = crate::Transaction::begin(&pool).await?;
        lock(txn.as_pgconn()).await?;
        assert_eq!(
            lowest_free_address(txn.as_pgconn(), site_pool, cutoff).await?,
            Some("203.0.113.17".parse()?)
        );
        create(new_public_ip(vpc_id, "203.0.113.17/32"), txn.as_pgconn()).await?;
        assert_eq!(
            lowest_free_address(txn.as_pgconn(), site_pool, cutoff).await?,
            Some("203.0.113.18".parse()?)
        );
        create(new_public_ip(vpc_id, "203.0.113.18/32"), txn.as_pgconn()).await?;
        assert_eq!(
            lowest_free_address(txn.as_pgconn(), site_pool, cutoff).await?,
            None
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn the_pool_skips_an_address_on_hold_until_the_hold_ends(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let vpc_id = insert_vpc(&pool, "vpc-a").await;
        let site_pool: Ipv4Network = "203.0.113.16/30".parse()?;
        let address: IpNetwork = "203.0.113.17/32".parse()?;

        let mut txn = crate::Transaction::begin(&pool).await?;
        lock(txn.as_pgconn()).await?;
        crate::public_address_hold::hold(txn.as_pgconn(), address, vpc_id, None).await?;
        let released_a_moment_ago = Utc::now() - chrono::Duration::minutes(5);
        assert_eq!(
            lowest_free_address(txn.as_pgconn(), site_pool, released_a_moment_ago).await?,
            Some("203.0.113.18".parse()?)
        );
        // No DPU is on the hold, so it ends with the reuse delay.
        let delay_passed = Utc::now() + chrono::Duration::minutes(5);
        assert_eq!(
            lowest_free_address(txn.as_pgconn(), site_pool, delay_passed).await?,
            Some("203.0.113.17".parse()?)
        );
        crate::public_address_hold::remove_ended(txn.as_pgconn(), delay_passed).await?;
        assert!(
            !crate::public_address_hold::keeps_from(
                txn.as_pgconn(),
                address,
                insert_vpc(&pool, "vpc-b").await,
                released_a_moment_ago,
            )
            .await?
        );
        Ok(())
    }
}
