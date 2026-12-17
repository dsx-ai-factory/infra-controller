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

//! Database access methods used in the StateController framework

use ::db::TransactionVending;
use db::work_lock_manager::{AcquireLockError, WorkLockManagerHandle};
use db::{BIND_LIMIT, DatabaseError};
use sqlx::PgConnection;

use crate::controller::{
    ControllerIteration, ControllerIterationId, LockedControllerIteration, QueuedObject,
};
use crate::io::StateControllerIO;

/// Inserts a new entry into the iteration table
async fn create_iteration(
    txn: &mut PgConnection,
    table_id: &str,
) -> Result<ControllerIteration, DatabaseError> {
    let mut query = sqlx::QueryBuilder::new("INSERT INTO ");
    query.push(table_id);
    query.push(" DEFAULT VALUES RETURNING id, started_at");
    query
        .build_query_as::<ControllerIteration>()
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::new("ControllerIteration::insert", e))
}

/// Loads the given amount iterations, starting by the newest iteration
#[cfg(any(test, feature = "test-support"))]
pub async fn fetch_iterations(
    txn: &mut PgConnection,
    table_id: &str,
    limit: Option<usize>,
) -> Result<Vec<ControllerIteration>, DatabaseError> {
    let mut query = sqlx::QueryBuilder::new("SELECT id, started_at FROM ");
    query.push(table_id);
    query.push(" ORDER BY id DESC");
    if let Some(limit) = limit {
        query.push(" LIMIT ");
        query.push_bind(limit as i64);
    }
    query
        .build_query_as::<ControllerIteration>()
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("ControllerIteration::fetch_iterations", e))
}

/// Deletes entries from the iteration table that are no longer required in order
/// to cap the maximum length of the table. By default 10 entries are retained.
/// The minimum amount required is 2 (current iteration and last iteration that is
/// still in progress).
pub async fn delete_old_iterations(
    txn: &mut PgConnection,
    table_id: &str,
    current_iteration_id: ControllerIterationId,
) -> Result<(), DatabaseError> {
    /// Iterations to retain
    const NUM_RETAINED: u64 = 10;

    let last_retained = (current_iteration_id.0 as u64).saturating_sub(NUM_RETAINED) + 1;

    let mut query = sqlx::QueryBuilder::new("DELETE FROM ");
    query.push(table_id);
    query.push(" WHERE id < ");
    query.push_bind(last_retained as i64);
    query
        .build()
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::new("ControllerIteration::delete_old_iterations", e))?;

    Ok(())
}

/// Acquires a work lock for iteration_table and creates a new entry in it, returning the ControllerIteration
/// along with the WorkLock.
pub async fn lock_and_start_iteration(
    transactions: &impl TransactionVending,
    work_lock_manager_handle: &WorkLockManagerHandle,
    table_id: &str,
) -> Result<LockedControllerIteration, LockIterationTableError> {
    let work_lock = work_lock_manager_handle
        .try_acquire_lock(format!("lock_iteration::{table_id}"))
        .await?;
    let mut txn = transactions.txn_begin().await?;
    let iteration_data = create_iteration(&mut txn, table_id).await?;
    delete_old_iterations(&mut txn, table_id, iteration_data.id).await?;
    txn.commit().await?;
    Ok(LockedControllerIteration {
        iteration_data,
        _work_lock: work_lock,
    })
}

#[derive(thiserror::Error, Debug)]
pub enum LockIterationTableError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error(transparent)]
    AcquireLock(#[from] AcquireLockError),
}

