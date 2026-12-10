// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use sqlx::{Acquire, PgPool};

use super::{migrate, migrate_before};
use crate::health_history::{HealthHistoryTableId, persist};
use crate::test_support::postgres::wait_for_blocked_query;

const CREATE_VERSION: i64 = 20261202014644;
const DROP_VERSION: i64 = 20261202014645;

async fn assert_final_indexes(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut connection = pool.begin().await?;
    // Catalog checks must work even when reconstructed DDL quotes every identifier.
    sqlx::query("SET LOCAL quote_all_identifiers = on")
        .execute(&mut *connection)
        .await?;
    let (table_matches, method, columns, complete, valid, ready): (
        bool,
        String,
        Vec<String>,
        bool,
        bool,
        bool,
    ) = sqlx::query_as(
        "SELECT i.indrelid = 'public.machine_health_history'::regclass,
                am.amname::text,
                ARRAY(SELECT a.attname::text
                      FROM unnest(i.indkey) WITH ORDINALITY AS key(attnum, position)
                      LEFT JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = key.attnum
                      WHERE key.position <= i.indnkeyatts
                      ORDER BY key.position),
                i.indpred IS NULL, i.indisvalid, i.indisready
         FROM pg_index i
         JOIN pg_class c ON c.oid = i.indexrelid
         JOIN pg_am am ON am.oid = c.relam
         WHERE i.indexrelid = 'public.idx_machine_health_history_object_id_id'::regclass",
    )
    .fetch_one(&mut *connection)
    .await?;
    assert!(table_matches);
    assert_eq!(method, "btree");
    assert_eq!(columns, ["object_id", "id"]);
    assert!(complete, "the index must cover every history row");
    assert!(valid && ready);
    let old_index_absent: bool = sqlx::query_scalar(
        "SELECT to_regclass('public.idx_machine_health_history_object_id') IS NULL",
    )
    .fetch_one(&mut *connection)
    .await?;
    assert!(old_index_absent);
    connection.commit().await?;
    Ok(())
}

