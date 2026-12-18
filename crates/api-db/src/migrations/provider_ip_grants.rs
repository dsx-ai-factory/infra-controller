// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use ipnetwork::IpNetwork;
use sqlx::PgPool;
use uuid::Uuid;

use super::migrate_before;

const VERSION: i64 = 20261211012015;
const MIGRATION: &str = include_str!("../../migrations/20261211012015_provider_ip_blocks.sql");

#[crate::sqlx_test]
async fn provider_ip_grants_survive_operator_source_adoption(pool: PgPool) -> eyre::Result<()> {
    migrate_before(&pool, VERSION).await;
    let site_prefix = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO tenants (organization_id, organization_name, version)
         VALUES ('grant-owner', 'Grant Owner', 'V1-T0'), ('second-tenant', 'Second Tenant', 'V1-T0')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO site_prefixes (id, prefix, authority, routing_scope, lifecycle_state, name, version)
         VALUES ($1, '192.0.2.0/24', 'operator_managed', 'datacenter_only', 'ready', 'fabric', 'V1-T0')",
    )
    .bind(site_prefix)
    .execute(&pool)
    .await?;
    sqlx::raw_sql(MIGRATION).execute(&pool).await?;

    let source: Uuid = sqlx::query_scalar(
        "INSERT INTO provider_ip_blocks (id, routing_type, prefix)
         VALUES (gen_random_uuid(), 'public', '192.0.2.0/24') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    const GRANT: &str = "INSERT INTO provider_ip_blocks
        (id, parent_id, parent_prefix, prefix, initial_prefix, allocation_id, allocation_constraint_id, tenant_organization_id)
        VALUES (gen_random_uuid(), $1, '192.0.2.0/24', $2, $2, gen_random_uuid(), gen_random_uuid(), $3)
        RETURNING id, allocation_id, allocation_constraint_id";
    let (grant, allocation, constraint): (Uuid, Uuid, Uuid) = sqlx::query_as(GRANT)
        .bind(source)
        .bind("192.0.2.0/25".parse::<IpNetwork>()?)
        .bind("grant-owner")
        .fetch_one(&pool)
        .await?;

    // A fresh REST cache must recover the existing source identity even when it
    // encounters the Core root before learning the REST ID used by older grants.
    let duplicate = sqlx::query(
        "INSERT INTO provider_ip_blocks (id, routing_type, prefix, site_prefix_id)
         VALUES (gen_random_uuid(), 'public', '192.0.2.0/24', $1)",
    )
    .bind(site_prefix)
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(
        duplicate.as_database_error().and_then(|e| e.constraint()),
        Some("provider_ip_blocks_root_overlap")
    );

    sqlx::query("UPDATE provider_ip_blocks SET site_prefix_id = $1 WHERE id = $2")
        .bind(site_prefix)
        .bind(source)
        .execute(&pool)
        .await?;
    let stored: (Uuid, Uuid, IpNetwork, String) = sqlx::query_as(
        "SELECT source.id, child.id, child.prefix, child.tenant_organization_id
         FROM provider_ip_blocks source JOIN provider_ip_blocks child ON child.parent_id = source.id
         WHERE source.site_prefix_id = $1 AND child.allocation_id = $2 AND child.allocation_constraint_id = $3",
    )
    .bind(site_prefix)
    .bind(allocation)
    .bind(constraint)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored,
        (source, grant, "192.0.2.0/25".parse()?, "grant-owner".into())
    );

    let partial_parent =
        sqlx::query("UPDATE provider_ip_blocks SET parent_prefix = NULL WHERE id = $1")
            .bind(grant)
            .execute(&pool)
            .await
            .unwrap_err();
    assert!(
        partial_parent
            .as_database_error()
            .unwrap()
            .is_foreign_key_violation()
    );

    for (cidr, constraint) in [
        ("192.0.2.64/26", "provider_ip_blocks_sibling_overlap"),
        ("198.51.100.0/25", "provider_ip_blocks_within_parent"),
    ] {
        let error = sqlx::query(GRANT)
            .bind(source)
            .bind(cidr.parse::<IpNetwork>()?)
            .bind("second-tenant")
            .execute(&pool)
            .await
            .expect_err(cidr);
        assert_eq!(
            error.as_database_error().and_then(|e| e.constraint()),
            Some(constraint),
            "{cidr}"
        );
    }
    sqlx::query(GRANT)
        .bind(source)
        .bind("192.0.2.128/25".parse::<IpNetwork>()?)
        .bind("second-tenant")
        .execute(&pool)
        .await?;
    Ok(())
}
