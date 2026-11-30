// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Operation-scoped compute firmware results, independent of device-scoped RMS pointers.
use carbide_uuid::machine::HostMachineId;
use carbide_uuid::rack::RackId;
use model::component_manager::{FirmwareOperationRequest, FirmwareState};
use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

#[derive(Debug, sqlx::FromRow)]
pub struct FirmwareOperation {
    pub operation_id: Uuid,
    pub machine_id: HostMachineId,
    pub state: Json<FirmwareState>,
    pub backend_job_id: Option<String>,
    pub rack_id: RackId,
    pub error: Option<String>,
}

/// Insert the accepted targets in the same transaction as the scheduling request.
/// Returns an error rather than reusing an operation ID with changed inputs.
pub async fn create(
    txn: &mut PgConnection,
    request: &FirmwareOperationRequest,
    machine_ids: &[HostMachineId],
    rack_id: &RackId,
) -> DatabaseResult<()> {
    for machine_id in machine_ids {
        let existing: Option<String> = sqlx::query_scalar("SELECT request_hash FROM compute_firmware_operations WHERE operation_id = $1 AND machine_id = $2")
            .bind(request.id).bind(machine_id).fetch_optional(&mut *txn).await
            .map_err(|error| DatabaseError::query("compute_firmware_operation::existing", error))?;
        if let Some(hash) = existing {
            if hash != request.request_hash {
                return Err(DatabaseError::InvalidArgument(
                    "firmware operation ID was reused with different inputs".into(),
                ));
            }
            continue;
        }
        sqlx::query("UPDATE compute_firmware_operations SET is_latest = false WHERE machine_id = $1 AND is_latest")
            .bind(machine_id).execute(&mut *txn).await
            .map_err(|error| DatabaseError::query("compute_firmware_operation::replace_latest", error))?;
        sqlx::query("INSERT INTO compute_firmware_operations (operation_id, machine_id, request_hash, state, rack_id) VALUES ($1, $2, $3, $4, $5)")
            .bind(request.id).bind(machine_id).bind(&request.request_hash).bind(Json(FirmwareState::Queued)).bind(rack_id)
            .execute(&mut *txn).await.map_err(|error| DatabaseError::query("compute_firmware_operation::create", error))?;
    }
    Ok(())
}

pub async fn find(
    conn: impl DbReader<'_>,
    operation_id: Uuid,
) -> DatabaseResult<Vec<FirmwareOperation>> {
    sqlx::query_as("SELECT operation_id, machine_id, state, backend_job_id, rack_id, error FROM compute_firmware_operations WHERE operation_id = $1 ORDER BY machine_id")
        .bind(operation_id).fetch_all(conn).await.map_err(|e| DatabaseError::query("compute_firmware_operation::find", e))
}

pub async fn latest(
    conn: impl DbReader<'_>,
    machine_ids: &[HostMachineId],
) -> DatabaseResult<Vec<FirmwareOperation>> {
    sqlx::query_as("SELECT operation_id, machine_id, state, backend_job_id, rack_id, error FROM compute_firmware_operations WHERE machine_id = ANY($1) AND is_latest ORDER BY machine_id")
        .bind(machine_ids).fetch_all(conn).await.map_err(|e| DatabaseError::query("compute_firmware_operation::latest", e))
}

/// Validate retries before dispatch. A completed operation remains a valid receipt.
pub async fn retry_targets(
    conn: impl DbReader<'_>,
    request: &FirmwareOperationRequest,
) -> DatabaseResult<Vec<HostMachineId>> {
    let rows: Vec<(HostMachineId, String)> = sqlx::query_as(
        "SELECT machine_id, request_hash FROM compute_firmware_operations WHERE operation_id = $1",
    )
    .bind(request.id)
    .fetch_all(conn)
    .await
    .map_err(|e| DatabaseError::query("compute_firmware_operation::retry_targets", e))?;
    if rows.iter().any(|(_, hash)| hash != &request.request_hash) {
        return Err(DatabaseError::InvalidArgument(
            "firmware operation ID was reused with different inputs".into(),
        ));
    }
    Ok(rows.into_iter().map(|(id, _)| id).collect())
}

/// Terminal records are immutable: a late observation cannot reopen or change them.
/// Returns the updated row count; zero means terminal already or not a member.
pub async fn observe(
    txn: &mut PgConnection,
    operation_id: Uuid,
    machine_id: HostMachineId,
    rack_id: &RackId,
    state: FirmwareState,
    backend_job_id: Option<&str>,
    error: Option<&str>,
) -> DatabaseResult<u64> {
    let result = sqlx::query("UPDATE compute_firmware_operations SET state = $3, backend_job_id = COALESCE($4, backend_job_id), error = $5 WHERE operation_id = $1 AND machine_id = $2 AND rack_id = $6 AND state NOT IN ('\"Completed\"'::jsonb, '\"Failed\"'::jsonb, '\"Cancelled\"'::jsonb)")
        .bind(operation_id).bind(machine_id).bind(Json(state)).bind(backend_job_id).bind(error).bind(rack_id)
        .execute(txn).await.map_err(|e| DatabaseError::query("compute_firmware_operation::observe", e))?;
    Ok(result.rows_affected())
}