#[crate::sqlx_test]
async fn machine_health_history_index_preserves_live_traffic(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // The fresh path and the populated upgrade must reach the same index layout.
    assert_final_indexes(&pool).await?;
    migrate_before(&pool, CREATE_VERSION).await;
    let report = health_report::HealthReport::empty("machine-aggregate-health".to_string());
    let mut changed_report = report.clone();
    changed_report
        .successes
        .push(health_report::HealthProbeSuccess {
            id: "HistoryIndexProbe".parse()?,
            target: None,
        });
    let mut writer = pool.acquire().await?;
    for (object_id, report) in [
        ("history-index-host-a", &report),
        ("history-index-host-a", &changed_report),
        ("history-index-host-b", &report),
    ] {
        persist(
            &mut writer,
            HealthHistoryTableId::Machine,
            &object_id,
            report,
        )
        .await?;
    }
    let before: serde_json::Value = sqlx::query_scalar(
        "SELECT jsonb_agg(to_jsonb(history) ORDER BY id) FROM machine_health_history AS history",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(before.as_array().unwrap().len(), 3);

    // The build waits for an old writer, and removal waits for an old reader.
    // Neither wait should keep another session from reading or writing history.
    let mut old_writer = writer.begin().await?;
    persist(
        &mut old_writer,
        HealthHistoryTableId::Machine,
        &"history-index-host-a",
        &changed_report,
    )
    .await?;
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *old_writer)
        .await?;
    // Keep the table lock without pinning a snapshot that would also block creation.
    let mut reader = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    sqlx::query("SELECT id FROM machine_health_history")
        .fetch_all(&mut *reader)
        .await?;
    let reader_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *reader)
        .await?;
    let mut observer = pool.acquire().await?;
    let (_, migrated_history) = tokio::time::timeout(Duration::from_secs(90), async {
        tokio::try_join!(
            async {
                migrate(&pool).await?;
                Ok::<_, Box<dyn std::error::Error>>(())
            },
            async {
                wait_for_blocked_query(
                    &mut *observer,
                    writer_pid,
                    "CREATE INDEX CONCURRENTLY idx_machine_health_history_object_id_id",
                )
                .await;
                persist(
                    &mut observer,
                    HealthHistoryTableId::Machine,
                    &"history-index-host-b",
                    &changed_report,
                )
                .await?;
                let during_create: serde_json::Value = sqlx::query_scalar(
                    "SELECT jsonb_agg(to_jsonb(history) ORDER BY id) FROM machine_health_history AS history",
                )
                .fetch_one(&mut *reader)
                .await?;
                let rows = during_create.as_array().unwrap();
                assert_eq!(rows.len(), 4, "host-b's changed report must commit during creation");
                assert_eq!(&rows[..3], before.as_array().unwrap());
                assert_eq!(rows[3]["object_id"], "history-index-host-b");
                assert_eq!(rows[3]["health"], serde_json::to_value(&changed_report)?);
                old_writer.commit().await?;
                wait_for_blocked_query(
                    &mut *observer,
                    reader_pid,
                    "DROP INDEX CONCURRENTLY idx_machine_health_history_object_id",
                )
                .await;
                // The replacement must be committed before removal begins.
                let create_committed: bool = sqlx::query_scalar(
                    "SELECT to_regclass('public.idx_machine_health_history_object_id_id') IS NOT NULL
                     AND EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = $1 AND success)",
                )
                .bind(CREATE_VERSION)
                .fetch_one(&mut *observer)
                .await?;
                assert!(create_committed, "index creation must commit before the drop waits");
                let drop_recorded: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = $1)",
                )
                .bind(DROP_VERSION)
                .fetch_one(&mut *observer)
                .await?;
                assert!(!drop_recorded, "the blocked drop must not be recorded as applied");
                persist(
                    &mut observer,
                    HealthHistoryTableId::Machine,
                    &"history-index-host-b",
                    &report,
                )
                .await?;
                let during_drop: serde_json::Value = sqlx::query_scalar(
                    "SELECT jsonb_agg(to_jsonb(history) ORDER BY id) FROM machine_health_history AS history",
                )
                .fetch_one(&mut *reader)
                .await?;
                let rows = during_drop.as_array().unwrap();
                assert_eq!(rows.len(), 5, "host-b's older report must commit during removal");
                assert_eq!(&rows[..4], during_create.as_array().unwrap());
                assert_eq!(rows[4]["object_id"], "history-index-host-b");
                assert_eq!(rows[4]["health"], serde_json::to_value(&report)?);
                reader.commit().await?;
                Ok::<_, Box<dyn std::error::Error>>(during_drop)
            }
        )
    })
    .await
    .expect("migrations and concurrent history requests must finish within 90 seconds")?;
    assert_final_indexes(&pool).await?;

    // An already-running API keeps its pooled sessions across the migration.
    // Replay the latest report, then an older one, through the same session.
    persist(
        &mut writer,
        HealthHistoryTableId::Machine,
        &"history-index-host-a",
        &changed_report,
    )
    .await?;
    let after: serde_json::Value = sqlx::query_scalar(
        "SELECT jsonb_agg(to_jsonb(history) ORDER BY id) FROM machine_health_history AS history",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        after, migrated_history,
        "replaying host-a's latest report must preserve history"
    );
    persist(
        &mut writer,
        HealthHistoryTableId::Machine,
        &"history-index-host-a",
        &report,
    )
    .await?;
    let after: serde_json::Value = sqlx::query_scalar(
        "SELECT jsonb_agg(to_jsonb(history) ORDER BY id) FROM machine_health_history AS history",
    )
    .fetch_one(&pool)
    .await?;
    let rows = after.as_array().unwrap();
    assert_eq!(
        rows.len(),
        6,
        "replaying the older report must insert a history row"
    );
    assert_eq!(&rows[..5], migrated_history.as_array().unwrap());
    assert_eq!(rows[5]["object_id"], "history-index-host-a");
    assert_eq!(rows[5]["health"], serde_json::to_value(report)?);
    Ok(())
}
