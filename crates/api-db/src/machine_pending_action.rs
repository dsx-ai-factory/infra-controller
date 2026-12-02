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
use carbide_uuid::machine::{HostMachineId, MachineId, MachineIdSubtypeTrait};
use model::machine_pending_action::{
    MachinePendingAction, MachinePendingActionActor, MachinePendingActionKind, PendingActionHost,
};
use sqlx::PgConnection;

use crate::db_read::DbReader;
use crate::{ConditionalWrite, DatabaseError, DatabaseResult};

/// Records that `kind` is owed for `host_id`, returning the outstanding row.
///
/// The action is owed for a host, and [`find_outstanding_hosts`] reads the
/// outstanding rows back as hosts, so the type keeps a DPU's ID out of them.
///
/// Re-requesting an action that is already outstanding is a no-op write that
/// preserves the original `requested_at`, so the returned timestamp is how long
/// the machine has been waiting. Requesting one that was previously completed
/// starts a new row, leaving the earlier completion in the history.
pub async fn request(
    txn: &mut PgConnection,
    host_id: &HostMachineId,
    kind: MachinePendingActionKind,
) -> DatabaseResult<MachinePendingAction> {
    // The conflict target is the partial unique index over outstanding rows, so
    // only an unfinished request collides. `kind` already equals `EXCLUDED.kind`
    // there; assigning it is the way to make this a `DO UPDATE` -- which returns
    // the existing row -- without changing any column.
    let query = format!(
        "INSERT INTO machine_pending_actions (
            machine_id,
            kind
        ) VALUES ($1, $2)
        ON CONFLICT (machine_id, kind) WHERE completed_at IS NULL DO UPDATE SET
            kind = EXCLUDED.kind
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

/// A host observation started before reading the external system. A completion
/// invalidates every observer of this host and kind, including other replicas.
pub struct PendingActionObservation {
    host_id: HostMachineId,
    kind: MachinePendingActionKind,
    token: i64,
}

/// Obtain the current observation token without holding a connection while the
/// caller checks whether the external system still needs this work.
pub async fn begin_observation(
    conn: &mut PgConnection,
    host_id: &HostMachineId,
    kind: MachinePendingActionKind,
) -> DatabaseResult<PendingActionObservation> {
    const QUERY: &str = "INSERT INTO machine_pending_action_observations (machine_id, kind)
        VALUES ($1, $2) ON CONFLICT (machine_id, kind) DO UPDATE SET kind = EXCLUDED.kind
        RETURNING token";
    let token = sqlx::query_scalar(QUERY)
        .bind(host_id)
        .bind(kind)
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))?;
    Ok(PendingActionObservation {
        host_id: *host_id,
        kind,
        token,
    })
}

/// The token was invalidated after the observation began.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservationNotCurrent;