/// Enqueues object IDs for processing into the queued objects table with name `table_id`
/// If the object is enqueued, then keep the current entry. That guarantees that the object will be processed
/// with the oldest possible run id and that the processed_by field won't get lost.
pub async fn queue_objects(
    txn: &mut PgConnection,
    table_id: &str,
    queued_objects: &[String],
) -> Result<usize, DatabaseError> {
    // Object IDs need to be sorted in order to avoid a deadlock on concurrent calls to this
    // method.
    // If the object IDs would not be sorted and e.g.
    // - client 1 inserts "A", "B", "C"
    // - client 2 inserts "C", "B", "A"
    // then it is possible that
    // - the first DB transaction acquires a lock on row "A", and "B"
    // - the second DB transaction acquires a lock on row "B" and "C"
    // - the first DB transcation would wait forever to acquire the lock on "C"
    // - the second DB transaction would wait forever to acquire the lock on "B"
    //
    // An alternative to this would be to require the caller to present the
    // objects in stable order - however this would require a common understanding
    // of sort order across all callers.
    let mut sorted = queued_objects.to_vec();
    sorted.sort();
    // Make sure we are not running into the BIND_LIMIT
    // The theoretical limit would be BIND_LIMIT
    // However shorter transactions are ok here - we still queue 1k objects
    // per chunk
    const OBJECTS_PER_QUERY: usize = BIND_LIMIT / 32;

    let mut num_enqueued = 0;

    for queued_objects in sorted.chunks(OBJECTS_PER_QUERY) {
        let mut builder = sqlx::QueryBuilder::new("INSERT INTO ");
        builder.push(table_id);
        builder.push("(object_id)");

        builder.push_values(queued_objects, |mut b, object_id| {
            b.push_bind(object_id);
        });

        builder.push("ON CONFLICT (object_id) DO NOTHING");
        let query = builder.build();

        let result = query
            .execute(&mut *txn)
            .await
            .map_err(|e| DatabaseError::new("StateController::queue_object", e))?;
        num_enqueued += result.rows_affected() as usize;
    }

    Ok(num_enqueued)
}

/// Hold an unclaimed queue entry so a controller cannot start handling the
/// object before the caller commits. A missing entry is queued on commit.
/// An active processor or a competing enqueue returns false. A locked entry
/// returns a lock error and a concurrent insertion can wait up to the caller's
/// statement timeout.
///
/// # Arguments
/// * `txn` - Transaction that must finish changing the object before a processor claims it.
/// * `object_id` - Object whose controller handler must be idle.
pub async fn try_lock_idle_object<IO: StateControllerIO>(
    txn: &mut ::db::Transaction<'_>,
    object_id: &IO::ObjectId,
) -> Result<bool, DatabaseError> {
    let table = IO::DB_QUEUED_OBJECTS_TABLE_NAME;
    let id = object_id.to_string();
    let mut query = sqlx::QueryBuilder::new("SELECT processed_by IS NULL FROM ");
    query.push(table).push(" WHERE object_id = ").push_bind(&id);
    query.push(" FOR UPDATE NOWAIT");
    if let Some(unclaimed) = query
        .build_query_scalar()
        .fetch_optional(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::new("StateController::try_lock_idle_object", error))?
    {
        return Ok(unclaimed);
    }
    Ok(queue_objects(txn, table, std::slice::from_ref(&id)).await? == 1)
}

/// Fetches all objects which have been queued for execution
#[cfg(any(test, feature = "test-support"))]
pub async fn fetch_queued_objects(
    txn: &mut PgConnection,
    table_id: &str,
) -> Result<Vec<QueuedObject>, DatabaseError> {
    let mut query = sqlx::QueryBuilder::new("SELECT object_id, processed_by FROM ");
    query.push(table_id);

    let result = query
        .build_query_as()
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("StateController::fetch_queued_objects", e))?;

    Ok(result)
}