/// Fail only unfinished members of this operation, including failure before child creation.
/// Returns the number of unfinished members changed.
pub async fn fail(
    txn: &mut PgConnection,
    operation_id: Uuid,
    rack_id: &RackId,
    error: &str,
) -> DatabaseResult<u64> {
    let result = sqlx::query("UPDATE compute_firmware_operations SET state = $2, error = $3 WHERE operation_id = $1 AND rack_id = $4 AND state NOT IN ('\"Completed\"'::jsonb, '\"Failed\"'::jsonb, '\"Cancelled\"'::jsonb)")
        .bind(operation_id).bind(Json(FirmwareState::Failed)).bind(error).bind(rack_id)
        .execute(txn).await.map_err(|e| DatabaseError::query("compute_firmware_operation::fail", e))?;
    Ok(result.rows_affected())
}

/// Serialize acceptance of retries sharing one operation identity.
pub async fn lock(txn: &mut PgConnection, operation_id: Uuid) -> DatabaseResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("compute_firmware:{operation_id}"))
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query("compute_firmware_operation::lock", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TransactionVending as _;

    #[crate::sqlx_test]
    async fn operation_results_isolate_replacements_and_rollback(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let machine_id: HostMachineId =
            "fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30".parse()?;
        let mut txn = pool.txn_begin().await?;
        crate::machine::create(
            txn.as_mut(),
            None,
            &machine_id.into(),
            model::machine::ManagedHostState::Ready,
            None,
            2,
        )
        .await?;
        let old = FirmwareOperationRequest {
            id: Uuid::new_v4(),
            request_hash: "first".into(),
        };
        create(txn.as_mut(), &old, &[machine_id], &RackId::new("test-rack")).await?;
        observe(
            txn.as_mut(),
            old.id,
            machine_id,
            &RackId::new("test-rack"),
            FirmwareState::Completed,
            Some("old-child"),
            None,
        )
        .await?;
        txn.commit().await?;

        let next = FirmwareOperationRequest {
            id: Uuid::new_v4(),
            request_hash: "second".into(),
        };
        let mut txn = pool.txn_begin().await?;
        create(
            txn.as_mut(),
            &next,
            &[machine_id],
            &RackId::new("test-rack"),
        )
        .await?;
        txn.rollback().await?;
        assert!(find(&pool, next.id).await?.is_empty());
        assert_eq!(latest(&pool, &[machine_id]).await?[0].operation_id, old.id);

        let mut txn = pool.txn_begin().await?;
        create(
            txn.as_mut(),
            &next,
            &[machine_id],
            &RackId::new("test-rack"),
        )
        .await?;
        // A late observation for the old job cannot reopen it or complete the replacement.
        observe(
            txn.as_mut(),
            old.id,
            machine_id,
            &RackId::new("test-rack"),
            FirmwareState::InProgress,
            None,
            None,
        )
        .await?;
        txn.commit().await?;
        assert_eq!(
            find(&pool, old.id).await?[0].state.0,
            FirmwareState::Completed
        );
        assert_eq!(
            latest(&pool, &[machine_id]).await?[0].state.0,
            FirmwareState::Queued
        );
        assert_eq!(retry_targets(&pool, &next).await?, [machine_id]);
        let changed = FirmwareOperationRequest {
            request_hash: "changed".into(),
            ..next.clone()
        };
        assert!(matches!(
            retry_targets(&pool, &changed).await,
            Err(DatabaseError::InvalidArgument(_))
        ));
        let mut txn = pool.txn_begin().await?;
        assert!(begin_dispatch(txn.as_mut(), next.id, &RackId::new("test-rack")).await?);
        assert!(!begin_dispatch(txn.as_mut(), next.id, &RackId::new("test-rack")).await?);
        assert_eq!(
            skip(txn.as_mut(), next.id, &RackId::new("test-rack")).await?,
            0
        );
        txn.commit().await?;
        assert!(dispatch_started(&pool, next.id, &RackId::new("test-rack")).await?);
        let other_machine: HostMachineId = carbide_uuid::machine::MachineId::new(
            carbide_uuid::machine::MachineIdSource::Tpm,
            [0x22; 32],
            carbide_uuid::machine::MachineType::Host,
        )
        .try_into()?;
        let other_rack = RackId::new("other-rack");
        let mut txn = pool.txn_begin().await?;
        crate::machine::create(
            txn.as_mut(),
            None,
            &other_machine.into(),
            model::machine::ManagedHostState::Ready,
            None,
            2,
        )
        .await?;
        create(txn.as_mut(), &next, &[other_machine], &other_rack).await?;
        txn.commit().await?;
        let mut txn = pool.txn_begin().await?;
        fail(
            txn.as_mut(),
            next.id,
            &RackId::new("test-rack"),
            "failed before child creation",
        )
        .await?;
        txn.commit().await?;
        let mut txn = pool.txn_begin().await?;
        assert_eq!(supersede(txn.as_mut(), next.id, machine_id).await?, 1);
        assert_eq!(restore(txn.as_mut(), next.id, machine_id).await?, 1);
        // A rejected direct request must not restore a different, superseded operation.
        assert_eq!(restore(txn.as_mut(), old.id, machine_id).await?, 0);
        txn.commit().await?;
        let all_members = find(&pool, next.id).await?;
        assert_eq!(
            all_members
                .iter()
                .find(|row| row.machine_id == other_machine)
                .unwrap()
                .state
                .0,
            FirmwareState::Queued
        );
        let reloaded: Vec<_> = all_members
            .into_iter()
            .filter(|row| row.machine_id == machine_id)
            .collect();
        assert_eq!(reloaded[0].state.0, FirmwareState::Failed);
        assert_eq!(
            reloaded[0].error.as_deref(),
            Some("failed before child creation")
        );
        Ok(())
    }
}

