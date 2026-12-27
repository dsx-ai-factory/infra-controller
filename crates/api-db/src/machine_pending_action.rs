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

//! Durable markers for work carbide still owes an external system per machine,
//! and a bounded history of the work already done.

use carbide_uuid::DbTable;
use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::{HostMachineId, MachineId, MachineIdSubtypeTrait};
use model::machine_pending_action::{
    MachinePendingAction, MachinePendingActionActor, MachinePendingActionKind, PendingActionHost,
};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

/// Records that `kind` is owed for `host_id`, returning the outstanding row.
///
/// The action is owed for a host, and [`find_outstanding_hosts`] reads the
/// outstanding rows back as hosts, so the type keeps a DPU's ID out of them.
///
/// Re-requesting outstanding work preserves its original `requested_at` and
/// invalidates any release attempt that observed the previous hold.
/// Requesting previously completed work starts a new row.
pub async fn request(
    txn: &mut PgConnection,
    host_id: &HostMachineId,
    kind: MachinePendingActionKind,
) -> DatabaseResult<MachinePendingAction> {
    // A repeated watcher notification can describe a new hold. Its claimant
    // must observe Kubernetes again before completing this outstanding row.
    let query = format!(
        "INSERT INTO machine_pending_actions (
            machine_id,
            kind
        ) VALUES ($1, $2)
        ON CONFLICT (machine_id, kind) WHERE completed_at IS NULL DO UPDATE SET
            release_attempt = NULL
        RETURNING {}",
        MachinePendingAction::db_table_columns(),
    );

    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(host_id)
        .bind(kind)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

/// Returns whether `kind` is still owed for `machine_id`.
pub async fn is_outstanding(
    db: impl DbReader<'_>,
    machine_id: &MachineId,
    kind: MachinePendingActionKind,
) -> DatabaseResult<bool> {
    const QUERY: &str = "SELECT EXISTS(
        SELECT 1
        FROM machine_pending_actions
        WHERE machine_id = $1 AND kind = $2 AND completed_at IS NULL
    )";

    sqlx::query_scalar(QUERY)
        .bind(machine_id)
        .bind(kind)
        .fetch_one(db)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))
}

/// Claim the outstanding service sync before observing its Kubernetes hold.
/// A retry replaces an abandoned or competing attempt. No row means no work.
/// A busy row returns a lock error so provisioning can continue its own release.
///
/// # Arguments
/// * `conn` - Writer for the claim, which must commit before the external read.
/// * `host` - Host whose pending service sync the caller will reconcile.
pub async fn claim_dpu_service_sync(
    conn: &mut PgConnection,
    host: &HostMachineId,
) -> DatabaseResult<Option<Uuid>> {
    const QUERY: &str = "UPDATE machine_pending_actions SET release_attempt = $3
        WHERE id = (
            SELECT id FROM machine_pending_actions
            WHERE machine_id = $1 AND kind = $2 AND completed_at IS NULL
            FOR NO KEY UPDATE NOWAIT
        )
        RETURNING release_attempt";
    sqlx::query_scalar(QUERY)
        .bind(host)
        .bind(MachinePendingActionKind::DpuServiceSync)
        .bind(Uuid::new_v4())
        .fetch_optional(conn)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))
}

/// Current host ownership for a claimed DPF hold release.
#[derive(sqlx::FromRow)]
pub struct DpuServiceSyncRelease {
    /// Current tenant whose consent would be needed to disrupt the host.
    pub instance: Option<InstanceId>,
    /// Idle NIC maintenance retains its reservation through rediscovery.
    pub idle_nic_update_started: bool,
}

/// Recheck the release claim and host ownership after observing the hold.
/// A replaced claim or completed action returns `None`.
///
/// # Arguments
/// * `db` - Reader for committed claims and host state.
/// * `host` - Host whose hold and DPU currency were checked.
/// * `attempt` - Claim acquired before the Kubernetes observation.
pub async fn dpu_service_sync_release(
    db: impl DbReader<'_>,
    host: &HostMachineId,
    attempt: Uuid,
) -> DatabaseResult<Option<DpuServiceSyncRelease>> {
    const QUERY: &str = "SELECT i.id AS instance,
        COALESCE(m.nic_firmware_baseline->'idle_update'->>'state' = 'started', false)
            AS idle_nic_update_started
        FROM machine_pending_actions a
        JOIN machines m ON m.id = a.machine_id
        LEFT JOIN instances i ON i.machine_id = a.machine_id
        WHERE a.machine_id = $1 AND a.kind = $2 AND a.release_attempt = $3
            AND a.completed_at IS NULL";
    sqlx::query_as(QUERY)
        .bind(host)
        .bind(MachinePendingActionKind::DpuServiceSync)
        .bind(attempt)
        .fetch_optional(db)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))
}

