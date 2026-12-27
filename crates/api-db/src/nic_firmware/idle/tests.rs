// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_uuid::machine::{HostMachineId, MachineId, MachineIdSource, MachineType};
use chrono::{DateTime, TimeDelta, Utc};
use model::machine_pending_action::MachinePendingActionActor;
use model::test_support::machine_snapshot;
use serde_json::{Value, json};
use sqlx::{Connection as _, PgConnection, PgPool};

use super::{NicFirmwareIdleUpdate, mark_operator_request, read_request};
use crate::TransactionVending as _;
use crate::db_read::PgPoolReader;
use crate::test_support::postgres::wait_for_blocked_query;

/// The migration must preserve request provenance when older Core writers replace the whole baseline.
///
/// # Arguments
/// * `pool` - Isolated database reset to the predecessor schema before the legacy write.
#[crate::sqlx_test]
async fn idle_request_provenance_survives_legacy_writers(pool: PgPool) -> eyre::Result<()> {
    const MIGRATION_VERSION: i64 = 20261217021747;
    crate::migrations::migrate_before(&pool, MIGRATION_VERSION).await;
    let host = machine_snapshot::host_machine_id().into();
    let legacy_started: HostMachineId =
        MachineId::new(MachineIdSource::Tpm, [0x22; 32], MachineType::Host).try_into()?;
    let mut writer = pool.acquire().await?;
    for id in [host, legacy_started] {
        sqlx::query(
            r#"INSERT INTO machines (id, dpf, controller_state)
                       VALUES ($1, '{}', '{"state":"ready"}')"#,
        )
        .bind(id)
        .execute(&mut *writer)
        .await?;
    }
    let write_baseline = async |conn: &mut PgConnection,
                                id: HostMachineId,
                                request: Option<Value>| {
        let baseline = request
            .map(|slot| json!({"cards": [], "writes": [], "restoring": null, "idle_update": slot}));
        sqlx::query("UPDATE machines SET nic_firmware_baseline = $2 WHERE id = $1")
            .bind(id)
            .bind(baseline)
            .execute(conn)
            .await
    };
    let started = json!({"state": "started"});
    let pending = |at: DateTime<Utc>| {
        json!({"state": "pending", "preparation": {
            "requested_at": at, "targets": [], "diagnostic": null, "observed_dispatch": null
        }})
    };
    let original: DateTime<Utc> = "2020-01-01T01:00:00Z".parse()?;
    write_baseline(&mut writer, legacy_started, Some(started.clone())).await?;
    let mut old_txn = writer.begin().await?;
    write_baseline(&mut old_txn, host, Some(pending(original))).await?;
    let writer_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *old_txn)
        .await?;

    // Wait for the shipped ALTER TABLE to block on the uncommitted legacy update.
    // Its Pending request must survive the migration with the original queue time.
    let migration = crate::migrations::migrate(&pool);
    tokio::pin!(migration);
    let mut observer = PgPoolReader::from(pool.clone());
    tokio::select! {
        result = &mut migration => {
            eyre::bail!("migration returned before the legacy writer committed: {result:?}");
        }
        _ = wait_for_blocked_query(&mut observer, writer_pid, "ADD COLUMN nic_firmware_idle_requested_by") => {}
    }
    old_txn.commit().await?;
    migration.await?;
    let recorded: bool = sqlx::query_scalar(
        "SELECT success AND checksum = sha384(convert_to($2, 'UTF8'))
         FROM _sqlx_migrations WHERE version = $1",
    )
    .bind(MIGRATION_VERSION)
    .bind(include_str!(
        "../../../migrations/20261217021747_idle_nic_firmware_request_provenance.sql"
    ))
    .fetch_one(&pool)
    .await?;
    assert!(recorded);
    let read = async |id| read_request(&pool, id).await.unwrap().unwrap();
    assert!(matches!(read(host).await.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) if preparation.requested_at == original
    ));
    let legacy = read(legacy_started).await;
    assert_eq!(legacy.idle_update, Some(NicFirmwareIdleUpdate::Started));
    assert_eq!((legacy.requested_at, legacy.started_at), (None, None));
    write_baseline(&mut writer, host, Some(started.clone())).await?;
    let reserved = read(host).await;
    assert_eq!(
        (reserved.requested_by, reserved.requested_at),
        (None, Some(original))
    );
    assert!(reserved.started_at.is_some());

    // Once the older writer ends that request, an operator can queue independent work.
    write_baseline(&mut writer, host, None).await?;
    let requested_at = original + TimeDelta::days(1);
    write_baseline(&mut writer, host, Some(pending(requested_at))).await?;
    let mut txn = pool.txn_begin().await?;
    mark_operator_request(&mut txn, host).await?;
    txn.commit().await?;
    let mut collecting = pending(requested_at);
    collecting["preparation"]["diagnostic"] = json!("waiting for fresh NIC inventory");
    write_baseline(&mut writer, host, Some(collecting)).await?;
    write_baseline(&mut writer, host, Some(started.clone())).await?;

    // Exercise the trigger's Started-to-Pending case directly. A new preflight
    // cutoff clears the reservation time and preserves the original request.
    write_baseline(
        &mut writer,
        host,
        Some(pending(requested_at + TimeDelta::minutes(1))),
    )
    .await?;
    let retry = read(host).await;
    assert_eq!(
        retry.requested_by,
        Some(MachinePendingActionActor::AdminCli)
    );
    assert_eq!(
        (retry.requested_at, retry.started_at),
        (Some(requested_at), None)
    );
    write_baseline(&mut writer, host, Some(started.clone())).await?;
    let reserved = read(host).await;
    assert_eq!(
        reserved.requested_by,
        Some(MachinePendingActionActor::AdminCli)
    );
    assert_eq!(reserved.requested_at, Some(requested_at));
    assert!(reserved.started_at.is_some());

    // Old writers replace the whole baseline while maintenance is running.
    // Rewriting the same request must preserve its actual reservation time.
    write_baseline(&mut writer, host, Some(started.clone())).await?;
    assert_eq!(read(host).await.started_at, reserved.started_at);

    // Clear the previous request, then write Started without a Pending row.
    // The trigger must leave the queue time and operator attribution absent.
    write_baseline(&mut writer, host, None).await?;
    let cleared = read(host).await;
    assert_eq!(
        (
            cleared.requested_by,
            cleared.requested_at,
            cleared.started_at
        ),
        (None, None, None)
    );
    write_baseline(&mut writer, host, Some(started)).await?;
    let automatic = read(host).await;
    assert_eq!(
        (automatic.requested_by, automatic.requested_at),
        (None, None)
    );
    assert!(automatic.started_at.is_some());
    // The original connection can still decode the entire strict baseline.
    let baseline = crate::nic_firmware::baseline::find(&mut *writer, host)
        .await?
        .unwrap();
    assert_eq!(baseline.idle_update, Some(NicFirmwareIdleUpdate::Started));
    Ok(())
}