/// Release only the previously observed latest owner after a direct submission succeeds.
pub async fn supersede(
    txn: &mut PgConnection,
    operation_id: Uuid,
    machine_id: HostMachineId,
) -> DatabaseResult<u64> {
    let result = sqlx::query("UPDATE compute_firmware_operations SET is_latest = false WHERE operation_id = $1 AND machine_id = $2 AND is_latest")
        .bind(operation_id).bind(machine_id).execute(txn).await
        .map_err(|error| DatabaseError::query("compute_firmware_operation::supersede", error))?;
    Ok(result.rows_affected())
}

/// Restore a released owner only when no replacement owns default status.
/// This is compensation for a rejected direct submission, not hardware rollback.
pub async fn restore(
    txn: &mut PgConnection,
    operation_id: Uuid,
    machine_id: HostMachineId,
) -> DatabaseResult<u64> {
    let result = sqlx::query("UPDATE compute_firmware_operations o SET is_latest = true WHERE operation_id = $1 AND machine_id = $2 AND NOT EXISTS (SELECT 1 FROM compute_firmware_operations n WHERE n.machine_id = o.machine_id AND n.is_latest)")
        .bind(operation_id).bind(machine_id).execute(txn).await
        .map_err(|error| DatabaseError::query("compute_firmware_operation::restore", error))?;
    Ok(result.rows_affected())
}

/// Complete a deliberate no-work firmware stage; never finish a dispatched child.
pub async fn skip(
    txn: &mut PgConnection,
    operation_id: Uuid,
    rack_id: &RackId,
) -> DatabaseResult<u64> {
    let result = sqlx::query("UPDATE compute_firmware_operations SET state = $3 WHERE operation_id = $1 AND rack_id = $2 AND state = '\"Queued\"'::jsonb AND backend_job_id IS NULL AND NOT dispatch_started AND state = '\"Queued\"'::jsonb AND backend_job_id IS NULL")
        .bind(operation_id).bind(rack_id).bind(Json(FirmwareState::Completed)).execute(txn).await
        .map_err(|error| DatabaseError::query("compute_firmware_operation::skip", error))?;
    Ok(result.rows_affected())
}

/// A durable pre-dispatch marker separates a fresh no-op from lost acceptance.
pub async fn dispatch_started(
    conn: impl DbReader<'_>,
    operation_id: Uuid,
    rack_id: &RackId,
) -> DatabaseResult<bool> {
    sqlx::query_scalar("SELECT COALESCE(bool_or(dispatch_started), false) FROM compute_firmware_operations WHERE operation_id = $1 AND rack_id = $2")
        .bind(operation_id).bind(rack_id).fetch_one(conn).await
        .map_err(|error| DatabaseError::query("compute_firmware_operation::dispatch_started", error))
}

/// Claim one dispatch attempt before crossing the RMS acceptance boundary.
pub async fn begin_dispatch(
    txn: &mut PgConnection,
    operation_id: Uuid,
    rack_id: &RackId,
) -> DatabaseResult<bool> {
    let result = sqlx::query("UPDATE compute_firmware_operations SET dispatch_started = true WHERE operation_id = $1 AND rack_id = $2 AND NOT dispatch_started AND state = '\"Queued\"'::jsonb AND backend_job_id IS NULL")
        .bind(operation_id).bind(rack_id).execute(txn).await
        .map_err(|error| DatabaseError::query("compute_firmware_operation::begin_dispatch", error))?;
    Ok(result.rows_affected() != 0)
}

/// Missing acceptance handles require operator reconciliation, never successful skip or redispatch.
pub async fn uncertain(
    txn: &mut PgConnection,
    operation_id: Uuid,
    rack_id: &RackId,
) -> DatabaseResult<u64> {
    let result = sqlx::query("UPDATE compute_firmware_operations SET state = $3, error = $4 WHERE operation_id = $1 AND rack_id = $2 AND state NOT IN ('\"Completed\"'::jsonb, '\"Failed\"'::jsonb, '\"Cancelled\"'::jsonb)")
        .bind(operation_id).bind(rack_id).bind(Json(FirmwareState::Unknown))
        .bind("firmware dispatch outcome is unknown; reconcile RMS, then terminate rack maintenance before submitting a new operation")
        .execute(txn).await.map_err(|error| DatabaseError::query("compute_firmware_operation::uncertain", error))?;
    Ok(result.rows_affected())
}