/// Retire the service sync after Kubernetes confirms the observed hold is released.
/// A later claim, a new watcher notification, or a completed action returns `false`.
///
/// # Arguments
/// * `conn` - Writer for the completion and its history.
/// * `host` - Host whose hold was released.
/// * `attempt` - Claim for the completed release.
/// * `actor` - Initiator recorded in the history.
pub async fn complete_dpu_service_sync(
    conn: &mut PgConnection,
    host: &HostMachineId,
    attempt: Uuid,
    actor: MachinePendingActionActor,
) -> DatabaseResult<bool> {
    const QUERY: &str = "UPDATE machine_pending_actions
        SET completed_at = statement_timestamp(), completed_by = $4, release_attempt = NULL
        WHERE machine_id = $1 AND kind = $2 AND release_attempt = $3 AND completed_at IS NULL";

    sqlx::query(QUERY)
        .bind(host)
        .bind(MachinePendingActionKind::DpuServiceSync)
        .bind(attempt)
        .bind(actor)
        .execute(conn)
        .await
        .map(|result| result.rows_affected() > 0)
        .map_err(|e| DatabaseError::query(QUERY, e))
}

/// Credit provisioning for a released hold only while its notification claim is current.
/// A busy notification returns a lock error immediately and stays available for another
/// claim. A superseded claim leaves the newer action alone.
///
/// # Arguments
/// * `pool` - Pool for the standalone completion after the Kubernetes release.
/// * `host` - Host whose provisioning controller released the hold.
/// * `attempt` - Notification claim acquired before the release.
pub async fn try_complete_provisioning_sync(
    pool: &PgPool,
    host: &HostMachineId,
    attempt: Uuid,
) -> DatabaseResult<()> {
    const QUERY: &str = "UPDATE machine_pending_actions
        SET completed_at = statement_timestamp(), completed_by = $4, release_attempt = NULL
        WHERE id = (
            SELECT id FROM machine_pending_actions
            WHERE machine_id = $1 AND kind = $2 AND release_attempt = $3 AND completed_at IS NULL
            FOR NO KEY UPDATE NOWAIT
        )";
    sqlx::query(QUERY)
        .bind(host)
        .bind(MachinePendingActionKind::DpuServiceSync)
        .bind(attempt)
        .bind(MachinePendingActionActor::Automatic)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::query(QUERY, error))
}

/// Returns the machines with an outstanding action of `kind`, longest wait
/// first.
///
/// Ids only: this is the worklist an operator releases from, and a fleet-wide
/// rollout can leave every host on it at once. Callers fetch the detail for a
/// bounded slice with [`find_outstanding_by_machine_ids`], the same way every
/// other find-then-fetch pair in the API works.
pub async fn find_outstanding_machine_ids(
    db: impl DbReader<'_>,
    kind: MachinePendingActionKind,
) -> DatabaseResult<Vec<MachineId>> {
    const QUERY: &str = "SELECT machine_id
    FROM machine_pending_actions
    WHERE kind = $1 AND completed_at IS NULL
    ORDER BY requested_at ASC, machine_id ASC";

    sqlx::query_scalar(QUERY)
        .bind(kind)
        .fetch_all(db)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))
}

