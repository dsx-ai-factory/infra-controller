// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Idle NIC requests that share the existing host firmware record.

use std::collections::HashSet;

use carbide_uuid::machine::HostMachineId;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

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

/// Return reserved maintenance windows, including time between DPU completion
/// and the following NIC operation. Pending Ready requests consume no slot.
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
