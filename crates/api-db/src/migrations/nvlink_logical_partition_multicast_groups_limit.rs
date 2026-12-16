// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_uuid::nvlink::NvLinkLogicalPartitionId;
use config_version::ConfigVersion;
use serde_json::json;
use sqlx::PgPool;

use crate::ObjectColumnFilter;
use crate::nvl_logical_partition::{IdColumn, find_by};

/// Existing logical partitions get empty multicast groups limit maps, and the
/// current reader still loads them. `pool` is migrated back to the predecessor
/// schema before seeding a row.
#[crate::sqlx_test]
async fn multicast_limit_migration_gives_existing_rows_no_admin_limits(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    super::migrate_before(&pool, 20261215093741).await;
    let logical_partition_id: NvLinkLogicalPartitionId = sqlx::query_scalar(
        "INSERT INTO nvlink_logical_partitions (name, tenant_organization_id, config_version)
         VALUES ('existing', 'tenant-a', $1) RETURNING id",
    )
    .bind(ConfigVersion::initial())
    .fetch_one(&pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../migrations/20261215093741_nvlink_logical_partition_multicast_groups_limit.sql"
    ))
    .execute(&pool)
    .await?;

    let limits: (serde_json::Value, serde_json::Value) = sqlx::query_as(
        "SELECT rack_multicast_groups_limits, chassis_serial_multicast_groups_limits
         FROM nvlink_logical_partitions WHERE id = $1",
    )
    .bind(logical_partition_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(limits, (json!({}), json!({})));

    let loaded = find_by(
        &pool,
        ObjectColumnFilter::One(IdColumn, &logical_partition_id),
    )
    .await
    .expect("the row still loads");
    assert_eq!(loaded.len(), 1);
    Ok(())
}