/// The outstanding action of `kind` for each of `machine_ids`, longest wait
/// first.
///
/// A machine with nothing owed simply does not appear, so a caller can pass ids
/// from a worklist that has since been partly drained.
pub async fn find_outstanding_by_machine_ids(
    db: impl DbReader<'_>,
    kind: MachinePendingActionKind,
    machine_ids: &[impl MachineIdSubtypeTrait],
) -> DatabaseResult<Vec<MachinePendingAction>> {
    let query = format!(
        "SELECT {}
        FROM machine_pending_actions
        WHERE kind = $1 AND completed_at IS NULL AND machine_id = ANY($2)
        ORDER BY requested_at ASC, machine_id ASC",
        MachinePendingAction::db_table_columns(),
    );

    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(kind)
        .bind(machine_ids)
        .fetch_all(db)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

/// Returns every host with an outstanding action of `kind`, with its managed
/// state and whether an instance is allocated on it.
///
/// One statement for the whole fleet, for callers that summarize rather than
/// page. Only the outstanding rows are read, which their partial index covers,
/// so the cost follows the number of waiting hosts and not the size of the
/// fleet or of the retained history. A host has at most one outstanding action
/// of a kind, so the result is bounded by the number of hosts.
pub async fn find_outstanding_hosts(
    db: impl DbReader<'_>,
    kind: MachinePendingActionKind,
) -> DatabaseResult<Vec<PendingActionHost>> {
    // `instances.machine_id` is unique, so the join cannot repeat a host.
    const QUERY: &str = "SELECT
        a.machine_id,
        a.requested_at,
        m.controller_state,
        m.controller_state_version,
        i.machine_id IS NOT NULL AS has_instance
    FROM machine_pending_actions a
    INNER JOIN machines m ON m.id = a.machine_id
    LEFT JOIN instances i ON i.machine_id = a.machine_id
    WHERE a.kind = $1 AND a.completed_at IS NULL";

    sqlx::query_as(QUERY)
        .bind(kind)
        .fetch_all(db)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))
}

