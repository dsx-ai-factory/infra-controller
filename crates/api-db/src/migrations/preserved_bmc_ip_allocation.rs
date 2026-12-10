// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use model::expected_machine::BmcIpAllocationType;
use sqlx::PgPool;

/// The enum addition must keep an existing Host BMC policy unchanged and allow
/// both the incoming Preserved value and an older writer's policy afterward.
/// `pool` is migrated back to the predecessor schema before seeding inventory.
#[crate::sqlx_test]
async fn preserved_bmc_migration_preserves_existing_policy(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    super::migrate_before(&pool, 20261210001236).await;
    sqlx::query(
        "INSERT INTO expected_machines
             (id, serial_number, bmc_mac_address, bmc_username, bmc_password, bmc_ip_allocation)
         VALUES (gen_random_uuid(), 'host-bmc', '02:00:00:00:00:01', 'admin', 'pw', 'retained')",
    )
    .execute(&pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../migrations/20261210001236_preserved_bmc_ip_allocation.sql"
    ))
    .execute(&pool)
    .await?;

    // Each query commits independently. Read back separately from the write so
    // the test proves the persisted value, not only an UPDATE RETURNING tuple.
    let read_policy = || {
        sqlx::query_scalar::<_, BmcIpAllocationType>(
            "SELECT bmc_ip_allocation FROM expected_machines WHERE serial_number = 'host-bmc'",
        )
        .fetch_one(&pool)
    };
    assert_eq!(read_policy().await?, BmcIpAllocationType::Retained);
    for policy in [BmcIpAllocationType::Preserved, BmcIpAllocationType::Dynamic] {
        sqlx::query(
            "UPDATE expected_machines SET bmc_ip_allocation = $1 WHERE serial_number = 'host-bmc'",
        )
        .bind(policy)
        .execute(&pool)
        .await?;
        assert_eq!(read_policy().await?, policy);
    }
    Ok(())
}
