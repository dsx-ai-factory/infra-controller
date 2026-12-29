// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Idle NIC requests that share the existing host firmware record.

use std::collections::HashSet;

use carbide_uuid::machine::HostMachineId;
use chrono::{DateTime, Utc};
use config_version::ConfigVersion;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::machine::ManagedHostState;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine_pending_action::MachinePendingActionActor;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

/// Saved idle maintenance request and controller progress on the host row.
#[derive(sqlx::FromRow)]
pub struct IdleRequest {
    /// Existing request, cleared on completion, withdrawal, or a check that finds the NICs current.
    #[sqlx(json(nullable))]
    pub idle_update: Option<NicFirmwareIdleUpdate>,
    /// Recorded request source. A saved request without a source was queued automatically.
    pub requested_by: Option<MachinePendingActionActor>,
    /// Original queue time when recorded. Older reservations can lack this timestamp.
    pub requested_at: Option<DateTime<Utc>>,
    /// Database time of reservation if that transition was recorded.
    pub started_at: Option<DateTime<Utc>>,
    /// Host state, including the active NIC operation when present.
    #[sqlx(json)]
    pub host_state: ManagedHostState,
    /// Outcome of the most recent host controller iteration.
    #[sqlx(json(nullable))]
    pub state_reason: Option<PersistentStateHandlerOutcome>,
}

/// Read the idle request and host state in one snapshot for a status poll.
///
/// # Arguments
/// * `db` - The caller's snapshot or the transaction that queued the request.
/// * `host` - Host to inspect. A missing host returns `None`.
pub async fn read_request(
    db: impl DbReader<'_>,
    host: HostMachineId,
) -> DatabaseResult<Option<IdleRequest>> {
    let query = "SELECT NULLIF(nic_firmware_baseline->'idle_update', 'null'::jsonb) AS idle_update,
                        nic_firmware_idle_requested_by AS requested_by,
                        nic_firmware_idle_requested_at AS requested_at,
                        nic_firmware_idle_started_at AS started_at,
                        controller_state AS host_state,
                        NULLIF(controller_state_outcome, 'null'::jsonb) AS state_reason
                 FROM machines WHERE id = $1";
    sqlx::query_as(query)
        .bind(host)
        .fetch_optional(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Mark a newly queued idle request as operator work. The update fails when
/// the transaction has no Pending request for this host.
///
/// # Arguments
/// * `txn` - Transaction that locked the host and created its Pending request.
/// * `host` - Host whose new request is awaiting attribution.
pub async fn mark_operator_request(
    txn: &mut crate::Transaction<'_>,
    host: HostMachineId,
) -> DatabaseResult<()> {
    let query = "UPDATE machines SET nic_firmware_idle_requested_by = $2
                 WHERE id = $1 AND nic_firmware_baseline #>> '{idle_update,state}' = 'pending'
                 RETURNING id";
    sqlx::query(query)
        .bind(host)
        .bind(MachinePendingActionActor::AdminCli)
        .fetch_one(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// Lock the previously observed Ready revision before saving a wait reason.
/// A busy, missing or changed host is skipped, leaving its current request intact.
///
/// # Arguments
/// * `txn` - Transaction holding the host's state history lock.
/// * `host` - Host that produced the wait reason.
/// * `revision` - Ready revision observed when the reason was determined.
pub async fn try_lock_ready_revision(
    txn: &mut crate::Transaction<'_>,
    host: HostMachineId,
    revision: ConfigVersion,
) -> DatabaseResult<bool> {
    let query = "SELECT id FROM machines WHERE id = $1 AND controller_state_version = $2
                 AND controller_state->>'state' = 'ready' FOR UPDATE SKIP LOCKED";
    sqlx::query_scalar::<_, HostMachineId>(query)
        .bind(host)
        .bind(revision)
        .fetch_optional(txn.as_mut())
        .await
        .map(|row| row.is_some())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Withdraw unreserved requests after allocation wins the host row locks.
/// The caller holds every supplied machine row through its allocation commit.
/// Other approvals, writes and already-started maintenance are preserved.
///
/// # Arguments
/// * `txn` - Allocation transaction holding the supplied machine rows.
/// * `hosts` - Hosts committed to the new allocation.
pub async fn withdraw_pending(
    txn: &mut crate::Transaction<'_>,
    hosts: &[HostMachineId],
) -> DatabaseResult<()> {
    let query = "UPDATE machines SET nic_firmware_baseline = nic_firmware_baseline - 'idle_update'
                 WHERE id = ANY($1) AND nic_firmware_baseline->'idle_update'->>'state' = 'pending'";
    sqlx::query(query)
        .bind(hosts)
        .execute(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// Return NIC updates that still reserve their host, including rediscovery
/// and boot configuration after flashing. Pending Ready requests consume no slot.
///
/// # Arguments
/// * `db` - Reader for the maintenance records counted by the update manager.
pub async fn in_progress(db: impl DbReader<'_>) -> DatabaseResult<HashSet<HostMachineId>> {
    let query =
        "SELECT id FROM machines WHERE nic_firmware_baseline->'idle_update'->>'state' = 'started'";
    Ok(sqlx::query_scalar(query)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?
        .into_iter()
        .collect())
}

/// Find unreserved requests so a manager pass can withdraw hosts that stopped
/// being eligible even if they no longer appear in its Ready snapshot set.
///
/// # Arguments
/// * `db` - Reader for pending requests, including hosts outside the Ready snapshot.
pub async fn pending_hosts(db: impl DbReader<'_>) -> DatabaseResult<HashSet<HostMachineId>> {
    let query =
        "SELECT id FROM machines WHERE nic_firmware_baseline->'idle_update'->>'state' = 'pending'";
    Ok(sqlx::query_scalar(query)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?
        .into_iter()
        .collect())
}

#[cfg(test)]
mod tests;