/// Returns a machine's actions, newest first.
///
/// Any outstanding action sorts first, followed by the retained completions.
/// History is capped per machine by the database, so this is bounded.
pub async fn find_all_for_machine(
    db: impl DbReader<'_>,
    machine_id: &MachineId,
) -> DatabaseResult<Vec<MachinePendingAction>> {
    let query = format!(
        "SELECT {}
        FROM machine_pending_actions
        WHERE machine_id = $1
        ORDER BY id DESC",
        MachinePendingAction::db_table_columns(),
    );

    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(machine_id)
        .fetch_all(db)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

#[cfg(test)]
mod tests {
    use carbide_uuid::machine::{HostMachineId, MachineId, MachineIdSource, MachineType};
    use model::machine_pending_action::{
        MachinePendingAction, MachinePendingActionActor, MachinePendingActionKind,
    };
    use sqlx::{PgConnection, PgPool};

    use super::{
        claim_dpu_service_sync, complete_dpu_service_sync, dpu_service_sync_release,
        find_all_for_machine, find_outstanding_by_machine_ids, find_outstanding_machine_ids,
        is_outstanding,
    };
    use crate::{DatabaseResult, TransactionVending as _};

    const DPU_SERVICE_SYNC: MachinePendingActionKind = MachinePendingActionKind::DpuServiceSync;
    const AUTOMATIC: MachinePendingActionActor = MachinePendingActionActor::Automatic;

    fn machine_id(marker: u8) -> MachineId {
        let mut hardware_id = [0u8; 32];
        hardware_id[0] = marker;
        MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            hardware_id,
            MachineType::Host,
        )
    }

    /// [`super::request`] for a machine these tests name by its plain ID. Every
    /// machine they create is a host.
    async fn request(
        txn: &mut PgConnection,
        machine_id: &MachineId,
        kind: MachinePendingActionKind,
    ) -> DatabaseResult<MachinePendingAction> {
        let host_id = HostMachineId::try_from(machine_id).expect("test machines are hosts");
        super::request(txn, &host_id, kind).await
    }

    /// Finish the pending service sync for tests that exercise its history.
    async fn finish_sync(
        conn: &mut PgConnection,
        machine_id: &MachineId,
        actor: MachinePendingActionActor,
    ) -> DatabaseResult<bool> {
        let host = HostMachineId::try_from(machine_id).expect("test machines are hosts");
        let Some(attempt) = claim_dpu_service_sync(conn, &host).await? else {
            return Ok(false);
        };
        complete_dpu_service_sync(conn, &host, attempt, actor).await
    }

    async fn seed_machine(
        txn: &mut PgConnection,
        machine_id: &MachineId,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"INSERT INTO machines (id, dpf)
               VALUES ($1, '{"enabled": false, "used_for_ingestion": false}'::jsonb)"#,
        )
        .bind(machine_id)
        .execute(txn)
        .await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn requests_are_scoped_to_one_machine(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let requested = machine_id(1);
        let untouched = machine_id(2);
        seed_machine(txn.as_mut(), &requested).await?;
        seed_machine(txn.as_mut(), &untouched).await?;

        assert!(!is_outstanding(txn.as_mut(), &requested, DPU_SERVICE_SYNC).await?);

        let action = request(txn.as_mut(), &requested, DPU_SERVICE_SYNC).await?;
        assert_eq!(action.machine_id, requested);
        assert_eq!(action.kind, DPU_SERVICE_SYNC);
        assert!(action.is_outstanding());

        assert!(is_outstanding(txn.as_mut(), &requested, DPU_SERVICE_SYNC).await?);
        assert!(!is_outstanding(txn.as_mut(), &untouched, DPU_SERVICE_SYNC).await?);
        assert!(
            find_all_for_machine(txn.as_mut(), &untouched)
                .await?
                .is_empty()
        );

        Ok(())
    }

    /// Carbide releasing a hold on its own and an operator releasing one by hand
    /// both complete the same row, so the history has to say which happened.
    #[crate::sqlx_test]
    async fn a_completion_records_who_performed_it(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let by_carbide = machine_id(1);
        let by_operator = machine_id(2);
        for id in [&by_carbide, &by_operator] {
            seed_machine(txn.as_mut(), id).await?;
            request(txn.as_mut(), id, DPU_SERVICE_SYNC).await?;
        }

        assert!(finish_sync(txn.as_mut(), &by_carbide, AUTOMATIC).await?);
        let host = HostMachineId::try_from(by_operator).expect("test machine is a host");
        let earlier = claim_dpu_service_sync(txn.as_mut(), &host).await?.unwrap();
        let operator = claim_dpu_service_sync(txn.as_mut(), &host).await?.unwrap();
        // The automatic caller can finish its external request after an
        // operator has claimed the release but before the operator records it.
        assert!(!complete_dpu_service_sync(txn.as_mut(), &host, earlier, AUTOMATIC).await?);
        assert!(
            complete_dpu_service_sync(
                txn.as_mut(),
                &host,
                operator,
                MachinePendingActionActor::AdminCli
            )
            .await?
        );

        for (id, expected) in [
            (&by_carbide, MachinePendingActionActor::Automatic),
            (&by_operator, MachinePendingActionActor::AdminCli),
        ] {
            let history = find_all_for_machine(txn.as_mut(), id).await?;
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].completed_by, Some(expected));
        }

        Ok(())
    }

    /// The operator worklist: only machines still owed work, longest wait first,
    /// so the list reads as a queue rather than an arbitrary set.
    #[crate::sqlx_test]
    async fn the_worklist_holds_only_outstanding_actions_longest_wait_first(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        assert!(
            find_outstanding_machine_ids(txn.as_mut(), DPU_SERVICE_SYNC)
                .await?
                .is_empty()
        );

        let waiting_longest = machine_id(1);
        let waiting_recently = machine_id(2);
        let already_done = machine_id(3);
        for id in [&waiting_longest, &waiting_recently, &already_done] {
            seed_machine(txn.as_mut(), id).await?;
        }

        // Requested in order, so `requested_at` orders them.
        for id in [&waiting_longest, &waiting_recently, &already_done] {
            request(txn.as_mut(), id, DPU_SERVICE_SYNC).await?;
        }
        assert!(finish_sync(txn.as_mut(), &already_done, AUTOMATIC).await?);

        assert_eq!(
            find_outstanding_machine_ids(txn.as_mut(), DPU_SERVICE_SYNC).await?,
            vec![waiting_longest, waiting_recently],
            "a completed action is no longer owed and must not appear on the worklist"
        );

        // Fetching detail for a slice of the worklist, as a paging caller does.
        let detail =
            find_outstanding_by_machine_ids(txn.as_mut(), DPU_SERVICE_SYNC, &[waiting_recently])
                .await?;
        assert_eq!(detail.len(), 1);
        assert_eq!(detail[0].machine_id, waiting_recently);
        assert!(
            find_outstanding_by_machine_ids(txn.as_mut(), DPU_SERVICE_SYNC, &[already_done])
                .await?
                .is_empty(),
            "a machine drained since the worklist was read simply drops out"
        );

        Ok(())
    }

    #[crate::sqlx_test]
    async fn a_new_watcher_notification_invalidates_the_release_and_preserves_the_wait(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = machine_id(1);
        seed_machine(txn.as_mut(), &machine_id).await?;

        let host = HostMachineId::try_from(machine_id).expect("test machine is a host");
        let first = request(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC).await?;
        let old_attempt = claim_dpu_service_sync(txn.as_mut(), &host).await?.unwrap();
        // The watcher can report a newly created hold while the previous
        // attempt is still waiting for Kubernetes to return.
        let repeated = request(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC).await?;
        assert!(
            dpu_service_sync_release(txn.as_mut(), &host, old_attempt)
                .await?
                .is_none()
        );
        assert!(!complete_dpu_service_sync(txn.as_mut(), &host, old_attempt, AUTOMATIC).await?);
        assert_eq!(
            repeated, first,
            "a re-request must not restart the pending clock or queue a duplicate"
        );
        assert_eq!(
            find_all_for_machine(txn.as_mut(), &machine_id).await?.len(),
            1
        );

        Ok(())
    }

    #[crate::sqlx_test]
    async fn completing_retains_the_record_and_reopens_the_slot(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = machine_id(1);
        seed_machine(txn.as_mut(), &machine_id).await?;

        assert!(
            !finish_sync(txn.as_mut(), &machine_id, AUTOMATIC).await?,
            "completing work that was never requested must not invent a record"
        );

        let requested = request(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC).await?;
        assert!(finish_sync(txn.as_mut(), &machine_id, AUTOMATIC).await?);
        assert!(!is_outstanding(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC).await?);
        assert!(
            !finish_sync(txn.as_mut(), &machine_id, AUTOMATIC).await?,
            "completion is not repeatable"
        );

        let history = find_all_for_machine(txn.as_mut(), &machine_id).await?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].requested_at, requested.requested_at);
        assert!(history[0].completed_at.is_some());

        // A later request is a new wait, and does not disturb the completed row.
        let second = request(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC).await?;
        assert!(second.is_outstanding());
        let history = find_all_for_machine(txn.as_mut(), &machine_id).await?;
        assert_eq!(history.len(), 2);
        assert!(history[0].is_outstanding(), "newest first");
        assert!(history[1].completed_at.is_some());

        Ok(())
    }

    #[crate::sqlx_test]
    async fn history_is_capped_per_machine_without_evicting_outstanding_work(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let busy = machine_id(1);
        let quiet = machine_id(2);
        seed_machine(txn.as_mut(), &busy).await?;
        seed_machine(txn.as_mut(), &quiet).await?;

        let quiet_first = request(txn.as_mut(), &quiet, DPU_SERVICE_SYNC).await?;
        assert!(finish_sync(txn.as_mut(), &quiet, AUTOMATIC).await?);

        for _ in 0..25 {
            request(txn.as_mut(), &busy, DPU_SERVICE_SYNC).await?;
            assert!(finish_sync(txn.as_mut(), &busy, AUTOMATIC).await?);
        }
        // Outstanding again, on top of an already-full history.
        let outstanding = request(txn.as_mut(), &busy, DPU_SERVICE_SYNC).await?;

        let history = find_all_for_machine(txn.as_mut(), &busy).await?;
        assert_eq!(history.len(), 21, "20 completions plus the outstanding row");
        assert_eq!(
            history
                .iter()
                .filter(|action| action.is_outstanding())
                .count(),
            1
        );
        assert_eq!(history[0].requested_at, outstanding.requested_at);
        assert!(
            is_outstanding(txn.as_mut(), &busy, DPU_SERVICE_SYNC).await?,
            "retention must never evict the outstanding marker"
        );

        // Trimming one machine's history leaves another machine's alone.
        let quiet_history = find_all_for_machine(txn.as_mut(), &quiet).await?;
        assert_eq!(quiet_history.len(), 1);
        assert_eq!(quiet_history[0].requested_at, quiet_first.requested_at);

        Ok(())
    }

    #[crate::sqlx_test]
    async fn deleting_the_machine_clears_its_actions(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = machine_id(1);
        seed_machine(txn.as_mut(), &machine_id).await?;
        request(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC).await?;

        // The FK cascades, which is why `cleanup_machine_by_id` needs no entry
        // for this table.
        sqlx::query("DELETE FROM machines WHERE id = $1")
            .bind(machine_id)
            .execute(txn.as_mut())
            .await?;
        assert!(
            find_all_for_machine(txn.as_mut(), &machine_id)
                .await?
                .is_empty()
        );

        Ok(())
    }
}
