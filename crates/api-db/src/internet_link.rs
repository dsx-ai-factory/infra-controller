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

//! Database operations for internet links.
//!
//! Allocation and release take one transaction-scoped advisory lock, so two
//! allocations cannot pick the same VLAN or /31 and a release cannot race an
//! allocation that still needs the link. The unique constraints back this up.

use std::collections::HashSet;

use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::vpc::VpcId;
use ipnetwork::{IpNetwork, Ipv4Network};
use model::internet_link::InternetLink;
use sqlx::PgConnection;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

const LOCK_KEY: &str = "internet_links";

/// Serializes link allocation and release until the transaction ends. Taking
/// it again in the same transaction is harmless.
pub async fn lock(txn: &mut PgConnection) -> DatabaseResult<()> {
    let query = "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))";
    sqlx::query(query)
        .bind(LOCK_KEY)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::query(query, error))
}

fn lowest_free_vlan(vlans: &[u16], used: &[i32]) -> Option<u16> {
    vlans
        .iter()
        .copied()
        .filter(|vlan| !used.contains(&i32::from(*vlan)))
        .min()
}

fn lowest_free_link(pool: Ipv4Network, used: &HashSet<Ipv4Network>) -> Option<Ipv4Network> {
    if pool.prefix() > 31 {
        return None;
    }
    let first = u64::from(u32::from(pool.network()));
    let size = 1u64 << (32 - u32::from(pool.prefix()));
    (0..size)
        .step_by(2)
        .filter_map(|offset| u32::try_from(first + offset).ok())
        .filter_map(|address| Ipv4Network::new(address.into(), 31).ok())
        .find(|link| !used.contains(link))
}

/// Gives the DPU an internet link for the VPC, or returns the one it has.
///
/// A new link takes the DPU's lowest free VLAN of `vlans` and the site's lowest
/// free /31 of `pool`. Returns `None` when the DPU has no free VLAN or the pool
/// has no free /31. A link the DPU still holds for an earlier instance moves
/// to `instance_id`, because a DPU serves one instance at a time.
pub async fn allocate(
    txn: &mut PgConnection,
    dpu_machine_id: &DpuMachineId,
    vpc_id: VpcId,
    instance_id: InstanceId,
    vlans: &[u16],
    pool: Ipv4Network,
) -> DatabaseResult<Option<InternetLink>> {
    lock(txn).await?;

    let query = "UPDATE internet_links SET instance_id = $3
        WHERE dpu_machine_id = $1 AND vpc_id = $2
        RETURNING dpu_machine_id, vpc_id, instance_id, vlan_id, link_prefix";
    let held: Option<InternetLink> = sqlx::query_as(query)
        .bind(dpu_machine_id)
        .bind(vpc_id)
        .bind(instance_id)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if held.is_some() {
        return Ok(held);
    }

    let query = "SELECT vlan_id FROM internet_links WHERE dpu_machine_id = $1";
    let used_vlans: Vec<i32> = sqlx::query_scalar(query)
        .bind(dpu_machine_id)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    let Some(vlan) = lowest_free_vlan(vlans, &used_vlans) else {
        return Ok(None);
    };

    let query = "SELECT link_prefix FROM internet_links";
    let used_links: HashSet<Ipv4Network> = sqlx::query_scalar::<_, IpNetwork>(query)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?
        .into_iter()
        .filter_map(|prefix| match prefix {
            IpNetwork::V4(prefix) => Some(prefix),
            IpNetwork::V6(_) => None,
        })
        .collect();
    let Some(link_prefix) = lowest_free_link(pool, &used_links) else {
        return Ok(None);
    };

    let query = "INSERT INTO internet_links
            (dpu_machine_id, vpc_id, instance_id, vlan_id, link_prefix)
        VALUES ($1, $2, $3, $4, $5)
        RETURNING dpu_machine_id, vpc_id, instance_id, vlan_id, link_prefix";
    sqlx::query_as(query)
        .bind(dpu_machine_id)
        .bind(vpc_id)
        .bind(instance_id)
        .bind(i32::from(vlan))
        .bind(IpNetwork::V4(link_prefix))
        .fetch_one(txn)
        .await
        .map(Some)
        .map_err(|error| DatabaseError::query(query, error))
}