/// Fetches a certain amount of queued objects from the database which will be processed by the
/// current processor.
/// The objects will be marked as `processed_by` with the given ID - which will avoid
/// other processors to pick up the objects.
pub async fn acquire_queued_objects(
    txn: &mut PgConnection,
    table_id: &str,
    count: u32, // u32 to avoid u64 numbers getting passed that are not valid in postgres
    processor_id: &str,
    max_outdated: std::time::Duration,
) -> Result<Vec<QueuedObject>, DatabaseError> {
    // Grab the oldest ones first
    let mut query = sqlx::QueryBuilder::new(
        "WITH dequeued_ids AS (
            SELECT object_id FROM ",
    );
    query.push(table_id);
    query.push(" WHERE (processed_by IS NULL OR processing_started_at + ");
    query.push_bind(max_outdated);
    query.push(
        "::interval < now())
            ORDER BY processing_started_at ASC
            FOR UPDATE SKIP LOCKED
            LIMIT ",
    );
    query.push_bind(count as i64);
    query.push(") UPDATE ");
    query.push(table_id);
    query.push(" SET processed_by=");
    query.push_bind(processor_id);
    query.push(
        ", processing_started_at=now() WHERE object_id in (SELECT object_id FROM dequeued_ids) RETURNING object_id, processed_by",
    );

    let result = query
        .build_query_as()
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("StateController::acquire_queued_objects", e))?;

    Ok(result)
}

