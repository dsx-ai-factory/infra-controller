// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use sqlx::PgPool;

use super::{IgnoringMissing, MIGRATION_LAYOUT, Migrator, migrate_before};

const VERSION: i64 = 20261215203417;
const MIGRATION: &str =
    include_str!("../../migrations/20261215203417_nvlink_domain_string_ids.sql");
const DECLARED: &str = "00000000-0000-0000-0000-000000000a02";

#[crate::sqlx_test]
async fn managed_domains_take_their_rack_group_id(pool: PgPool) {
    migrate_before(&pool, VERSION).await;
    sqlx::raw_sql(
        r#"INSERT INTO expected_rack_groups (rack_group_id, topology, racks)
           VALUES ('rg-managed', 'NVL72', '[]'), ('rg-declared', 'NVL72', '[]');
           INSERT INTO nvlink_domains (id, rack_group_id, config)
           VALUES ('00000000-0000-0000-0000-000000000a01', 'rg-managed', '{"managed":true}'),
                  ('00000000-0000-0000-0000-000000000a02', 'rg-declared', '{}');
           INSERT INTO nvlink_domain_members
               (domain_id, rack_group_id, rack_index, slot_index, component_type)
           VALUES ('00000000-0000-0000-0000-000000000a01', 'rg-managed', 0, 1, 'Compute'),
                  ('00000000-0000-0000-0000-000000000a02', 'rg-declared', 0, 2, 'Switch');
           INSERT INTO nvlink_domain_state_history (object_id, state, state_version)
           VALUES ('00000000-0000-0000-0000-000000000a01', '{"state":"created"}', 'V1-T1'),
                  ('00000000-0000-0000-0000-000000000a02', '{"state":"created"}', 'V1-T1');
           INSERT INTO nvlink_domain_controller_queued_objects (object_id)
           VALUES ('00000000-0000-0000-0000-000000000a01');"#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let epoch = MIGRATION_LAYOUT.epochs.last().unwrap();
    let migration = epoch
        .post_squash
        .iter()
        .find(|migration| migration.version == VERSION)
        .unwrap();
    assert_eq!(migration.sql.as_ref(), MIGRATION);
    Migrator::with_migrations(vec![migration.clone()])
        .ignoring_missing()
        .run(&pool)
        .await
        .unwrap();

    let ids: Vec<(String, String)> =
        sqlx::query_as("SELECT rack_group_id, id FROM nvlink_domains ORDER BY rack_group_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let members: Vec<(String, String)> = sqlx::query_as(
        "SELECT rack_group_id, domain_id FROM nvlink_domain_members ORDER BY rack_group_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let expected = vec![
        ("rg-declared".to_string(), DECLARED.to_string()),
        ("rg-managed".to_string(), "rg-managed".to_string()),
    ];
    assert_eq!(ids, expected);
    assert_eq!(members, expected);

    let history: Vec<String> =
        sqlx::query_scalar("SELECT object_id FROM nvlink_domain_state_history ORDER BY object_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(history, [DECLARED, "rg-managed"]);
    let queued: Vec<String> =
        sqlx::query_scalar("SELECT object_id FROM nvlink_domain_controller_queued_objects")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(queued, ["rg-managed"]);

    // Members still cascade with their Domain.
    sqlx::query("DELETE FROM nvlink_domains WHERE id = 'rg-managed'")
        .execute(&pool)
        .await
        .unwrap();
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM nvlink_domain_members")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining, 1);
}