impl PendingActionObservation {
    /// Record a positive observation. A concurrent completion either sees this
    /// request or invalidates the token first, in which case the caller must reobserve.
    pub async fn request_if_current(
        self,
        conn: &mut PgConnection,
    ) -> DatabaseResult<ConditionalWrite<MachinePendingAction, ObservationNotCurrent>> {
        const LOCK: &str = "SELECT token FROM machine_pending_action_observations
            WHERE machine_id = $1 AND kind = $2 AND token = $3 FOR UPDATE";
        let mut txn = crate::Transaction::begin_inner(conn).await?;
        let current = sqlx::query(LOCK)
            .bind(self.host_id)
            .bind(self.kind)
            .bind(self.token)
            .fetch_optional(txn.as_pgconn())
            .await
            .map_err(|e| DatabaseError::query(LOCK, e))?;
        let action = if current.is_some() {
            ConditionalWrite::Applied(request(txn.as_pgconn(), &self.host_id, self.kind).await?)
        } else {
            ConditionalWrite::NotApplied(ObservationNotCurrent)
        };
        txn.commit().await?;
        Ok(action)
    }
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

/// Marks an outstanding action as done, which callers must do only once the work
/// has actually succeeded.
///
/// Returns `true` when an outstanding row was completed. Completing work that
/// was skipped rather than finished drops the signal: nothing re-requests it
/// until the external system independently re-triggers, which it may never do.
pub async fn complete(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    kind: MachinePendingActionKind,
    actor: MachinePendingActionActor,
) -> DatabaseResult<bool> {
    const QUERY: &str = "UPDATE machine_pending_actions
        SET completed_at = statement_timestamp(), completed_by = $3
        WHERE machine_id = $1 AND kind = $2 AND completed_at IS NULL";

    const INVALIDATE: &str = "DELETE FROM machine_pending_action_observations
        WHERE machine_id = $1 AND kind = $2";
    let mut txn = crate::Transaction::begin_inner(txn).await?;
    // Provisioning can release the hold before its first pending row is written.
    // A separate UPDATE gets a fresh snapshot after waiting for an in-flight writer.
    sqlx::query(INVALIDATE)
        .bind(machine_id)
        .bind(kind)
        .execute(txn.as_pgconn())
        .await
        .map_err(|e| DatabaseError::query(INVALIDATE, e))?;
    let result = sqlx::query(QUERY)
        .bind(machine_id)
        .bind(kind)
        .bind(actor)
        .execute(txn.as_pgconn())
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))?;
    txn.commit().await?;
    Ok(result.rows_affected() > 0)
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
        complete, find_all_for_machine, find_outstanding_by_machine_ids,
        find_outstanding_machine_ids, is_outstanding,
    };
    use crate::ConditionalWrite::{Applied, NotApplied};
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

        assert!(complete(txn.as_mut(), &by_carbide, DPU_SERVICE_SYNC, AUTOMATIC).await?);
        assert!(
            complete(
                txn.as_mut(),
                &by_operator,
                DPU_SERVICE_SYNC,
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
        assert!(complete(txn.as_mut(), &already_done, DPU_SERVICE_SYNC, AUTOMATIC).await?);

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
    async fn re_requesting_outstanding_work_preserves_the_original_request_time(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = machine_id(1);
        seed_machine(txn.as_mut(), &machine_id).await?;

        let first = request(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC).await?;
        let repeated = request(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC).await?;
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
    async fn a_late_hold_observation_cannot_reopen_completed_work(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine = machine_id(1);
        seed_machine(txn.as_mut(), &machine).await?;
        let host = HostMachineId::try_from(&machine)?;
        let first = super::begin_observation(txn.as_mut(), &host, DPU_SERVICE_SYNC).await?;
        let late = super::begin_observation(txn.as_mut(), &host, DPU_SERVICE_SYNC).await?;
        assert!(matches!(
            first.request_if_current(txn.as_mut()).await?,
            Applied(_)
        ));
        assert!(complete(txn.as_mut(), &machine, DPU_SERVICE_SYNC, AUTOMATIC).await?);
        let next = super::begin_observation(txn.as_mut(), &host, DPU_SERVICE_SYNC).await?;
        assert!(matches!(
            late.request_if_current(txn.as_mut()).await?,
            NotApplied(super::ObservationNotCurrent)
        ));
        let history = find_all_for_machine(txn.as_mut(), &machine).await?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].completed_by, Some(AUTOMATIC));
        assert!(matches!(
            next.request_if_current(txn.as_mut()).await?,
            Applied(_)
        ));
        assert!(is_outstanding(txn.as_mut(), &machine, DPU_SERVICE_SYNC).await?);
        Ok(())
    }

    #[crate::sqlx_test]
    async fn completion_sees_a_request_that_commits_while_it_waits(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let machine = machine_id(1);
        let host = HostMachineId::try_from(&machine)?;
        let mut conn = pool.acquire().await?;
        seed_machine(&mut conn, &machine).await?;
        let observation = super::begin_observation(&mut conn, &host, DPU_SERVICE_SYNC).await?;

        let mut writer = pool.txn_begin().await?;
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(writer.as_mut())
            .await?;
        assert!(matches!(
            observation.request_if_current(writer.as_mut()).await?,
            Applied(_)
        ));

        let mut reader = crate::db_read::PgPoolReader::from(pool.clone());
        let release = complete(&mut conn, &machine, DPU_SERVICE_SYNC, AUTOMATIC);
        tokio::pin!(release);
        tokio::select! {
            result = &mut release => panic!("completion skipped the in-flight writer: {result:?}"),
            _ = crate::test_support::postgres::wait_for_blocked_query(
                &mut reader, pid, "DELETE FROM machine_pending_action_observations",
            ) => {}
        }
        writer.commit().await?;
        assert!(release.await?);
        let history = find_all_for_machine(&pool, &machine).await?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].completed_by, Some(AUTOMATIC));
        Ok(())
    }

    #[crate::sqlx_test]
    async fn releasing_before_the_first_request_invalidates_the_observation(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine = machine_id(1);
        seed_machine(txn.as_mut(), &machine).await?;
        let host = HostMachineId::try_from(&machine)?;
        let observation = super::begin_observation(txn.as_mut(), &host, DPU_SERVICE_SYNC).await?;
        assert!(!complete(txn.as_mut(), &machine, DPU_SERVICE_SYNC, AUTOMATIC).await?);
        assert!(matches!(
            observation.request_if_current(txn.as_mut()).await?,
            NotApplied(super::ObservationNotCurrent)
        ));
        assert!(
            find_all_for_machine(txn.as_mut(), &machine)
                .await?
                .is_empty()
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
            !complete(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC, AUTOMATIC).await?,
            "completing work that was never requested must not invent a record"
        );

        let requested = request(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC).await?;
        assert!(complete(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC, AUTOMATIC).await?);
        assert!(!is_outstanding(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC).await?);
        assert!(
            !complete(txn.as_mut(), &machine_id, DPU_SERVICE_SYNC, AUTOMATIC).await?,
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
        assert!(complete(txn.as_mut(), &quiet, DPU_SERVICE_SYNC, AUTOMATIC).await?);

        for _ in 0..25 {
            request(txn.as_mut(), &busy, DPU_SERVICE_SYNC).await?;
            assert!(complete(txn.as_mut(), &busy, DPU_SERVICE_SYNC, AUTOMATIC).await?);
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