pub async fn delete_queued_objects(
    txn: &mut PgConnection,
    table_id: &str,
    object_ids: &[String],
    processor_id: &str,
) -> Result<usize, DatabaseError> {
    // Make sure we are not running into the BIND_LIMIT
    // The theoretical limit would be BIND_LIMIT/2 (for 2 parameters)
    // However shorter transactions are ok here - we still queue 1k objects
    // per chunk
    const OBJECTS_PER_QUERY: usize = BIND_LIMIT / 32;

    let mut num_deleted = 0;
    for queued_objects in object_ids.chunks(OBJECTS_PER_QUERY) {
        let mut builder = sqlx::QueryBuilder::new("DELETE FROM ");
        builder.push(table_id);
        builder.push(" WHERE object_id IN(");
        let mut separated = builder.separated(", ");
        for object_id in queued_objects.iter() {
            separated.push_bind(object_id);
        }
        builder.push(") AND processed_by = ");
        builder.push_bind(processor_id);

        let query = builder.build();
        let result = query
            .execute(&mut *txn)
            .await
            .map_err(|e| DatabaseError::new("StateController::delete_queued_objects", e))?;

        num_deleted += result.rows_affected();
    }

    Ok(num_deleted as usize)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sqlx::Connection;

    use super::*;
    use crate::tests::{TestStateControllerIO, create_test_state_controller_tables};

    /// A processor racing an outside state change can claim both an existing
    /// entry and a newly enqueued one only after the change commits.
    #[carbide_macros::sqlx_test]
    async fn idle_queue_lock_excludes_processor_until_commit(
        pool: sqlx::PgPool,
    ) -> eyre::Result<()> {
        create_test_state_controller_tables(&pool).await;
        let table = TestStateControllerIO::DB_QUEUED_OBJECTS_TABLE_NAME;
        let queued = "already-queued".to_string();
        let missing = "new-to-queue".to_string();
        let mut processor = pool.acquire().await?;
        // A concurrent enqueue can be invisible to SELECT while still owning
        // the unique index entry. Its uncommitted row must not grant ownership.
        let mut enqueue = pool.txn_begin().await?;
        queue_objects(&mut enqueue, table, std::slice::from_ref(&missing)).await?;
        let mut competing = pool.txn_begin().await?;
        sqlx::query("SET LOCAL lock_timeout = '100ms'")
            .execute(competing.as_mut())
            .await?;
        assert!(
            try_lock_idle_object::<TestStateControllerIO>(&mut competing, &missing)
                .await
                .unwrap_err()
                .is_lock_not_available()
        );
        competing.rollback().await?;
        enqueue.rollback().await?;

        // An outside state change can now insert the entry, but rolling it
        // back must leave the processor with no new object to handle.
        let mut change = pool.txn_begin().await?;
        assert!(try_lock_idle_object::<TestStateControllerIO>(&mut change, &missing).await?);
        change.rollback().await?;
        assert!(
            fetch_queued_objects(&mut processor, table)
                .await?
                .is_empty()
        );

        // Acquiring an existing entry and creating a missing entry each exclude
        // the processor through commit. Both are available in its next claim.
        queue_objects(&mut processor, table, std::slice::from_ref(&queued)).await?;

        let mut change = pool.txn_begin().await?;
        for id in [&queued, &missing] {
            assert!(try_lock_idle_object::<TestStateControllerIO>(&mut change, id).await?);
        }
        // A second changer must get NOWAIT's lock error on a visible entry.
        // The earlier insert conflict uses a different unique-index wait.
        let mut contender = pool.txn_begin().await?;
        sqlx::raw_sql("SET LOCAL statement_timeout = 0; SET LOCAL lock_timeout = 0")
            .execute(contender.as_mut())
            .await?;
        assert!(
            tokio::time::timeout(
                Duration::from_secs(3),
                try_lock_idle_object::<TestStateControllerIO>(&mut contender, &queued),
            )
            .await?
            .unwrap_err()
            .is_lock_not_available()
        );
        contender.rollback().await?;
        let lease = Duration::from_secs(300);
        assert!(
            acquire_queued_objects(&mut processor, table, 2, "processor", lease)
                .await?
                .is_empty()
        );
        change.commit().await?;
        let claimed = acquire_queued_objects(&mut processor, table, 2, "processor", lease).await?;
        assert_eq!(claimed.len(), 2);
        Ok(())
    }

    #[carbide_macros::sqlx_test]
    async fn controller_queries_survive_added_columns(pool: sqlx::PgPool) -> eyre::Result<()> {
        create_test_state_controller_tables(&pool).await;
        let mut api_connection = pool.acquire().await?;
        exercise_controller_queries(&mut api_connection).await?;
        assert!(api_connection.cached_statements_size() > 0);

        // Keep the API connection and its prepared statements while another
        // connection applies the schema change, just as a migration would.
        let mut migration_connection = pool.acquire().await?;
        let mut migration = ::db::Transaction::begin_inner(&mut migration_connection).await?;
        sqlx::raw_sql(
            "SET LOCAL lock_timeout = '5s';
             ALTER TABLE test_state_controller_iteration_ids ADD COLUMN test_added_column text;
             ALTER TABLE test_state_controller_queued_objects ADD COLUMN test_added_column text;",
        )
        .execute(&mut *migration)
        .await?;
        migration.commit().await?;

        exercise_controller_queries(&mut api_connection).await?;
        Ok(())
    }

    async fn exercise_controller_queries(connection: &mut PgConnection) -> eyre::Result<()> {
        let mut txn = ::db::Transaction::begin_inner(&mut *connection).await?;
        let iteration =
            create_iteration(&mut txn, TestStateControllerIO::DB_ITERATION_ID_TABLE_NAME).await?;
        let stored = fetch_iterations(
            &mut txn,
            TestStateControllerIO::DB_ITERATION_ID_TABLE_NAME,
            None,
        )
        .await?;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, iteration.id);
        assert_eq!(stored[0].started_at, iteration.started_at);

        queue_objects(
            &mut txn,
            TestStateControllerIO::DB_QUEUED_OBJECTS_TABLE_NAME,
            &["host".to_string()],
        )
        .await?;
        let queued = acquire_queued_objects(
            &mut txn,
            TestStateControllerIO::DB_QUEUED_OBJECTS_TABLE_NAME,
            1,
            "processor",
            Duration::from_secs(300),
        )
        .await?;
        assert_eq!(
            queued,
            vec![QueuedObject {
                object_id: "host".to_string(),
                processed_by: Some("processor".to_string()),
            }]
        );
        assert_eq!(
            fetch_queued_objects(
                &mut txn,
                TestStateControllerIO::DB_QUEUED_OBJECTS_TABLE_NAME
            )
            .await?,
            queued
        );

        // Leave the tables empty for the second pass without clearing the
        // connection's prepared statements.
        txn.rollback().await?;
        Ok(())
    }
}