/// Frees the instance's links for the VPC once no public IP of the VPC targets
/// the instance. Call it after deleting a public IP, in the same transaction.
/// Returns how many links were freed.
pub async fn release_if_unused(
    txn: &mut PgConnection,
    vpc_id: VpcId,
    instance_id: InstanceId,
) -> DatabaseResult<u64> {
    lock(txn).await?;

    let query = "DELETE FROM internet_links link
        WHERE link.vpc_id = $1 AND link.instance_id = $2
            AND NOT EXISTS (SELECT 1 FROM public_ips
                WHERE public_ips.vpc_id = link.vpc_id
                    AND public_ips.target_instance_id = link.instance_id)";
    sqlx::query(query)
        .bind(vpc_id)
        .bind(instance_id)
        .execute(txn)
        .await
        .map(|result| result.rows_affected())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Frees every link of the instance. Public IPs that target the instance stay
/// reserved.
pub async fn release_for_instance(
    txn: &mut PgConnection,
    instance_id: InstanceId,
) -> DatabaseResult<u64> {
    lock(txn).await?;

    let query = "DELETE FROM internet_links WHERE instance_id = $1";
    sqlx::query(query)
        .bind(instance_id)
        .execute(txn)
        .await
        .map(|result| result.rows_affected())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Returns the DPU's links, ordered by VLAN.
pub async fn find_for_dpu(
    db: impl DbReader<'_>,
    dpu_machine_id: &DpuMachineId,
) -> DatabaseResult<Vec<InternetLink>> {
    let query = "SELECT dpu_machine_id, vpc_id, instance_id, vlan_id, link_prefix
        FROM internet_links WHERE dpu_machine_id = $1 ORDER BY vlan_id";
    sqlx::query_as(query)
        .bind(dpu_machine_id)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

#[cfg(test)]
mod tests {
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
    use carbide_uuid::public_ip::PublicIpId;
    use model::metadata::Metadata;
    use model::public_ip::{NewPublicIp, PublicIpConfig, PublicIpTarget};

    use super::*;

    const VLANS: [u16; 2] = [3902, 3901];

    fn dpu(seed: u8) -> DpuMachineId {
        MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [seed; 32],
            MachineType::Dpu,
        )
        .try_into()
        .unwrap()
    }

    fn net(prefix: &str) -> Ipv4Network {
        prefix.parse().unwrap()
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

    async fn insert_public_ip(
        txn: &mut PgConnection,
        vpc_id: VpcId,
        instance_id: InstanceId,
        address: &str,
        private_address: &str,
    ) -> PublicIpId {
        crate::public_ip::create(
            NewPublicIp {
                id: PublicIpId::new(),
                config: PublicIpConfig {
                    vpc_id,
                    address: address.parse().unwrap(),
                    target: Some(PublicIpTarget {
                        instance_id,
                        private_address: private_address.parse().unwrap(),
                    }),
                },
                metadata: Metadata {
                    name: "internet-link-test".to_string(),
                    ..Metadata::default()
                },
            },
            txn,
        )
        .await
        .unwrap()
        .id
    }

    #[test]
    fn the_lowest_free_vlan_and_link_are_picked_first() {
        assert_eq!(lowest_free_vlan(&VLANS, &[]), Some(3901));
        assert_eq!(lowest_free_vlan(&VLANS, &[3901]), Some(3902));
        assert_eq!(lowest_free_vlan(&VLANS, &[3901, 3902]), None);

        let used: HashSet<Ipv4Network> = [net("198.51.100.0/31"), net("198.51.100.4/31")].into();
        assert_eq!(
            lowest_free_link(net("198.51.100.0/29"), &used),
            Some(net("198.51.100.2/31"))
        );
        let full: HashSet<Ipv4Network> = [net("198.51.100.0/31")].into();
        assert_eq!(lowest_free_link(net("198.51.100.0/31"), &full), None);
        assert_eq!(
            lowest_free_link(net("198.51.100.1/32"), &HashSet::new()),
            None
        );
    }

    #[crate::sqlx_test]
    async fn a_link_takes_a_vlan_per_dpu_and_a_slash_31_per_site(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let vpc_a = insert_vpc(&pool, "vpc-a").await;
        let vpc_b = insert_vpc(&pool, "vpc-b").await;
        let vpc_c = insert_vpc(&pool, "vpc-c").await;
        let (dpu_a, dpu_b) = (dpu(0xa1), dpu(0xb2));
        let instance = InstanceId::new();
        let other_instance = InstanceId::new();
        let links = net("198.51.100.0/30");

        let mut txn = crate::Transaction::begin(&pool).await?;
        let conn = txn.as_pgconn();
        let a = allocate(conn, &dpu_a, vpc_a, instance, &VLANS, links)
            .await?
            .expect("a link");
        assert_eq!(a.vlan_id, 3901);
        assert_eq!(a.link_prefix, net("198.51.100.0/31"));
        // The same VPC on the same DPU keeps its link.
        assert_eq!(
            allocate(conn, &dpu_a, vpc_a, instance, &VLANS, links).await?,
            Some(a.clone())
        );
        let b = allocate(conn, &dpu_a, vpc_b, instance, &VLANS, links)
            .await?
            .expect("a second link");
        assert_eq!((b.vlan_id, b.link_prefix), (3902, net("198.51.100.2/31")));
        // The first DPU has no VLAN left, and the pool has no /31 left for the second.
        assert_eq!(
            allocate(conn, &dpu_a, vpc_c, instance, &VLANS, links).await?,
            None
        );
        assert_eq!(
            allocate(conn, &dpu_b, vpc_c, other_instance, &VLANS, links).await?,
            None
        );
        // With a bigger pool the second DPU starts at the lowest VLAN again and
        // takes the next /31.
        let c = allocate(
            conn,
            &dpu_b,
            vpc_c,
            other_instance,
            &VLANS,
            net("198.51.100.0/29"),
        )
        .await?
        .expect("a link on the second DPU");
        assert_eq!((c.vlan_id, c.link_prefix), (3901, net("198.51.100.4/31")));

        assert_eq!(
            find_for_dpu(&mut *conn, &dpu_a)
                .await?
                .iter()
                .map(|link| link.vpc_id)
                .collect::<Vec<_>>(),
            vec![vpc_a, vpc_b]
        );

        // A later instance on the DPU takes the link over.
        let next_instance = InstanceId::new();
        let taken_over = allocate(conn, &dpu_a, vpc_a, next_instance, &VLANS, links)
            .await?
            .expect("the same link");
        assert_eq!(taken_over.link_prefix, a.link_prefix);
        assert_eq!(taken_over.instance_id, next_instance);

        Ok(())
    }

    #[crate::sqlx_test]
    async fn a_link_lives_while_a_public_ip_of_its_vpc_targets_its_instance(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let vpc_a = insert_vpc(&pool, "vpc-a").await;
        let vpc_b = insert_vpc(&pool, "vpc-b").await;
        let dpu_a = dpu(0xa1);
        let instance = InstanceId::new();
        let links = net("198.51.100.0/29");

        let mut txn = crate::Transaction::begin(&pool).await?;
        let conn = txn.as_pgconn();
        let first = insert_public_ip(conn, vpc_a, instance, "203.0.113.17/32", "10.0.1.5").await;
        let second = insert_public_ip(conn, vpc_a, instance, "203.0.113.18/32", "10.0.1.6").await;
        insert_public_ip(conn, vpc_b, instance, "203.0.113.19/32", "10.0.2.5").await;
        allocate(conn, &dpu_a, vpc_a, instance, &VLANS, links).await?;
        allocate(conn, &dpu_a, vpc_b, instance, &VLANS, links).await?;

        // Another public IP still targets the instance in the first VPC.
        crate::public_ip::delete(&mut *conn, first).await?;
        assert_eq!(release_if_unused(conn, vpc_a, instance).await?, 0);
        // The last one goes and the link goes with it. The second VPC's link stays.
        crate::public_ip::delete(&mut *conn, second).await?;
        assert_eq!(release_if_unused(conn, vpc_a, instance).await?, 1);
        assert_eq!(release_if_unused(conn, vpc_a, instance).await?, 0);
        let left = find_for_dpu(&mut *conn, &dpu_a).await?;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].vpc_id, vpc_b);

        // Deleting the instance frees its links even while public IPs still name it.
        assert_eq!(release_for_instance(conn, instance).await?, 1);
        assert!(find_for_dpu(&mut *conn, &dpu_a).await?.is_empty());

        Ok(())
    }

    #[crate::sqlx_test]
    async fn the_table_refuses_a_shared_slash_31_a_shared_vlan_and_a_wider_link(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let vpc_a = insert_vpc(&pool, "vpc-a").await;
        let vpc_b = insert_vpc(&pool, "vpc-b").await;
        let (dpu_a, dpu_b) = (dpu(0xa1), dpu(0xb2));
        let insert = |dpu: DpuMachineId, vpc: VpcId, vlan: i32, prefix: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO internet_links
                        (dpu_machine_id, vpc_id, instance_id, vlan_id, link_prefix)
                    VALUES ($1, $2, $3, $4, $5)",
                )
                .bind(dpu)
                .bind(vpc)
                .bind(InstanceId::new())
                .bind(vlan)
                .bind(prefix.parse::<IpNetwork>().unwrap())
                .execute(&pool)
                .await
            }
        };
        insert(dpu_a, vpc_a, 3901, "198.51.100.0/31").await?;
        let shared_prefix = insert(dpu_b, vpc_a, 3901, "198.51.100.0/31")
            .await
            .unwrap_err();
        assert!(
            shared_prefix
                .to_string()
                .contains("internet_links_link_prefix_unique")
        );
        let shared_vlan = insert(dpu_a, vpc_b, 3901, "198.51.100.2/31")
            .await
            .unwrap_err();
        assert!(
            shared_vlan
                .to_string()
                .contains("internet_links_dpu_vlan_unique")
        );
        let wider = insert(dpu_b, vpc_b, 3901, "198.51.100.4/30")
            .await
            .unwrap_err();
        assert!(
            wider
                .to_string()
                .contains("internet_links_link_prefix_check")
        );

        Ok(())
    }
}
