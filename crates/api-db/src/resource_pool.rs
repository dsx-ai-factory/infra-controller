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
pub mod allocation;
pub mod binding;
pub mod registration;
pub mod remote;

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::Arc;

use carbide_instrument::{Event, Instrumentation, LabelValue, MetricFamily};
use config_version::ConfigVersion;
use ipnetwork::Ipv6Network;
use model::resource_pool;
use model::resource_pool::common::{
    CommonPools, DPA_VNI, EXTERNAL_VPC_VNI, EthernetPools, FNN_ASN, IbPools, LOOPBACK_IP,
    LOOPBACK_IP_V6, VLANID, VNI, VPC_DPU_LOOPBACK, VPC_VNI,
};
use model::resource_pool::define::{ResourcePoolDef, ResourcePoolType};
use model::resource_pool::{
    IntegerRange, OwnerType, ResourcePool, ResourcePoolEntry, ResourcePoolEntryState,
    ResourcePoolError, ResourcePoolSnapshot, ResourcePoolStats, ValueType,
};
use sqlx::{PgConnection, Row};

use super::BIND_LIMIT;
use crate::config_drift::{ConfigDefinitionDrifted, ConfigDriftKind, ConfigResourceKind};
use crate::db_read::DbReader;
use crate::{ConditionalWrite, DatabaseError, Transaction};

#[derive(Debug, Clone, Copy, PartialEq, Eq, LabelValue)]
pub(crate) enum ResourcePoolOperation {
    Allocate,
    Release,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, LabelValue)]
pub(crate) enum ResourcePoolFailure {
    Exhausted,
    Configuration,
    RequestedValueUnavailable,
    Parse,
    Database,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, LabelValue)]
pub(crate) enum ResourcePoolFailurePolicy {
    Required,
    BestEffort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, LabelValue)]
pub(crate) enum ResourcePoolAllocationMode {
    Automatic,
    Requested,
    NotApplicable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, LabelValue)]
pub(crate) enum ResourcePoolValueType {
    Integer,
    Ipv4,
    Ipv6,
    Ipv6Prefix,
}

impl From<ValueType> for ResourcePoolValueType {
    fn from(value: ValueType) -> Self {
        match value {
            ValueType::Integer => Self::Integer,
            ValueType::Ipv4 => Self::Ipv4,
            ValueType::Ipv6 => Self::Ipv6,
            ValueType::Ipv6Prefix => Self::Ipv6Prefix,
        }
    }
}

/// The one metric the Events below record.
#[derive(MetricFamily)]
#[metric(
    name = "carbide_resource_pool_lifecycle_failures_total",
    kind = counter,
    component = "nico-api",
    describe = "Number of resource pool lifecycle failures, by operation, failure, failure policy, allocation mode, and value type."
)]
struct ResourcePoolLifecycleFailures {
    operation: ResourcePoolOperation,
    failure: ResourcePoolFailure,
    failure_policy: ResourcePoolFailurePolicy,
    allocation_mode: ResourcePoolAllocationMode,
    value_type: ResourcePoolValueType,
}

// These Events record the counter the family above declares. Existing
// allocation diagnostics retain their messages and context; `release` gains
// its first diagnostic at this database boundary.
#[derive(Event)]
#[event(
    event_name = "resource_pool_exhausted",
    metric_family = ResourcePoolLifecycleFailures,
    log = error,
    message = "Pool exhausted, cannot allocate"
)]
struct ResourcePoolExhausted {
    #[label]
    operation: ResourcePoolOperation,
    #[label]
    failure: ResourcePoolFailure,
    #[label]
    failure_policy: ResourcePoolFailurePolicy,
    #[label]
    allocation_mode: ResourcePoolAllocationMode,
    #[label]
    value_type: ResourcePoolValueType,
    #[context]
    owner_id: String,
    #[context]
    pool: String,
}

#[derive(Event)]
#[event(
    event_name = "resource_pool_requested_vni_unavailable",
    metric_family = ResourcePoolLifecycleFailures,
    log = error,
    message = "invalid pool value requested, cannot allocate"
)]
struct ResourcePoolRequestedVniUnavailable {
    #[label]
    operation: ResourcePoolOperation,
    #[label]
    failure: ResourcePoolFailure,
    #[label]
    failure_policy: ResourcePoolFailurePolicy,
    #[label]
    allocation_mode: ResourcePoolAllocationMode,
    #[label]
    value_type: ResourcePoolValueType,
    #[context]
    owner_id: String,
    #[context]
    pool: String,
    #[context(value)]
    requested_vni: i64,
}

#[derive(Event)]
#[event(
    event_name = "resource_pool_allocation_failed",
    metric_family = ResourcePoolLifecycleFailures,
    log = error,
    message = "Error allocating from resource pool"
)]
struct ResourcePoolAllocationFailed {
    #[label]
    operation: ResourcePoolOperation,
    #[label]
    failure: ResourcePoolFailure,
    #[label]
    failure_policy: ResourcePoolFailurePolicy,
    #[label]
    allocation_mode: ResourcePoolAllocationMode,
    #[label]
    value_type: ResourcePoolValueType,
    #[context]
    owner_id: String,
    #[context]
    error: String,
    #[context]
    pool: String,
}

#[derive(Event)]
#[event(
    event_name = "resource_pool_release_failed",
    metric_family = ResourcePoolLifecycleFailures,
    log = error,
    message = "Error releasing value to resource pool"
)]
struct ResourcePoolReleaseFailed {
    #[label]
    operation: ResourcePoolOperation,
    #[label]
    failure: ResourcePoolFailure,
    #[label]
    failure_policy: ResourcePoolFailurePolicy,
    #[label]
    allocation_mode: ResourcePoolAllocationMode,
    #[label]
    value_type: ResourcePoolValueType,
    #[context]
    error: String,
    #[context]
    pool: String,
    #[context]
    value: String,
}

#[derive(Event)]
#[event(
    event_name = "dpu_asn_allocation_failed",
    metric_family = ResourcePoolLifecycleFailures,
    log = info,
    message = "Failed to allocate asn for dpu"
)]
struct DpuAsnAllocationFailed {
    #[label]
    operation: ResourcePoolOperation,
    #[label]
    failure: ResourcePoolFailure,
    #[label]
    failure_policy: ResourcePoolFailurePolicy,
    #[label]
    allocation_mode: ResourcePoolAllocationMode,
    #[label]
    value_type: ResourcePoolValueType,
    #[context]
    stable_machine_id: String,
    #[context]
    error: String,
}

/// Put some resources into the pool, so they can be allocated later.
/// This needs to be called before `allocate` can return anything.
pub async fn populate<T>(
    value: &ResourcePool<T>,
    txn: &mut PgConnection,
    all_values: Vec<T>,
    auto_assign: bool,
) -> Result<(), DatabaseError>
where
    T: ToString + FromStr + Send + Sync + 'static,
    <T as FromStr>::Err: std::error::Error,
{
    let free_state = ResourcePoolEntryState::Free;
    let initial_version = ConfigVersion::initial();

    // Divide the bind limit by the number of parameters we're inserting in each tuple (currently 6)
    for vals in all_values.chunks(BIND_LIMIT / 6) {
        let query = "INSERT INTO resource_pool(name, value, value_type, state, state_version, auto_assign) ";
        let mut qb = sqlx::QueryBuilder::new(query);
        qb.push_values(vals.iter(), |mut b, v| {
            b.push_bind(&value.name)
                .push_bind(v.to_string())
                .push_bind(value.value_type)
                .push_bind(sqlx::types::Json(&free_state))
                .push_bind(initial_version)
                .push_bind(auto_assign);
        });
        qb.push("ON CONFLICT (name, value) DO NOTHING");
        let q = qb.build();
        q.execute(&mut *txn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?;
    }
    Ok(())
}

/// `allocate` reserves a value from the automatic or explicit assignment partition.
/// Returns [`ResourcePoolError::MissingAllocationRange`] when the selected
/// partition has no configured values, or [`ResourcePoolError::Empty`] when
/// all of its configured values are allocated.
///
/// An omitted `requested_value` requires `auto_assign=true`; an exact request
/// requires `auto_assign=false`. Use [`allocate_exact`] when an exact request
/// may claim a free value from either partition.
///
/// The allocation statement also inserts the shared [`allocation`] record,
/// including on an autocommit connection. If that record cannot be written, the
/// inventory write rolls back too.
pub async fn allocate<T>(
    value: &ResourcePool<T>,
    txn: &mut PgConnection,
    owner_type: OwnerType,
    owner_id: &str,
    requested_value: Option<T>,
) -> Result<T, ResourcePoolDatabaseError>
where
    T: ToString + FromStr + Send + Sync + 'static,
    <T as FromStr>::Err: std::error::Error,
{
    let auto_assign = requested_value.is_none();

    let query = "
WITH allocate AS (
 SELECT id FROM resource_pool
    WHERE
        name = $1
        AND state = $2
        AND auto_assign=$4
        -- Either auto_assign is true or we only want
        -- the requested value.
        AND (auto_assign='t' OR value=$5)
    ORDER BY random()
    LIMIT 1
    FOR UPDATE SKIP LOCKED
), allocated AS (
    UPDATE resource_pool SET
        state=$3,
        allocated=NOW()
    FROM allocate
    WHERE resource_pool.id = allocate.id
    RETURNING resource_pool.id, resource_pool.name, resource_pool.value,
        resource_pool.value_type, resource_pool.state, resource_pool.auto_assign,
        resource_pool.allocated
)
INSERT INTO resource_pool_allocations (
    pool_name, owner_type, owner_id, state, integrated_resource_id,
    value, value_type, auto_assign, allocated_at
)
SELECT name, state->>'owner_type', state->>'owner', 'attached', id,
    value, value_type, auto_assign, allocated
FROM allocated
RETURNING value
";
    let free_state = ResourcePoolEntryState::Free;
    let allocated_state = ResourcePoolEntryState::Allocated {
        owner: owner_id.to_string(),
        owner_type: owner_type.to_string(),
    };

    let req = requested_value.map(|v| v.to_string());
    // TODO: We should probably update the `state_version` field too. But
    // it's hard to do this inside the SQL query.
    let allocation = sqlx::query_scalar::<_, String>(query)
        .bind(&value.name)
        .bind(sqlx::types::Json(&free_state))
        .bind(sqlx::types::Json(&allocated_state))
        .bind(auto_assign)
        .bind(&req)
        .fetch_one(&mut *txn)
        .await;

    // A successful allocation is a single round-trip. The pool-state accounting
    // (`stats`) is consulted only when the allocation statement returns no row,
    // so it never burdens the common success path.
    //
    // Concurrency note: the accounting now reads pool state at failure time
    // rather than before the allocation attempt, so a caller losing a race
    // against a concurrent drain reports the pool as it actually is when the
    // attempt fails (Empty) rather than as it looked a moment earlier
    // (FailedPrecondition or a generic no-row error). Which racer sees which
    // error was never deterministic; the at-failure reading is the more
    // truthful of the two orderings.
    let allocated: String = match allocation {
        Ok(row) => row,
        Err(sqlx::Error::RowNotFound) => {
            let stats = stats(&mut *txn, value.name()).await?;
            let (free, used) = if auto_assign {
                (stats.auto_assign_free, stats.auto_assign_used)
            } else {
                (stats.non_auto_assign_free, stats.non_auto_assign_used)
            };
            if free == 0 {
                if used != 0 {
                    return Err(ResourcePoolError::Empty.into());
                }
                return Err(ResourcePoolError::MissingAllocationRange {
                    pool_name: value.name().to_string(),
                    auto_assign,
                }
                .into());
            }
            if !auto_assign {
                // The value is already allocated or cannot be explicitly
                // requested, even though other explicit values remain free.
                return Err(DatabaseError::FailedPrecondition(format!(
                    "`{}` not an available value for resource-pool `{}`",
                    req.unwrap_or_default(),
                    value.name()
                ))
                .into());
            }
            // Auto-assign with free entries still matched no row (for example,
            // every free row was locked by a concurrent allocation and skipped
            // by `FOR UPDATE SKIP LOCKED`): surface it as a generic query error.
            return Err(DatabaseError::query(query, sqlx::Error::RowNotFound).into());
        }
        Err(e) => return Err(DatabaseError::query(query, e).into()),
    };
    let out = allocated
        .parse()
        .map_err(|e: <T as FromStr>::Err| ResourcePoolError::Parse {
            e: e.to_string().into(),
            v: allocated.into(),
            pool_name: value.name.as_str().into(),
            owner_type: owner_type.to_string().into(),
            owner_id: owner_id.into(),
        })?;
    Ok(out)
}

/// `allocate_exact` reserves a specific free value from either assignment partition.
///
/// Unlike [`allocate`], this accepts and preserves either `auto_assign` setting.
/// It atomically records the owner, allocation time, and shared [`allocation`]
/// record, then returns the requested value.
/// Missing or allocated values return [`DatabaseError::FailedPrecondition`],
/// including values already reserved by the same owner. Callers must handle
/// retained allocations separately. The claim participates in the supplied
/// transaction and waits for conflicting row locks.
pub async fn allocate_exact<T>(
    pool: &ResourcePool<T>,
    txn: &mut PgConnection,
    owner_type: OwnerType,
    owner_id: &str,
    requested_value: T,
) -> Result<T, DatabaseError>
where
    T: ToString + FromStr + Send + Sync + 'static,
    <T as FromStr>::Err: std::error::Error,
{
    let requested_value_text = requested_value.to_string();
    let allocated_state = ResourcePoolEntryState::Allocated {
        owner: owner_id.to_string(),
        owner_type: owner_type.to_string(),
    };
    let query = "WITH allocated AS (
        UPDATE resource_pool SET state = $1, allocated = NOW()
        WHERE name = $2 AND value = $3 AND state = $4
        RETURNING id, name, value, value_type, state, auto_assign, allocated
    )
    INSERT INTO resource_pool_allocations (
        pool_name, owner_type, owner_id, state, integrated_resource_id,
        value, value_type, auto_assign, allocated_at
    )
    SELECT name, state->>'owner_type', state->>'owner', 'attached', id,
        value, value_type, auto_assign, allocated
    FROM allocated";
    let result = sqlx::query(query)
        .bind(sqlx::types::Json(&allocated_state))
        .bind(pool.name())
        .bind(&requested_value_text)
        .bind(sqlx::types::Json(ResourcePoolEntryState::Free))
        .execute(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if result.rows_affected() == 0 {
        return Err(DatabaseError::FailedPrecondition(format!(
            "`{requested_value_text}` not an available value for resource-pool `{}`",
            pool.name()
        )));
    }

    Ok(requested_value)
}

/// Returns the value already reserved by one owner in this pool.
///
/// A duplicate reservation is treated as corrupted pool state. Callers cannot
/// safely choose one value while leaving the other assigned to the same owner.
pub async fn find_owned_allocation<T>(
    pool: &ResourcePool<T>,
    txn: &mut PgConnection,
    owner_type: OwnerType,
    owner_id: &str,
) -> Result<Option<T>, ResourcePoolDatabaseError>
where
    T: ToString + FromStr + Send + Sync + 'static,
    <T as FromStr>::Err: std::error::Error,
{
    let allocated_state = ResourcePoolEntryState::Allocated {
        owner: owner_id.to_string(),
        owner_type: owner_type.to_string(),
    };
    let query = "SELECT value FROM resource_pool
        WHERE name = $1 AND state = $2
        ORDER BY value
        LIMIT 2
        FOR UPDATE";
    let values: Vec<String> = sqlx::query_scalar(query)
        .bind(pool.name())
        .bind(sqlx::types::Json(&allocated_state))
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;

    if values.len() > 1 {
        return Err(DatabaseError::FailedPrecondition(format!(
            "resource pool `{}` has multiple values allocated to {} `{owner_id}`",
            pool.name(),
            owner_type
        ))
        .into());
    }

    values
        .into_iter()
        .next()
        .map(|value| {
            value
                .parse()
                .map_err(|error: <T as FromStr>::Err| ResourcePoolError::Parse {
                    e: error.to_string().into(),
                    v: value.into(),
                    pool_name: pool.name.as_str().into(),
                    owner_type: owner_type.to_string().into(),
                    owner_id: owner_id.into(),
                })
        })
        .transpose()
        .map_err(Into::into)
}

/// `find_integer_pool_overlap` compares all stored values of two integer pools.
/// Allocation state and assignment partition do not restrict membership.
pub async fn find_integer_pool_overlap(
    conn: impl DbReader<'_>,
    first_pool: &str,
    second_pool: &str,
) -> Result<Option<i64>, DatabaseError> {
    let query = "SELECT first_pool.value::bigint FROM resource_pool first_pool
        JOIN resource_pool second_pool ON first_pool.value = second_pool.value
        WHERE first_pool.name = $1 AND second_pool.name = $2
        LIMIT 1";
    sqlx::query_scalar(query)
        .bind(first_pool)
        .bind(second_pool)
        .fetch_optional(conn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// `find_pool_overlap_with_ranges` returns one persisted integer value contained
/// in the supplied inclusive intervals. It includes every assignment partition
/// and allocation state, including inventory added by growth. The query compares
/// compact intervals in PostgreSQL without returning the pool's inventory.
pub async fn find_pool_overlap_with_ranges(
    conn: impl DbReader<'_>,
    pool_name: &str,
    ranges: &[(i64, i64)],
) -> Result<Option<i64>, DatabaseError> {
    let mut ranges: Vec<_> = ranges
        .iter()
        .copied()
        .filter(|(start, end)| start <= end)
        .collect();
    ranges.sort_unstable();
    let mut starts = Vec::with_capacity(ranges.len());
    let mut ends: Vec<i64> = Vec::with_capacity(ranges.len());
    // width_bucket returns the 1-based index of the last lower bound (0 below
    // all bounds). Merge overlaps so that index selects the matching upper end,
    // even for nested intervals or duplicate starts, with one search per row.
    for (start, end) in ranges {
        if let Some(last_end) = ends.last_mut()
            && start <= *last_end
        {
            *last_end = (*last_end).max(end);
        } else {
            starts.push(start);
            ends.push(end);
        }
    }
    // SQL may evaluate casts before filtering by name. Keep the name guards
    // inside the casts so another pool's addresses cannot be parsed as integers.
    let query = "SELECT value::bigint FROM resource_pool
        WHERE name = $1 AND CASE WHEN name = $1 THEN value::bigint END
            <= ($3::bigint[])[width_bucket(
                CASE WHEN name = $1 THEN value::bigint END, $2::bigint[]
            )]
        LIMIT 1";
    sqlx::query_scalar(query)
        .bind(pool_name)
        .bind(starts)
        .bind(ends)
        .fetch_optional(conn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// `ResourcePoolAllocationNotOwned` means `release` found no allocation for
/// the expected owner. The value is missing, free, or allocated to another owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourcePoolAllocationNotOwned;

/// `release` returns a value to the pool only when its owner type and ID match.
/// Missing, free, and differently owned values return `NotApplied` without
/// changing the pool. Cleanup callers may accept that as already released;
/// callers requiring an existing reservation must handle the rejection.
///
/// Inventory and its shared [`allocation`] record change atomically, including
/// on an autocommit connection. An existing caller transaction uses a savepoint
/// and still requires the caller to commit its outer transaction.
///
/// Ownership is not an allocation generation. Callers must separately prevent
/// an old cleanup from reaching a new allocation for the same owner.
pub async fn release<T>(
    instrumentation: &Instrumentation,
    pool: &ResourcePool<T>,
    txn: &mut PgConnection,
    value: T,
    owner_type: OwnerType,
    owner_id: &str,
) -> Result<ConditionalWrite<(), ResourcePoolAllocationNotOwned>, DatabaseError>
where
    T: ToString + FromStr + Send + Sync + 'static,
    <T as FromStr>::Err: std::error::Error,
{
    let value = value.to_string();
    let expected_state = ResourcePoolEntryState::Allocated {
        owner: owner_id.to_string(),
        owner_type: owner_type.to_string(),
    };
    let result = release_inner(txn, &pool.name, &value, expected_state).await;
    result.inspect_err(|error| {
        let event_error = match error {
            DatabaseError::Sqlx(error) => error.source.to_string(),
            _ => error.to_string(),
        };
        instrumentation.emit(ResourcePoolReleaseFailed {
            operation: ResourcePoolOperation::Release,
            failure: ResourcePoolFailure::Database,
            failure_policy: ResourcePoolFailurePolicy::Required,
            allocation_mode: ResourcePoolAllocationMode::NotApplicable,
            value_type: pool.value_type.into(),
            error: event_error,
            pool: pool.name.clone(),
            value,
        });
    })
}

/// `release_by_recorded_owner` frees an exact value using its locked owner ID.
/// The caller must first authorize release through an immutable entity/value
/// association; a metadata name alone does not authorize this operation.
/// Missing or free inventory returns `NotApplied`. Another owner type, or a
/// rejected release after locking its owner, is an error. Inventory and the
/// allocation record change through [`release`], preserving its diagnostics.
/// Commit or roll back this operation together with the authorizing entity change.
pub async fn release_by_recorded_owner<T>(
    instrumentation: &Instrumentation,
    pool: &ResourcePool<T>,
    txn: &mut Transaction<'_>,
    value: T,
    owner_type: OwnerType,
) -> Result<ConditionalWrite<(), ResourcePoolAllocationNotOwned>, DatabaseError>
where
    T: ToString + FromStr + Send + Sync + 'static,
    T::Err: std::error::Error,
{
    let value_text = value.to_string();
    let query = "SELECT state FROM resource_pool
                 WHERE name=$1 AND value=$2 FOR UPDATE";
    let allocation: Option<sqlx::types::Json<ResourcePoolEntryState>> = sqlx::query_scalar(query)
        .bind(pool.name())
        .bind(&value_text)
        .fetch_optional(txn.as_pgconn())
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    let owner = match allocation {
        Some(sqlx::types::Json(ResourcePoolEntryState::Allocated {
            owner,
            owner_type: actual_owner_type,
        })) => {
            if actual_owner_type != owner_type.to_string() {
                return Err(DatabaseError::FailedPrecondition(format!(
                    "value `{value_text}` in pool `{}` is allocated to {actual_owner_type}, not {owner_type}",
                    pool.name(),
                )));
            }
            owner
        }
        None | Some(sqlx::types::Json(ResourcePoolEntryState::Free)) => {
            return Ok(ConditionalWrite::NotApplied(ResourcePoolAllocationNotOwned));
        }
    };
    match release(instrumentation, pool, txn, value, owner_type, &owner).await? {
        ConditionalWrite::Applied(()) => Ok(ConditionalWrite::Applied(())),
        ConditionalWrite::NotApplied(_) => Err(DatabaseError::FailedPrecondition(format!(
            "value `{value_text}` in pool `{}` did not match its locked reservation for owner `{owner}`",
            pool.name(),
        ))),
    }
}

async fn release_inner(
    txn: &mut PgConnection,
    pool_name: &str,
    value: &str,
    expected_state: ResourcePoolEntryState,
) -> Result<ConditionalWrite<(), ResourcePoolAllocationNotOwned>, DatabaseError> {
    let query = "
UPDATE resource_pool SET
  allocated = NULL,
  state = $1
WHERE name = $2 AND value = $3 AND state = $4
RETURNING id
";
    let mut inner_txn = Transaction::begin_inner(txn).await?;
    let resource_id = sqlx::query_scalar::<_, i64>(query)
        .bind(sqlx::types::Json(ResourcePoolEntryState::Free))
        .bind(pool_name)
        .bind(value)
        .bind(sqlx::types::Json(expected_state))
        .fetch_optional(inner_txn.as_pgconn())
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if let Some(resource_id) = resource_id {
        // Take a fresh snapshot after the inventory lock: a same-owner
        // reallocation may have inserted a new record while UPDATE waited.
        let query = "DELETE FROM resource_pool_allocations
                WHERE integrated_resource_id = $1";
        sqlx::query(query)
            .bind(resource_id)
            .execute(inner_txn.as_pgconn())
            .await
            .map_err(|error| DatabaseError::query(query, error))?;
    }
    inner_txn.commit().await?;
    Ok(match resource_id {
        Some(_) => ConditionalWrite::Applied(()),
        None => ConditionalWrite::NotApplied(ResourcePoolAllocationNotOwned),
    })
}

/// A single materialized pool value's assignment partition and current state.
#[derive(Debug, Clone)]
pub struct PoolValueInfo {
    /// Whether the value is in the auto-assign partition. A value that is
    /// auto-assignable cannot be explicitly requested via [`allocate`], so a
    /// deterministic reservation must target a non-auto-assign value.
    pub auto_assign: bool,
    /// Free, or Allocated with its owner.
    pub state: ResourcePoolEntryState,
}

/// Look up one value in a pool without locking or claiming it.
///
/// Returns `None` when the value is not a member of the pool. The caller
/// decides whether the returned partition and ownership allow a reservation.
pub async fn find_value_in_pool<T>(
    pool: &ResourcePool<T>,
    db: impl DbReader<'_>,
    value: &T,
) -> Result<Option<PoolValueInfo>, DatabaseError>
where
    T: ToString + FromStr + Send + Sync + 'static,
    <T as FromStr>::Err: std::error::Error,
{
    let query = "SELECT auto_assign, state FROM resource_pool WHERE name = $1 AND value = $2";
    let row = sqlx::query(query)
        .bind(pool.name())
        .bind(value.to_string())
        .fetch_optional(db)
        .await
        .map_err(|err| DatabaseError::query(query, err))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let auto_assign: bool = row
        .try_get("auto_assign")
        .map_err(|err| DatabaseError::query(query, err))?;
    let state: sqlx::types::Json<ResourcePoolEntryState> = row
        .try_get("state")
        .map_err(|err| DatabaseError::query(query, err))?;
    Ok(Some(PoolValueInfo {
        auto_assign,
        state: state.0,
    }))
}

pub async fn stats(
    conn: impl DbReader<'_>,
    name: &str,
) -> Result<ResourcePoolStats, DatabaseError> {
    // Will do an index scan on idx_resource_pools_name, same as without the FILTER, so doing
    // all at once is faster than two queries.
    let free_state = ResourcePoolEntryState::Free;
    let query = "SELECT
                            auto_assign_used,
                            auto_assign_free,
                            non_auto_assign_used,
                            non_auto_assign_free,
                            (auto_assign_used + non_auto_assign_used) AS used,
                            (auto_assign_free + non_auto_assign_free) AS free
                        FROM
                            (
                                SELECT
                                COUNT(*) FILTER (WHERE state != $1 AND auto_assign) AS auto_assign_used,
                                COUNT(*) FILTER (WHERE state = $1 AND auto_assign) AS auto_assign_free,
                                COUNT(*) FILTER (WHERE state != $1 AND NOT auto_assign) AS non_auto_assign_used,
                                COUNT(*) FILTER (WHERE state = $1 AND NOT auto_assign) AS non_auto_assign_free
                                FROM resource_pool WHERE NAME = $2
                        ) split_stats";
    let s: ResourcePoolStats = sqlx::query_as(query)
        .bind(sqlx::types::Json(free_state))
        .bind(name)
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(s)
}

/// `integer_ranges` folds the stored values of an integer pool into runs of
/// consecutive values that share an assignment partition, ordered by value.
///
/// It reads Integrated inventory whatever its allocation state, including
/// values added after the pool was seeded. A pool without stored values has no
/// ranges.
pub async fn integer_ranges(
    conn: impl DbReader<'_>,
    name: &str,
) -> Result<Vec<IntegerRange>, DatabaseError> {
    // Consecutive values of one partition differ from their position in that
    // partition by the same amount, which identifies the run they belong to.
    let query = "SELECT min(value) AS first, max(value) AS last, auto_assign
        FROM (
            SELECT value::bigint AS value, auto_assign,
                value::bigint - row_number() OVER (
                    PARTITION BY auto_assign ORDER BY value::bigint
                ) AS run
            FROM resource_pool WHERE name = $1
        ) numbered
        GROUP BY auto_assign, run
        ORDER BY first";
    sqlx::query_as(query)
        .bind(name)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Insert the `ResourcePoolDef` snapshot for a pool that has never been
/// seeded. **Fails** with a unique-constraint violation if the row already
/// exists — callers must check with `stored_def` / `all_stored_defs` before
/// calling this, and skip the insert when a snapshot is present.
pub async fn insert_pool_def(
    txn: &mut PgConnection,
    name: &str,
    def: &ResourcePoolDef,
) -> Result<(), DatabaseError> {
    let query = "
        INSERT INTO resource_pool_def (name, definition, seeded_at)
        VALUES ($1, $2, NOW())
    ";

    let definition = serde_json::to_value(def).map_err(|e| {
        DatabaseError::InvalidArgument(format!(
            "ResourcePool: {def:?} could not be serialized to JSON: {e}"
        ))
    })?;

    sqlx::query(query)
        .bind(name)
        .bind(definition)
        .execute(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// Fetch the stored definition for a single pool, or `None` if never seeded.
pub async fn stored_def(
    txn: impl DbReader<'_>,
    name: &str,
) -> Result<Option<ResourcePoolDef>, DatabaseError> {
    let query = "SELECT definition FROM resource_pool_def WHERE name = $1";
    let row: Option<(sqlx::types::Json<ResourcePoolDef>,)> = sqlx::query_as(query)
        .bind(name)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(row.map(|(json,)| json.0))
}

/// Fetch every stored definition as a `HashMap<name, def>`.
pub async fn all_stored_defs(
    txn: impl DbReader<'_>,
) -> Result<HashMap<String, ResourcePoolDef>, DatabaseError> {
    let query = "SELECT name, definition FROM resource_pool_def";
    let rows: Vec<(String, sqlx::types::Json<ResourcePoolDef>)> = sqlx::query_as(query)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(rows
        .into_iter()
        .map(|(name, json)| (name, json.0))
        .collect())
}

/// `all` returns local inventory bounds and counts, ordered by pool name.
/// Pools do not need a saved backend binding to appear here. Address bounds
/// omit the host prefix length; delegated IPv6 prefixes retain theirs.
pub async fn all<DB>(conn: &mut DB) -> Result<Vec<ResourcePoolSnapshot>, DatabaseError>
where
    for<'db> &'db mut DB: DbReader<'db>,
{
    let mut out = Vec::with_capacity(4);

    let query_int = "
            SELECT
                name,
                min,
                max,
                auto_assign_free,
                auto_assign_used,
                non_auto_assign_free,
                non_auto_assign_used,
                (auto_assign_used + non_auto_assign_used) AS used,
                (auto_assign_free + non_auto_assign_free) AS free
            FROM
            (
                SELECT name, CAST(min(value::bigint) AS text), CAST(max(value::bigint) AS text),
                    count(*) FILTER (WHERE state = '{\"state\": \"free\"}' AND auto_assign) AS auto_assign_free,
                    count(*) FILTER (WHERE state != '{\"state\": \"free\"}' AND auto_assign) AS auto_assign_used,
                    count(*) FILTER (WHERE state = '{\"state\": \"free\"}' AND NOT auto_assign) AS non_auto_assign_free,
                    count(*) FILTER (WHERE state != '{\"state\": \"free\"}' AND NOT auto_assign) AS non_auto_assign_used
                FROM resource_pool WHERE value_type = 'integer' GROUP BY name
            ) snapshot";

    // IPv4 and IPv6 addresses can share a pool, so group by name rather than
    // value type. Prefix pools keep their length in the displayed bounds.
    let query_ip_address = "
            SELECT
                name,
                min,
                max,
                auto_assign_free,
                auto_assign_used,
                non_auto_assign_free,
                non_auto_assign_used,
                (auto_assign_used + non_auto_assign_used) AS used,
                (auto_assign_free + non_auto_assign_free) AS free
            FROM
            (
                SELECT name,
                    CASE WHEN bool_and(value_type = 'ipv6prefix')
                        THEN min(value::inet)::text
                        ELSE host(min(value::inet)) END AS min,
                    CASE WHEN bool_and(value_type = 'ipv6prefix')
                        THEN max(value::inet)::text
                        ELSE host(max(value::inet)) END AS max,
                    count(*) FILTER (WHERE state = '{\"state\": \"free\"}' AND auto_assign) AS auto_assign_free,
                    count(*) FILTER (WHERE state != '{\"state\": \"free\"}' AND auto_assign) AS auto_assign_used,
                    count(*) FILTER (WHERE state = '{\"state\": \"free\"}' AND NOT auto_assign) AS non_auto_assign_free,
                    count(*) FILTER (WHERE state != '{\"state\": \"free\"}' AND NOT auto_assign) AS non_auto_assign_used
                FROM resource_pool WHERE value_type IN ('ipv4', 'ipv6', 'ipv6prefix') GROUP BY name
            ) snapshot";

    for query in [query_int, query_ip_address] {
        let mut rows: Vec<ResourcePoolSnapshot> = sqlx::query_as(query)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?;
        out.append(&mut rows);
    }
    out.sort_unstable_by(|a, b| a.name.cmp(&b.name));

    Ok(out)
}

/// All the resource pool entries for the given value
pub async fn find_value(
    txn: impl DbReader<'_>,
    value: &str,
) -> Result<Vec<ResourcePoolEntry>, DatabaseError> {
    let query =
        "SELECT name, value, value_type, state, allocated FROM resource_pool WHERE value = $1";
    let entry: Vec<ResourcePoolEntry> = sqlx::query_as(query)
        .bind(value)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(entry)
}

/// Used for functions that may return a database error or may return a ResourcePoolError. This
/// keeps this DatabaseError out of the ResourcePoolError variants, so they can live in separate
/// crates.
#[derive(thiserror::Error, Debug)]
pub enum ResourcePoolDatabaseError {
    #[error(transparent)]
    ResourcePool(#[from] ResourcePoolError),
    #[error(transparent)]
    Database(#[from] Box<DatabaseError>),
}

impl From<DatabaseError> for ResourcePoolDatabaseError {
    fn from(e: DatabaseError) -> Self {
        ResourcePoolDatabaseError::Database(Box::new(e))
    }
}

pub(crate) fn classify_resource_pool_failure(
    error: &ResourcePoolDatabaseError,
) -> ResourcePoolFailure {
    match error {
        ResourcePoolDatabaseError::ResourcePool(ResourcePoolError::Empty) => {
            ResourcePoolFailure::Exhausted
        }
        ResourcePoolDatabaseError::ResourcePool(ResourcePoolError::MissingAllocationRange {
            ..
        }) => ResourcePoolFailure::Configuration,
        ResourcePoolDatabaseError::ResourcePool(ResourcePoolError::Parse { .. }) => {
            ResourcePoolFailure::Parse
        }
        ResourcePoolDatabaseError::Database(error) => classify_database_failure(error),
    }
}

fn classify_database_failure(error: &DatabaseError) -> ResourcePoolFailure {
    match error {
        DatabaseError::ResourcePoolError(ResourcePoolError::MissingAllocationRange { .. }) => {
            ResourcePoolFailure::Configuration
        }
        DatabaseError::FailedPrecondition(_) => ResourcePoolFailure::RequestedValueUnavailable,
        _ => ResourcePoolFailure::Database,
    }
}

/// Whether an allocation error represents an unavailable requested value.
pub fn is_requested_value_unavailable(error: &ResourcePoolDatabaseError) -> bool {
    classify_resource_pool_failure(error) == ResourcePoolFailure::RequestedValueUnavailable
}

/// Emit `dpu_asn_allocation_failed` for a nonfatal Integrated ASN creation failure.
pub fn emit_best_effort_dpu_asn_allocation_failure(
    instrumentation: &Instrumentation,
    value_type: ValueType,
    stable_machine_id: &str,
    error: &ResourcePoolDatabaseError,
) {
    instrumentation.emit(DpuAsnAllocationFailed {
        operation: ResourcePoolOperation::Allocate,
        failure: classify_resource_pool_failure(error),
        failure_policy: ResourcePoolFailurePolicy::BestEffort,
        allocation_mode: ResourcePoolAllocationMode::Automatic,
        value_type: value_type.into(),
        stable_machine_id: stable_machine_id.to_string(),
        error: error.to_string(),
    });
}

/// Emits a generic allocation failure through the supplied instrumentation at
/// its API mapping boundary.
///
/// `allocate` returns a deliberately detailed error so each caller can retain
/// its existing status mapping. Recording it here keeps that boundary as the
/// single log and metric owner without counting the same failed query again in
/// the database helper.
///
/// `diagnostic_pool` is deliberately supplied by the caller. Some existing
/// diagnostics use a stable alias such as `lo-ip` instead of the configured
/// pool name, and adopting an Event must preserve those structured log fields.
pub fn emit_allocation_failure(
    instrumentation: &Instrumentation,
    value_type: ValueType,
    owner_id: &str,
    requested: bool,
    diagnostic_pool: &str,
    error: &ResourcePoolDatabaseError,
) {
    let failure = classify_resource_pool_failure(error);
    emit_classified_allocation_failure(
        instrumentation,
        value_type,
        owner_id,
        requested,
        diagnostic_pool,
        failure,
        error.to_string(),
    );
}

/// Emits an allocation failure through the supplied instrumentation after a
/// caller has unwrapped its database error.
///
/// VPC and SPX allocation preserve their existing database-error status
/// mapping, so those callers retain ownership of the inner [`DatabaseError`].
pub fn emit_database_allocation_failure(
    instrumentation: &Instrumentation,
    value_type: ValueType,
    owner_id: &str,
    requested: bool,
    diagnostic_pool: &str,
    error: &DatabaseError,
) {
    emit_classified_allocation_failure(
        instrumentation,
        value_type,
        owner_id,
        requested,
        diagnostic_pool,
        classify_database_failure(error),
        error.to_string(),
    );
}

fn emit_classified_allocation_failure(
    instrumentation: &Instrumentation,
    value_type: ValueType,
    owner_id: &str,
    requested: bool,
    diagnostic_pool: &str,
    failure: ResourcePoolFailure,
    error: String,
) {
    let allocation_mode = if requested {
        ResourcePoolAllocationMode::Requested
    } else {
        ResourcePoolAllocationMode::Automatic
    };
    let value_type = value_type.into();

    match failure {
        ResourcePoolFailure::Exhausted => instrumentation.emit(ResourcePoolExhausted {
            operation: ResourcePoolOperation::Allocate,
            failure,
            failure_policy: ResourcePoolFailurePolicy::Required,
            allocation_mode,
            value_type,
            owner_id: owner_id.to_string(),
            pool: diagnostic_pool.to_string(),
        }),
        ResourcePoolFailure::Configuration
        | ResourcePoolFailure::RequestedValueUnavailable
        | ResourcePoolFailure::Parse
        | ResourcePoolFailure::Database => {
            instrumentation.emit(ResourcePoolAllocationFailed {
                operation: ResourcePoolOperation::Allocate,
                failure,
                failure_policy: ResourcePoolFailurePolicy::Required,
                allocation_mode,
                value_type,
                owner_id: owner_id.to_string(),
                error,
                pool: diagnostic_pool.to_string(),
            });
        }
    }
}

/// Emits the requested-VNI diagnostic through the supplied instrumentation for
/// VPC and SPX allocation APIs.
///
/// This Event shares the normalized lifecycle counter labels with generic pool
/// failures while preserving the APIs' existing message and `requested_vni`
/// structured field.
pub fn emit_requested_vni_unavailable(
    instrumentation: &Instrumentation,
    value_type: ValueType,
    owner_id: &str,
    requested_vni: i32,
    diagnostic_pool: &str,
) {
    instrumentation.emit(ResourcePoolRequestedVniUnavailable {
        operation: ResourcePoolOperation::Allocate,
        failure: ResourcePoolFailure::RequestedValueUnavailable,
        failure_policy: ResourcePoolFailurePolicy::Required,
        allocation_mode: ResourcePoolAllocationMode::Requested,
        value_type: value_type.into(),
        owner_id: owner_id.to_string(),
        pool: diagnostic_pool.to_string(),
        requested_vni: i64::from(requested_vni),
    });
}

/// A pool bigger than this is very likely a mistake
const MAX_POOL_SIZE: usize = 250_000;

#[derive(thiserror::Error, Debug)]
pub enum DefineResourcePoolError {
    #[error("{0}")]
    InvalidArgument(String),

    #[error("resource pool error: {0}")]
    ResourcePoolError(#[from] model::resource_pool::ResourcePoolError),

    #[error("max pool size exceeded. {0} > {1}")]
    TooBig(usize, usize),

    #[error("database error: {0}")]
    DatabaseError(#[from] DatabaseError),
}

/// Create or edit the resource pools, making them match the given toml string.
/// Does not delete or shrink pools, is only additive.
pub async fn define_all_from(
    txn: &mut PgConnection,
    pools: &HashMap<String, ResourcePoolDef>,
) -> Result<(), DefineResourcePoolError> {
    for (ref name, def) in pools {
        define(txn, name, def).await?;
        tracing::info!(pool_name = name, "Pool populated");
    }
    Ok(())
}
/// `pool_has_rows` reports whether Integrated inventory exists for this pool,
/// including rows already allocated. It does not query a remote backend.
pub async fn pool_has_rows(conn: impl DbReader<'_>, name: &str) -> Result<bool, DatabaseError> {
    let query: &str = "SELECT EXISTS(SELECT 1 FROM resource_pool WHERE name = $1)";
    let (exists,): (bool,) = sqlx::query_as(query)
        .bind(name)
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(exists)
}

/// Reconcile declared pool definitions against what was previously seeded.
/// Each declared pool is classified by its saved snapshot and whether it has
/// inventory rows or a provider binding. Either makes the pool present below.
///
///   1. **New** (no snapshot, pool absent): seed and snapshot.
///   2. **Backfill** (no snapshot, pool present): record the snapshot only.
///   3. **In sync** (snapshot matches declaration, pool present): no-op.
///   4. **Drift** (snapshot differs from declaration, pool present): warn
///      and leave both in place. Operator must reconcile by hand.
///   5. **Anomaly** (snapshot present, pool absent): error-log and skip.
///      Indicates a partial restore or manual deletion; auto-healing here
///      would risk re-seeding a pool an operator deliberately cleared.
///
/// Pools that appear in the snapshot table but are no longer declared
/// ("dropped" from `InitialObjectsConfig.pools`) are warned about, but
/// not removed.
/// Remote pools save the same seed snapshot and drift diagnostics without
/// creating local inventory; provider registration uses that saved seed later.
/// Drift Events use `instrumentation`; retain its provider until reconciliation finishes.
pub async fn reconcile_pool_defs(
    txn: &mut PgConnection,
    declared: &HashMap<String, ResourcePoolDef>,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Result<(), DefineResourcePoolError> {
    let stored = all_stored_defs(&mut *txn).await?;
    let remote_pools: HashSet<_> = binding::all(&mut *txn)
        .await?
        .into_iter()
        .filter(|pool| pool.backend_kind.uses_provider())
        .map(|pool| pool.pool_name)
        .collect();

    for (name, def) in declared {
        let has_inventory_or_remote_binding =
            remote_pools.contains(name) || pool_has_rows(&mut *txn, name).await?;
        match (stored.get(name), has_inventory_or_remote_binding) {
            // Snapshot exists but neither inventory nor a remote binding remains.
            // Anomaly: e.g., partial DB restore. Don't auto-heal — operator
            // must reconcile by hand.
            (Some(stored_def), false) => {
                tracing::error!(
                    pool_name = name,
                    stored = ?stored_def,
                    "Resource Pool snapshot exists but resource_pool has no rows for it; \
                     manual recovery required"
                );
            }
            // Already seeded with the current declaration.
            (Some(stored_def), true) if stored_def == def => {}
            // Declaration has drifted since seed. Warn, don't reapply.
            (Some(stored_def), true) => {
                instrumentation.emit(ConfigDefinitionDrifted {
                    resource_kind: ConfigResourceKind::ResourcePool,
                    drift_kind: ConfigDriftKind::Changed,
                    name: name.clone(),
                    stored: Some(format!("{stored_def:?}")),
                    declared: Some(format!("{def:?}")),
                });
            }
            // Remote pools have no local inventory to populate. Existing
            // Integrated rows also need only their missing seed snapshot.
            (None, true) => {
                insert_pool_def(txn, name, def).await?;
                tracing::info!(pool_name = name, "Recorded Resource Pool seed definition");
            }
            // New — seed and snapshot.
            (None, false) => {
                define(txn, name, def).await?;
                insert_pool_def(txn, name, def).await?;
                tracing::info!(
                    pool_name = name,
                    "Seeded Resource Pool definition snapshot for pool"
                );
            }
        }
    }

    for name in stored.keys() {
        if !declared.contains_key(name) {
            instrumentation.emit(ConfigDefinitionDrifted {
                resource_kind: ConfigResourceKind::ResourcePool,
                drift_kind: ConfigDriftKind::Dropped,
                name: name.clone(),
                stored: None,
                declared: None,
            });
        }
    }

    Ok(())
}

pub async fn define(
    txn: &mut PgConnection,
    name: &str,
    def: &ResourcePoolDef,
) -> Result<(), DefineResourcePoolError> {
    if name == "pkey" {
        return Err(DefineResourcePoolError::InvalidArgument(
            "pkey pool is deprecated. Use ib_fabrics.default.pkeys as replacement".to_string(),
        ));
    }

    match (&def.prefix, &def.ranges) {
        // Neither is given
        (None, ranges) if ranges.is_empty() => {
            return Err(DefineResourcePoolError::InvalidArgument(
                "Please provide one of 'prefix' or 'ranges'".to_string(),
            ));
        }
        // Both are given
        (Some(_), ranges) if !ranges.is_empty() => {
            return Err(DefineResourcePoolError::InvalidArgument(
                "Please provide only one of 'prefix' or 'ranges'".to_string(),
            ));
        }
        // Just prefix
        (Some(prefix), _) => {
            define_by_prefix(txn, name, def.pool_type, prefix, def.delegate_prefix_len).await?;
        }
        // Just ranges
        (None, ranges) => {
            for range in ranges {
                define_by_range(
                    txn,
                    name,
                    def.pool_type,
                    &range.start,
                    &range.end,
                    range.auto_assign,
                )
                .await?;
            }
        }
    }
    Ok(())
}

async fn define_by_prefix(
    txn: &mut PgConnection,
    name: &str,
    pool_type: ResourcePoolType,
    prefix: &str,
    delegate_prefix_len: Option<u8>,
) -> Result<(), DefineResourcePoolError> {
    match pool_type {
        ResourcePoolType::Ipv4 => {
            let values = expand_ip_prefix(prefix)
                .map_err(|e| DefineResourcePoolError::InvalidArgument(e.to_string()))?;
            let num_values = values.len();
            if num_values > MAX_POOL_SIZE {
                return Err(DefineResourcePoolError::TooBig(num_values, MAX_POOL_SIZE));
            }
            let pool = model::resource_pool::ResourcePool::new(
                name.to_string(),
                model::resource_pool::ValueType::Ipv4,
            );
            populate(&pool, txn, values, true).await?;
            tracing::debug!(
                pool_name = name,
                prefix,
                value_count = num_values,
                "Populated IPv4 resource pool from prefix"
            );
        }
        ResourcePoolType::Ipv6 => {
            let values = expand_ipv6_prefix(prefix)?;
            let num_values = values.len();
            let pool = model::resource_pool::ResourcePool::new(
                name.to_string(),
                model::resource_pool::ValueType::Ipv6,
            );
            populate(&pool, txn, values, true).await?;
            tracing::debug!(
                pool_name = name,
                prefix,
                value_count = num_values,
                "Populated IPv6 resource pool from prefix"
            );
        }
        ResourcePoolType::Ipv6Prefix => {
            let delegate_len = delegate_prefix_len.ok_or_else(|| {
                DefineResourcePoolError::InvalidArgument(
                    "Pool type 'ipv6prefix' requires 'delegate_prefix_len'".to_string(),
                )
            })?;
            let values = expand_ipv6_prefix_delegation(prefix, delegate_len)?;
            let num_values = values.len();
            let pool = model::resource_pool::ResourcePool::new(
                name.to_string(),
                model::resource_pool::ValueType::Ipv6Prefix,
            );
            populate(&pool, txn, values, true).await?;
            tracing::debug!(
                pool_name = name,
                prefix,
                delegation_prefix_length = delegate_len,
                value_count = num_values,
                "Populated IPv6 prefix delegation pool"
            );
        }
        ResourcePoolType::Integer => {
            return Err(DefineResourcePoolError::InvalidArgument(
                "Pool type 'integer' cannot take a prefix".to_string(),
            ));
        }
    }

    Ok(())
}

async fn define_by_range(
    txn: &mut PgConnection,
    name: &str,
    pool_type: ResourcePoolType,
    range_start: &str,
    range_end: &str,
    auto_assign: bool,
) -> Result<(), DefineResourcePoolError> {
    match pool_type {
        ResourcePoolType::Ipv4 => {
            let values = expand_ip_range(range_start, range_end)
                .map_err(|e| DefineResourcePoolError::InvalidArgument(e.to_string()))?;
            let num_values = values.len();
            if num_values > MAX_POOL_SIZE {
                return Err(DefineResourcePoolError::TooBig(num_values, MAX_POOL_SIZE));
            }
            let pool = model::resource_pool::ResourcePool::new(
                name.to_string(),
                model::resource_pool::ValueType::Ipv4,
            );
            populate(&pool, txn, values, auto_assign).await?;
            tracing::debug!(
                pool_name = name,
                range_start,
                range_end,
                value_count = num_values,
                "Populated IPv4 resource pool from range"
            );
        }
        ResourcePoolType::Ipv6 => {
            let values = expand_ipv6_range(range_start, range_end)?;
            let num_values = values.len();
            let pool = model::resource_pool::ResourcePool::new(
                name.to_string(),
                model::resource_pool::ValueType::Ipv6,
            );
            populate(&pool, txn, values, auto_assign).await?;
            tracing::debug!(
                pool_name = name,
                range_start,
                range_end,
                value_count = num_values,
                "Populated IPv6 resource pool from range"
            );
        }
        ResourcePoolType::Ipv6Prefix => {
            let values = expand_ipv6_prefix_range(range_start, range_end)?;
            let num_values = values.len();
            let pool = model::resource_pool::ResourcePool::new(
                name.to_string(),
                model::resource_pool::ValueType::Ipv6Prefix,
            );
            populate(&pool, txn, values, auto_assign).await?;
            tracing::debug!(
                pool_name = name,
                range_start,
                range_end,
                value_count = num_values,
                "Populated IPv6 prefix pool from range"
            );
        }
        ResourcePoolType::Integer => {
            let values = expand_int_range(range_start, range_end)
                .map_err(|e| DefineResourcePoolError::InvalidArgument(e.to_string()))?;
            let num_values = values.len();
            if num_values > MAX_POOL_SIZE {
                return Err(DefineResourcePoolError::TooBig(num_values, MAX_POOL_SIZE));
            }
            let pool = model::resource_pool::ResourcePool::new(
                name.to_string(),
                model::resource_pool::ValueType::Integer,
            );
            populate(&pool, txn, values, auto_assign).await?;
            tracing::debug!(
                pool_name = name,
                value_count = num_values,
                "Populated int resource pool"
            );
        }
    }
    Ok(())
}

// Expands a string like "10.180.62.1/26" into all the ip addresses it covers
fn expand_ip_prefix(network: &str) -> Result<Vec<Ipv4Addr>, eyre::Report> {
    let n: ipnetwork::IpNetwork = network.parse()?;
    let (start_addr, end_addr) = match (n.network(), n.broadcast()) {
        (IpAddr::V4(start), IpAddr::V4(end)) => (start, end),
        _ => {
            eyre::bail!("invalid IPv4 network: {network}");
        }
    };
    let start: u32 = start_addr.into();
    let end: u32 = end_addr.into();
    Ok((start..end).map(Ipv4Addr::from).collect())
}

// All the IPv4 addresses between start_s and end_s
fn expand_ip_range(start_s: &str, end_s: &str) -> Result<Vec<Ipv4Addr>, eyre::Report> {
    let start_addr: Ipv4Addr = start_s.parse()?;
    let end_addr: Ipv4Addr = end_s.parse()?;
    let start: u32 = start_addr.into();
    let end: u32 = end_addr.into();
    Ok((start..end).map(Ipv4Addr::from).collect())
}

// expand_ipv6_prefix is the IPv6 variant of the expand_ip_prefix
// function, expanding an IPv6 prefix into all addresses it covers.
fn expand_ipv6_prefix(network: &str) -> Result<Vec<Ipv6Addr>, DefineResourcePoolError> {
    let n: ipnetwork::IpNetwork = network.parse().map_err(|e: ipnetwork::IpNetworkError| {
        DefineResourcePoolError::InvalidArgument(e.to_string())
    })?;
    let (start_addr, end_addr, prefix_len) = match n {
        ipnetwork::IpNetwork::V6(v6) => (v6.network(), v6.broadcast(), v6.prefix()),
        _ => {
            return Err(DefineResourcePoolError::InvalidArgument(format!(
                "Invalid IPv6 network: {network}"
            )));
        }
    };

    // Compute the number of addresses this prefix would produce
    // and reject if it exceeds MAX_POOL_SIZE -- there's no point
    // in attempting otherwise. I guess in theory there might also
    // be concerns for OOMing and such if a prefix was too small
    // and we ranged out like 18.4 quintillion addresses, so doing
    // a check against MAX_POOL_SIZE helps to keep that.. in check.
    let host_bits = 128 - prefix_len as u32;
    let num_addresses = 1u128.checked_shl(host_bits).unwrap_or(u128::MAX);
    if num_addresses > MAX_POOL_SIZE as u128 {
        return Err(DefineResourcePoolError::TooBig(
            usize::try_from(num_addresses).unwrap_or(usize::MAX),
            MAX_POOL_SIZE,
        ));
    }

    let start: u128 = start_addr.into();
    let end: u128 = end_addr.into();

    // Unlike IPv4, IPv6 has no broadcast address, so we include
    // all addresses in the prefix (inclusive range) -- this is
    // different from expand_ip_prefix_above, so worth calling
    // it out so someone doesn't think it's a bug.
    Ok((start..=end).map(Ipv6Addr::from).collect())
}

// expand_ipv6_range is the IPv6 variant of expand_ip_range,
// expanding the IPv6 addresses between start_s and end_s.
fn expand_ipv6_range(start_s: &str, end_s: &str) -> Result<Vec<Ipv6Addr>, DefineResourcePoolError> {
    let start_addr: Ipv6Addr = start_s.parse().map_err(|e: std::net::AddrParseError| {
        DefineResourcePoolError::InvalidArgument(e.to_string())
    })?;
    let end_addr: Ipv6Addr = end_s.parse().map_err(|e: std::net::AddrParseError| {
        DefineResourcePoolError::InvalidArgument(e.to_string())
    })?;
    let start: u128 = start_addr.into();
    let end: u128 = end_addr.into();

    let count = end.saturating_sub(start);
    if count > MAX_POOL_SIZE as u128 {
        return Err(DefineResourcePoolError::TooBig(
            usize::try_from(count).unwrap_or(usize::MAX),
            MAX_POOL_SIZE,
        ));
    }

    Ok((start..end).map(Ipv6Addr::from).collect())
}

// expand_ipv6_prefix_delegation expands a parent IPv6 prefix into
// sub-prefixes of the given delegation length. For example, "fd00::/48"
// with delegate_len=64 produces all 65,536 /64 sub-prefixes within that /48.
fn expand_ipv6_prefix_delegation(
    parent: &str,
    delegate_len: u8,
) -> Result<Vec<Ipv6Network>, DefineResourcePoolError> {
    let n: ipnetwork::IpNetwork = parent.parse().map_err(|e: ipnetwork::IpNetworkError| {
        DefineResourcePoolError::InvalidArgument(e.to_string())
    })?;
    let parent_net = match n {
        ipnetwork::IpNetwork::V6(v6) => v6,
        _ => {
            return Err(DefineResourcePoolError::InvalidArgument(format!(
                "Invalid IPv6 network: {parent}"
            )));
        }
    };

    let parent_len = parent_net.prefix();
    if delegate_len <= parent_len {
        return Err(DefineResourcePoolError::InvalidArgument(format!(
            "Delegation prefix length /{delegate_len} must be longer than parent prefix length /{parent_len}"
        )));
    }
    if delegate_len > 128 {
        return Err(DefineResourcePoolError::InvalidArgument(format!(
            "Delegation prefix length /{delegate_len} exceeds maximum /128"
        )));
    }

    // Number of sub-prefixes == 2^(delegate_len - parent_len).
    let sub_bits = (delegate_len - parent_len) as u32;
    let count = 1u128.checked_shl(sub_bits).unwrap_or(u128::MAX);
    if count > MAX_POOL_SIZE as u128 {
        return Err(DefineResourcePoolError::TooBig(
            usize::try_from(count).unwrap_or(usize::MAX),
            MAX_POOL_SIZE,
        ));
    }

    // And now step between consecutive sub-prefix network addresses.
    let step = 1u128 << (128 - delegate_len as u32);
    let base: u128 = parent_net.network().into();

    let mut prefixes = Vec::with_capacity(count as usize);
    for i in 0..count {
        let addr = Ipv6Addr::from(base + i * step);
        let net = Ipv6Network::new(addr, delegate_len)
            .map_err(|e| DefineResourcePoolError::InvalidArgument(e.to_string()))?;
        prefixes.push(net);
    }
    Ok(prefixes)
}

// expand_ipv6_prefix_range expands a range of IPv6 prefixes. Both
// endpoints must be CIDR notation with the same prefix length and
// properly aligned (no stray host bits). Uses exclusive end, matching
// the convention of the other type's range-expansion functions.
fn expand_ipv6_prefix_range(
    start_s: &str,
    end_s: &str,
) -> Result<Vec<Ipv6Network>, DefineResourcePoolError> {
    let start_net: Ipv6Network = start_s.parse().map_err(|e: ipnetwork::IpNetworkError| {
        DefineResourcePoolError::InvalidArgument(e.to_string())
    })?;
    let end_net: Ipv6Network = end_s.parse().map_err(|e: ipnetwork::IpNetworkError| {
        DefineResourcePoolError::InvalidArgument(e.to_string())
    })?;

    let prefix_len = start_net.prefix();
    if end_net.prefix() != prefix_len {
        return Err(DefineResourcePoolError::InvalidArgument(format!(
            "Range endpoints have different prefix lengths: /{} vs /{}",
            prefix_len,
            end_net.prefix()
        )));
    }

    // Verify alignment prefix alignment -- the specified IP must equal
    // the network address (i.e. no host bits set); Ipv6Network::parse()
    // accepts "fd00::1/64" but that's a host address, not a valid network
    // prefix.
    if start_net.ip() != start_net.network() {
        return Err(DefineResourcePoolError::InvalidArgument(format!(
            "Start prefix {start_s} has host bits set"
        )));
    }
    if end_net.ip() != end_net.network() {
        return Err(DefineResourcePoolError::InvalidArgument(format!(
            "End prefix {end_s} has host bits set"
        )));
    }

    let start_addr: u128 = start_net.network().into();
    let end_addr: u128 = end_net.network().into();

    if end_addr <= start_addr {
        return Err(DefineResourcePoolError::InvalidArgument(
            "End prefix must be greater than start prefix".to_string(),
        ));
    }

    // The order check rejects /0 before this would shift by 128 bits.
    let step = 1u128 << (128 - prefix_len as u32);
    let count = (end_addr - start_addr) / step;
    if count > MAX_POOL_SIZE as u128 {
        return Err(DefineResourcePoolError::TooBig(
            usize::try_from(count).unwrap_or(usize::MAX),
            MAX_POOL_SIZE,
        ));
    }

    let mut prefixes = Vec::with_capacity(count as usize);
    for i in 0..count {
        let addr = Ipv6Addr::from(start_addr + i * step);
        let net = Ipv6Network::new(addr, prefix_len)
            .map_err(|e| DefineResourcePoolError::InvalidArgument(e.to_string()))?;
        prefixes.push(net);
    }
    Ok(prefixes)
}

// All the numbers between start_s and end_s
fn expand_int_range(start_s: &str, end_s: &str) -> Result<Vec<i64>, eyre::Report> {
    let start = resource_pool::parse_integer_range_bound(start_s)?;
    let end = resource_pool::parse_integer_range_bound(end_s)?;
    Ok((start..end).collect())
}

/// Build shared pool handles after checking mandatory pool readiness. Integrated
/// or unbound pools need free local values; remote pools need an accepted definition.
pub async fn create_common_pools<DB>(
    conn: &mut DB,
    ib_fabric_ids: HashSet<String>,
) -> eyre::Result<Arc<CommonPools>>
where
    for<'db> &'db mut DB: DbReader<'db>,
{
    let mut pool_names = Vec::new();

    let pool_loopback_ip: Arc<ResourcePool<IpAddr>> =
        Arc::new(ResourcePool::new(LOOPBACK_IP.to_string(), ValueType::Ipv4));
    pool_names.push(pool_loopback_ip.name().to_string());
    let pool_loopback_ip_v6: Arc<ResourcePool<Ipv6Addr>> = Arc::new(ResourcePool::new(
        LOOPBACK_IP_V6.to_string(),
        ValueType::Ipv6,
    ));
    let pool_vlan_id: Arc<ResourcePool<i16>> =
        Arc::new(ResourcePool::new(VLANID.to_string(), ValueType::Integer));
    pool_names.push(pool_vlan_id.name().to_string());
    let pool_vni: Arc<ResourcePool<i32>> =
        Arc::new(ResourcePool::new(VNI.to_string(), ValueType::Integer));
    pool_names.push(pool_vni.name().to_string());
    let pool_vpc_vni: Arc<ResourcePool<i32>> =
        Arc::new(ResourcePool::new(VPC_VNI.to_string(), ValueType::Integer));
    pool_names.push(pool_vpc_vni.name().to_string());
    let pool_fnn_asn: Arc<ResourcePool<u32>> =
        Arc::new(ResourcePool::new(FNN_ASN.to_string(), ValueType::Integer));

    let pool_dpa_vni: Arc<ResourcePool<i32>> =
        Arc::new(ResourcePool::new(DPA_VNI.to_string(), ValueType::Integer));

    let pool_vpc_dpu_loopback_ip: Arc<ResourcePool<IpAddr>> = Arc::new(ResourcePool::new(
        VPC_DPU_LOOPBACK.to_string(),
        ValueType::Ipv4,
    ));

    let pool_external_vpc_vni: Arc<ResourcePool<i32>> = Arc::new(ResourcePool::new(
        EXTERNAL_VPC_VNI.to_string(),
        ValueType::Integer,
    ));

    // Mandatory pools need local capacity when Integrated or unbound, and an
    // accepted provider definition when remote.
    for name in &pool_names {
        match binding::load(&mut *conn, name).await? {
            Some(binding) if binding.backend_kind.uses_provider() => {
                // Local inventory cannot establish remote readiness. Provider
                // capacity is checked when allocating.
                if registration::latest_accepted(&mut *conn, binding.binding_id)
                    .await?
                    .is_none()
                {
                    eyre::bail!("remote resource pool '{name}' has no accepted definition");
                }
            }
            _ => {
                if stats(&mut *conn, name).await?.free == 0 {
                    eyre::bail!(
                        "resource pool '{name}' missing or full. edit config file and restart"
                    );
                }
            }
        }
    }

    // It's ok for IB partition pools to be missing or full - as long as nobody tries to use partitions
    let pkey_pools: Arc<HashMap<String, ResourcePool<u16>>> = Arc::new(
        ib_fabric_ids
            .into_iter()
            .map(|fabric_id| {
                (
                    fabric_id.clone(),
                    ResourcePool::new(
                        resource_pool::common::ib_pkey_pool_name(&fabric_id),
                        ValueType::Integer,
                    ),
                )
            })
            .collect(),
    );

    Ok(Arc::new(CommonPools {
        ethernet: EthernetPools {
            pool_loopback_ip,
            pool_loopback_ip_v6,
            pool_vlan_id,
            pool_vni,
            pool_vpc_vni,
            pool_external_vpc_vni,
            pool_dpa_vni,
            pool_fnn_asn,
            pool_vpc_dpu_loopback_ip,
        },
        infiniband: IbPools { pkey_pools },
    }))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;
    use std::str::FromStr;

    use carbide_instrument::MetricKind;
    use carbide_instrument::testing::{MetricsCapture, capture_logs, capture_logs_async};
    use carbide_test_support::Outcome::*;
    use carbide_test_support::query_counter::count_queries;
    use carbide_test_support::{
        Case, Check, check_cases, check_cases_async, check_values, value_scenarios,
    };
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    use super::*;
    use crate::TransactionVending as _;
    use crate::db_read::PgPoolReader;

    /// Consecutive values fold into one range per assignment partition. A gap or
    /// a change of partition starts a new range, values order as numbers and
    /// other pools are left out.
    #[crate::sqlx_test]
    async fn integer_ranges_fold_consecutive_values_by_partition(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let pool_handle = ResourcePool::<i32>::new("ranges".to_owned(), ValueType::Integer);
        let other = ResourcePool::<i32>::new("other-ranges".to_owned(), ValueType::Integer);
        let unrelated = ResourcePool::<Ipv4Addr>::new("unrelated-ip".to_owned(), ValueType::Ipv4);
        let mut txn = pool.txn_begin().await?;
        populate(&pool_handle, &mut txn, vec![10, 11, 12], true).await?;
        populate(&pool_handle, &mut txn, vec![13, 14], false).await?;
        populate(&pool_handle, &mut txn, vec![15, 9, 20], true).await?;
        populate(&other, &mut txn, vec![16], true).await?;
        populate(&unrelated, &mut txn, vec![Ipv4Addr::LOCALHOST], true).await?;
        txn.commit().await?;

        let range = |first, last, auto_assign| IntegerRange {
            first,
            last,
            auto_assign,
        };
        assert_eq!(
            integer_ranges(&pool, pool_handle.name()).await?,
            vec![
                range(9, 12, true),
                range(13, 14, false),
                range(15, 15, true),
                range(20, 20, true),
            ]
        );
        assert_eq!(integer_ranges(&pool, "missing").await?, vec![]);
        Ok(())
    }

    /// Compact lookup preserves gaps and inclusive endpoints even when intervals
    /// arrive nested or unsorted, without parsing values from another pool type.
    #[crate::sqlx_test]
    async fn range_overlap_uses_normalized_intervals_and_ignores_other_pool_types(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let pool_handle = ResourcePool::<i32>::new("range-overlap".to_owned(), ValueType::Integer);
        let unrelated = ResourcePool::<Ipv4Addr>::new("unrelated-ip".to_owned(), ValueType::Ipv4);
        let mut txn = pool.txn_begin().await?;
        populate(&pool_handle, &mut txn, vec![7], true).await?;
        populate(&unrelated, &mut txn, vec![Ipv4Addr::LOCALHOST], true).await?;
        txn.commit().await?;

        check_cases_async(
            [
                Case {
                    scenario: "empty intervals",
                    input: vec![],
                    expect: Yields(None),
                },
                Case {
                    scenario: "below first lower bound",
                    input: vec![(8, 10)],
                    expect: Yields(None),
                },
                Case {
                    scenario: "sparse gap",
                    input: vec![(0, 1), (9, 10)],
                    expect: Yields(None),
                },
                Case {
                    scenario: "inclusive point boundary",
                    input: vec![(7, 7)],
                    expect: Yields(Some(7)),
                },
                Case {
                    scenario: "matching interval after an earlier bucket",
                    input: vec![(0, 1), (7, 7)],
                    expect: Yields(Some(7)),
                },
                Case {
                    scenario: "unsorted overlaps and duplicate starts retain the largest upper end",
                    input: vec![(8, 8), (4, 6), (4, i64::MAX), (6, 6)],
                    expect: Yields(Some(7)),
                },
            ],
            |ranges| {
                let pool = &pool;
                let pool_handle = &pool_handle;
                async move {
                    let mut connection = pool.acquire().await.expect("membership connection");
                    let overlap = find_pool_overlap_with_ranges(
                        &mut *connection,
                        pool_handle.name(),
                        &ranges,
                    )
                    .await
                    .expect("membership query succeeds with unrelated noninteger values");
                    Ok::<_, ()>(overlap)
                }
            },
        )
        .await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 50)]
    async fn test_parallel() -> Result<(), eyre::Report> {
        // We can't use #[sqlx::test] here because we need a multi-threaded
        // executor with 50 worker threads. Instead we manage the test database
        // lifecycle manually, using a random name so multiple test runs (or
        // parallel CI jobs) never collide on the same Postgres instance.
        let base_url = std::env::var("DATABASE_URL")?;
        // ResourcePool.name is varchar(32), so keep the DB name short.
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let db_name = format!("test_par_{short_id}");
        let base_options = PgConnectOptions::from_str(&base_url)?;

        let admin = PgPoolOptions::new()
            .connect_with(base_options.clone())
            .await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE \"{db_name}\""
        )))
        .execute(&admin)
        .await?;
        let db_pool = PgPoolOptions::new()
            .connect_with(base_options.database(&db_name))
            .await?;
        crate::migrations::migrate(&db_pool).await?;

        let mut txn = db_pool.txn_begin().await?;
        let pool = Arc::new(ResourcePool::new(db_name.clone(), ValueType::Integer));

        crate::resource_pool::populate(
            &pool,
            &mut txn,
            (1..=5_000).map(|i| i.to_string()).collect(),
            true,
        )
        .await?;
        txn.commit().await?;

        let mut handles = Vec::with_capacity(50);
        let all_values = Arc::new(tokio::sync::Mutex::new(HashSet::new()));
        for i in 0..50 {
            let all_values = all_values.clone();
            let p = pool.clone();
            let db_pool_c = db_pool.clone();
            let handle = tokio::task::spawn(async move {
                let mut got = Vec::with_capacity(100);
                for _ in 0..100 {
                    let mut txn = db_pool_c.txn_begin().await.unwrap();
                    got.push(
                        crate::resource_pool::allocate(
                            &p,
                            &mut txn,
                            OwnerType::Machine,
                            &i.to_string(),
                            None,
                        )
                        .await
                        .unwrap(),
                    );
                    txn.commit().await.unwrap();
                }
                all_values.lock().await.extend(got.clone());
            });
            handles.push(handle);
        }
        futures::future::join_all(handles).await;
        drop(pool);
        db_pool.close().await;

        assert_eq!(all_values.lock().await.len(), 5_000);

        // WITH (FORCE) terminates any lingering backends before dropping,
        // avoiding the flaky "database is being accessed by other users" error.
        let drop_stmt = format!("DROP DATABASE \"{db_name}\" WITH (FORCE)");
        sqlx::query(sqlx::AssertSqlSafe(drop_stmt))
            .execute(&admin)
            .await?;
        admin.close().await;
        Ok(())
    }

    const RESOURCE_POOL_LIFECYCLE_FAILURES_METRIC: &str =
        "carbide_resource_pool_lifecycle_failures_total";
    const RESOURCE_POOL_LIFECYCLE_FAILURES_DESCRIPTION: &str = "Number of resource pool lifecycle failures, by operation, failure, failure policy, allocation mode, and value type.";
    const RESOURCE_POOL_LIFECYCLE_FAILURE_LABELS: [&str; 5] = [
        "operation",
        "failure",
        "failure_policy",
        "allocation_mode",
        "value_type",
    ];

    fn assert_shared_failure_metric_contract<E: Event>(event: E) {
        assert_eq!(
            E::METRIC_NAME,
            Some(RESOURCE_POOL_LIFECYCLE_FAILURES_METRIC)
        );
        assert_eq!(E::METRIC, MetricKind::Counter);
        assert_eq!(E::DESCRIBE, RESOURCE_POOL_LIFECYCLE_FAILURES_DESCRIPTION);
        assert_eq!(E::COMPONENT, "nico-api");

        let labels = event.labels();
        let label_keys = labels
            .as_ref()
            .iter()
            .map(|label| label.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(label_keys, RESOURCE_POOL_LIFECYCLE_FAILURE_LABELS);
    }

    #[test]
    fn resource_pool_failure_events_share_one_metric_contract() {
        assert_shared_failure_metric_contract(ResourcePoolExhausted {
            operation: ResourcePoolOperation::Allocate,
            failure: ResourcePoolFailure::Exhausted,
            failure_policy: ResourcePoolFailurePolicy::Required,
            allocation_mode: ResourcePoolAllocationMode::Automatic,
            value_type: ResourcePoolValueType::Integer,
            owner_id: "owner".to_string(),
            pool: "pool".to_string(),
        });
        assert_shared_failure_metric_contract(ResourcePoolRequestedVniUnavailable {
            operation: ResourcePoolOperation::Allocate,
            failure: ResourcePoolFailure::RequestedValueUnavailable,
            failure_policy: ResourcePoolFailurePolicy::Required,
            allocation_mode: ResourcePoolAllocationMode::Requested,
            value_type: ResourcePoolValueType::Integer,
            owner_id: "owner".to_string(),
            pool: "pool".to_string(),
            requested_vni: 42,
        });
        assert_shared_failure_metric_contract(ResourcePoolAllocationFailed {
            operation: ResourcePoolOperation::Allocate,
            failure: ResourcePoolFailure::Database,
            failure_policy: ResourcePoolFailurePolicy::Required,
            allocation_mode: ResourcePoolAllocationMode::Automatic,
            value_type: ResourcePoolValueType::Integer,
            owner_id: "owner".to_string(),
            error: "database unavailable".to_string(),
            pool: "pool".to_string(),
        });
        assert_shared_failure_metric_contract(ResourcePoolReleaseFailed {
            operation: ResourcePoolOperation::Release,
            failure: ResourcePoolFailure::Database,
            failure_policy: ResourcePoolFailurePolicy::Required,
            allocation_mode: ResourcePoolAllocationMode::NotApplicable,
            value_type: ResourcePoolValueType::Ipv4,
            error: "database unavailable".to_string(),
            pool: "pool".to_string(),
            value: "192.0.2.1".to_string(),
        });
        assert_shared_failure_metric_contract(DpuAsnAllocationFailed {
            operation: ResourcePoolOperation::Allocate,
            failure: ResourcePoolFailure::Exhausted,
            failure_policy: ResourcePoolFailurePolicy::BestEffort,
            allocation_mode: ResourcePoolAllocationMode::Automatic,
            value_type: ResourcePoolValueType::Integer,
            stable_machine_id: "dpu-1".to_string(),
            error: "pool exhausted".to_string(),
        });
    }

    #[test]
    fn requested_vni_unavailable_preserves_diagnostic_and_counter_schema() {
        let metrics = MetricsCapture::owned();
        let logs = capture_logs(|| {
            emit_requested_vni_unavailable(
                metrics.instrumentation(),
                ValueType::Integer,
                "vpc-1",
                42,
                "vpc-vni",
            );
        });

        assert_eq!(logs.len(), 1);
        let log = &logs[0];
        assert_eq!(log.metadata_name, "resource_pool_requested_vni_unavailable");
        assert_eq!(log.message, "invalid pool value requested, cannot allocate");
        assert_eq!(
            log.field("event_name"),
            Some("resource_pool_requested_vni_unavailable")
        );
        assert_eq!(
            log.field("metric_name"),
            Some(RESOURCE_POOL_LIFECYCLE_FAILURES_METRIC)
        );
        assert_eq!(log.field("owner_id"), Some("vpc-1"));
        assert_eq!(log.field("pool"), Some("vpc-vni"));
        assert_eq!(log.field("requested_vni"), Some("42"));
        assert_eq!(log.field("failure_policy"), Some("required"));
        assert_eq!(
            metrics.counter_delta(
                RESOURCE_POOL_LIFECYCLE_FAILURES_METRIC,
                &[
                    ("operation", "allocate"),
                    ("failure", "requested_value_unavailable"),
                    ("failure_policy", "required"),
                    ("allocation_mode", "requested"),
                    ("value_type", "integer"),
                ],
            ),
            1.0
        );
    }

    #[derive(Debug, Clone, Copy)]
    enum PolicySpecificFailureInput {
        Release,
        BestEffortDpuAsn,
    }

    impl PolicySpecificFailureInput {
        fn metric_labels(self) -> [(&'static str, &'static str); 5] {
            match self {
                Self::Release => [
                    ("operation", "release"),
                    ("failure", "database"),
                    ("failure_policy", "required"),
                    ("allocation_mode", "not_applicable"),
                    ("value_type", "ipv4"),
                ],
                Self::BestEffortDpuAsn => [
                    ("operation", "allocate"),
                    ("failure", "exhausted"),
                    ("failure_policy", "best_effort"),
                    ("allocation_mode", "automatic"),
                    ("value_type", "integer"),
                ],
            }
        }
    }

    #[derive(Debug, PartialEq)]
    struct PolicySpecificFailureRecord {
        metadata_name: String,
        event_name: Option<String>,
        metric_name: Option<String>,
        level: tracing::Level,
        message: String,
        operation: Option<String>,
        failure: Option<String>,
        failure_policy: Option<String>,
        allocation_mode: Option<String>,
        value_type: Option<String>,
        counter_delta: f64,
    }

    #[test]
    fn policy_specific_resource_pool_failures_preserve_their_log_contracts() {
        check_values(
            [
                Check {
                    scenario: "release failure",
                    input: PolicySpecificFailureInput::Release,
                    expect: PolicySpecificFailureRecord {
                        metadata_name: "resource_pool_release_failed".to_string(),
                        event_name: Some("resource_pool_release_failed".to_string()),
                        metric_name: Some(RESOURCE_POOL_LIFECYCLE_FAILURES_METRIC.to_string()),
                        level: tracing::Level::ERROR,
                        message: "Error releasing value to resource pool".to_string(),
                        operation: Some("release".to_string()),
                        failure: Some("database".to_string()),
                        failure_policy: Some("required".to_string()),
                        allocation_mode: Some("not_applicable".to_string()),
                        value_type: Some("ipv4".to_string()),
                        counter_delta: 1.0,
                    },
                },
                Check {
                    scenario: "best-effort DPU ASN allocation",
                    input: PolicySpecificFailureInput::BestEffortDpuAsn,
                    expect: PolicySpecificFailureRecord {
                        metadata_name: "dpu_asn_allocation_failed".to_string(),
                        event_name: Some("dpu_asn_allocation_failed".to_string()),
                        metric_name: Some(RESOURCE_POOL_LIFECYCLE_FAILURES_METRIC.to_string()),
                        level: tracing::Level::INFO,
                        message: "Failed to allocate asn for dpu".to_string(),
                        operation: Some("allocate".to_string()),
                        failure: Some("exhausted".to_string()),
                        failure_policy: Some("best_effort".to_string()),
                        allocation_mode: Some("automatic".to_string()),
                        value_type: Some("integer".to_string()),
                        counter_delta: 1.0,
                    },
                },
            ],
            |input| {
                let metrics = MetricsCapture::owned();
                let logs = capture_logs(|| match input {
                    PolicySpecificFailureInput::Release => {
                        metrics.instrumentation().emit(ResourcePoolReleaseFailed {
                            operation: ResourcePoolOperation::Release,
                            failure: ResourcePoolFailure::Database,
                            failure_policy: ResourcePoolFailurePolicy::Required,
                            allocation_mode: ResourcePoolAllocationMode::NotApplicable,
                            value_type: ResourcePoolValueType::Ipv4,
                            error: "database unavailable".to_string(),
                            pool: "lo-ip".to_string(),
                            value: "192.0.2.10".to_string(),
                        });
                    }
                    PolicySpecificFailureInput::BestEffortDpuAsn => {
                        let error: ResourcePoolDatabaseError = ResourcePoolError::Empty.into();
                        emit_best_effort_dpu_asn_allocation_failure(
                            metrics.instrumentation(),
                            ValueType::Integer,
                            "dpu-1",
                            &error,
                        );
                    }
                });
                assert_eq!(logs.len(), 1);
                let log = &logs[0];
                let operation = log.field("operation").map(str::to_string);
                let failure = log.field("failure").map(str::to_string);
                let failure_policy = log.field("failure_policy").map(str::to_string);
                let allocation_mode = log.field("allocation_mode").map(str::to_string);
                let value_type = log.field("value_type").map(str::to_string);
                PolicySpecificFailureRecord {
                    metadata_name: log.metadata_name.clone(),
                    event_name: log.field("event_name").map(str::to_string),
                    metric_name: log.field("metric_name").map(str::to_string),
                    level: log.level,
                    message: log.message.clone(),
                    operation,
                    failure,
                    failure_policy,
                    allocation_mode,
                    value_type,
                    counter_delta: metrics.counter_delta(
                        RESOURCE_POOL_LIFECYCLE_FAILURES_METRIC,
                        &input.metric_labels(),
                    ),
                }
            },
        );
    }

    #[crate::sqlx_test]
    async fn stale_release_preserves_reallocated_value(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let resource_pool =
            ResourcePool::new("owner-checked-release".to_string(), ValueType::Integer);
        let mut txn = pool.txn_begin().await?;
        populate(&resource_pool, &mut txn, vec![1], true).await?;
        let value = allocate(&resource_pool, &mut txn, OwnerType::Machine, "A", None).await?;
        txn.commit().await?;

        let mut new_owner = pool.txn_begin().await?;
        assert_eq!(
            release(
                &Instrumentation::noop(),
                &resource_pool,
                &mut new_owner,
                value,
                OwnerType::Machine,
                "A"
            )
            .await?,
            ConditionalWrite::Applied(())
        );
        let value = allocate(
            &resource_pool,
            &mut new_owner,
            OwnerType::Machine,
            "B",
            None,
        )
        .await?;
        let allocated: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
            "SELECT allocated FROM resource_pool WHERE name = $1 AND value = $2",
        )
        .bind(resource_pool.name())
        .bind(value.to_string())
        .fetch_one(new_owner.as_mut())
        .await?;
        let allocation = allocation::list(
            new_owner.as_mut(),
            resource_pool.name(),
            None,
            NonZeroU16::new(1).unwrap(),
        )
        .await?
        .remove(0);

        let new_owner_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *new_owner)
            .await?;
        let mut stale_txn = pool.txn_begin().await?;
        let stale_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *stale_txn)
            .await?;
        let stale_release = async {
            let result = release(
                &Instrumentation::noop(),
                &resource_pool,
                &mut stale_txn,
                value,
                OwnerType::Machine,
                "A",
            )
            .await?;
            stale_txn.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(result)
        };
        let commit_new_owner = async {
            // A's release sees its previous allocation, then waits for B's
            // allocation. PostgreSQL must recheck ownership after that wait.
            loop {
                let blocked: bool = sqlx::query_scalar("SELECT $1 = ANY(pg_blocking_pids($2))")
                    .bind(new_owner_pid)
                    .bind(stale_pid)
                    .fetch_one(&pool)
                    .await?;
                if blocked {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            new_owner
                .commit()
                .await
                .map_err(Box::<dyn std::error::Error>::from)
        };
        let (result, committed) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(stale_release, commit_new_owner)
        })
        .await
        .expect("the stale release must finish after the new allocation commits");
        committed?;
        assert_eq!(
            result?,
            ConditionalWrite::NotApplied(ResourcePoolAllocationNotOwned)
        );
        assert_eq!(
            allocation::load(&pool, allocation.allocation_id)
                .await?
                .as_ref(),
            Some(&allocation)
        );

        let mut txn = pool.txn_begin().await?;
        assert_eq!(
            release(
                &Instrumentation::noop(),
                &resource_pool,
                &mut txn,
                value,
                OwnerType::Vpc,
                "B"
            )
            .await?,
            ConditionalWrite::NotApplied(ResourcePoolAllocationNotOwned)
        );
        txn.commit().await?;
        assert_eq!(
            allocation::load(&pool, allocation.allocation_id).await?,
            Some(allocation)
        );
        let entry = find_value(&pool, &value.to_string()).await?.remove(0);
        assert_eq!(
            entry.state.0,
            ResourcePoolEntryState::Allocated {
                owner: "B".to_string(),
                owner_type: OwnerType::Machine.to_string(),
            }
        );
        assert_eq!(entry.allocated, Some(allocated));
        Ok(())
    }

    #[crate::sqlx_test]
    async fn release_without_an_allocation_is_not_applied(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let resource_pool =
            ResourcePool::new("no-allocation-release".to_string(), ValueType::Integer);
        let mut txn = pool.txn_begin().await?;
        populate(&resource_pool, &mut txn, vec![1], true).await?;
        txn.commit().await?;
        check_cases_async(
            [("already free", 1), ("missing", 2)].map(|(scenario, value)| Case {
                scenario,
                input: value,
                expect: Yields(ConditionalWrite::NotApplied(ResourcePoolAllocationNotOwned)),
            }),
            |value| {
                let pool = &pool;
                let resource_pool = &resource_pool;
                async move {
                    let mut txn = pool.txn_begin().await.expect("begin release transaction");
                    let result = release(
                        &Instrumentation::noop(),
                        resource_pool,
                        &mut txn,
                        value,
                        OwnerType::Machine,
                        "A",
                    )
                    .await
                    .expect("release query succeeds");
                    txn.commit().await.expect("commit release transaction");
                    Ok::<_, ()>(result)
                }
            },
        )
        .await;
        assert_eq!(
            find_value(&pool, "1").await?[0].state.0,
            ResourcePoolEntryState::Free
        );
        assert!(find_value(&pool, "2").await?.is_empty());
        Ok(())
    }

    // `capture_logs_async` wraps only `release`, whose await uses this
    // connection. No unrelated work runs while the connection is held.
    #[crate::sqlx_test]
    async fn release_database_failure_emits_at_database_boundary(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut connection = pool.acquire().await?;
        // `sqlx_test` gives this case its own database. Hiding the table forces
        // `release` through its production error boundary without affecting
        // another test.
        sqlx::query("ALTER TABLE resource_pool RENAME TO unavailable_resource_pool")
            .execute(connection.as_mut())
            .await?;

        let resource_pool =
            ResourcePool::<IpAddr>::new("release-test".to_string(), ValueType::Ipv4);
        let value: IpAddr = "192.0.2.10".parse()?;
        let metrics = MetricsCapture::owned();
        let (result, logs) = capture_logs_async(release(
            metrics.instrumentation(),
            &resource_pool,
            connection.as_mut(),
            value,
            OwnerType::Machine,
            "test-owner",
        ))
        .await;

        let returned_error = result.expect_err("the renamed table must make release fail");
        assert!(
            returned_error
                .to_string()
                .contains("UPDATE resource_pool SET"),
            "the returned error retains its query context"
        );
        let event_logs = logs
            .iter()
            .filter(|log| log.metadata_name == "resource_pool_release_failed")
            .collect::<Vec<_>>();
        assert_eq!(event_logs.len(), 1);
        let log = event_logs[0];
        assert_eq!(log.level, tracing::Level::ERROR);
        assert_eq!(log.message, "Error releasing value to resource pool");
        assert_eq!(
            log.field("event_name"),
            Some("resource_pool_release_failed")
        );
        assert_eq!(
            log.field("metric_name"),
            Some(RESOURCE_POOL_LIFECYCLE_FAILURES_METRIC)
        );
        assert_eq!(log.field("failure_policy"), Some("required"));
        assert_eq!(log.field("pool"), Some("release-test"));
        assert_eq!(log.field("value"), Some("192.0.2.10"));
        let logged_error = log.field("error").expect("release error context");
        assert!(
            logged_error.contains("relation \"resource_pool\" does not exist"),
            "the Event retains the database cause"
        );
        assert!(
            !logged_error.contains("UPDATE"),
            "the Event omits the failed query"
        );
        assert!(
            !logged_error.contains('\n'),
            "the Event error remains single-line"
        );
        assert_eq!(
            metrics.counter_delta(
                RESOURCE_POOL_LIFECYCLE_FAILURES_METRIC,
                &[
                    ("operation", "release"),
                    ("failure", "database"),
                    ("failure_policy", "required"),
                    ("allocation_mode", "not_applicable"),
                    ("value_type", "ipv4"),
                ],
            ),
            1.0
        );

        Ok(())
    }

    /// A single successful auto-assign `allocate` must cost exactly one database
    /// round-trip. It previously cost two: a full-pool `stats()` pre-scan ran
    /// ahead of the allocation statement on every call. The pre-scan is now
    /// consulted only when the allocation statement returns no row, so the
    /// common success path is halved to a single query while the error mapping
    /// on the (rare) empty/unavailable path is unchanged.
    #[crate::sqlx_test]
    async fn allocate_issues_a_single_query(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::define::{Range, ResourcePoolDef, ResourcePoolType};

        // Define the pool in its own committed transaction so the counted
        // region below is nothing but the allocation.
        let mut txn = pool.txn_begin().await?;

        // A small auto-assign integer pool: 100..=104 (5 values).
        define(
            &mut txn,
            "test-query-count-pool",
            &ResourcePoolDef {
                prefix: None,
                ranges: vec![Range {
                    start: 100.to_string(),
                    end: 105.to_string(),
                    auto_assign: true,
                }],
                pool_type: ResourcePoolType::Integer,
                delegate_prefix_len: None,
            },
        )
        .await
        .unwrap();
        txn.commit().await?;

        let pool_handle =
            ResourcePool::<i64>::new("test-query-count-pool".to_string(), ValueType::Integer);

        // Measure exactly one successful allocation. The transaction lives
        // inside the counted future: BEGIN is queued without an executed
        // statement, and so is the rollback the drop performs, so neither
        // adds to the count.
        let (allocated, count) = count_queries(async {
            let mut txn = pool.txn_begin().await.expect("begin");
            allocate(
                &pool_handle,
                &mut txn,
                OwnerType::Machine,
                "test-owner",
                None,
            )
            .await
        })
        .await;

        let value = allocated?;
        assert!((100..105).contains(&value), "allocated value in range");

        println!("allocate() issued {count} sqlx query(ies)");
        assert_eq!(
            count, 1,
            "a successful auto-assign allocate must be a single round-trip"
        );
        Ok(())
    }

    /// An exhausted auto-assign pool must report [`ResourcePoolError::Empty`]
    /// (the variant callers such as `allocate_loopback_ip_v6` translate into
    /// `ResourceExhausted`). This behaviour used to come from the `stats()`
    /// pre-scan; it now comes from the allocation statement's `RowNotFound`.
    #[crate::sqlx_test]
    async fn allocate_empty_auto_assign_pool_is_empty_error(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::define::{Range, ResourcePoolDef, ResourcePoolType};

        let mut txn = pool.txn_begin().await?;

        // Pool with a single auto-assign value, which we drain.
        define(
            &mut txn,
            "test-empty-auto-pool",
            &ResourcePoolDef {
                prefix: None,
                ranges: vec![Range {
                    start: 1.to_string(),
                    end: 2.to_string(),
                    auto_assign: true,
                }],
                pool_type: ResourcePoolType::Integer,
                delegate_prefix_len: None,
            },
        )
        .await
        .unwrap();

        let pool_handle =
            ResourcePool::<i64>::new("test-empty-auto-pool".to_string(), ValueType::Integer);

        // Drain the only value.
        allocate(&pool_handle, &mut txn, OwnerType::Machine, "owner-1", None).await?;

        // The pool is now empty; auto-assign must report `Empty`.
        let err = allocate(&pool_handle, &mut txn, OwnerType::Machine, "owner-2", None)
            .await
            .expect_err("draining then allocating from an empty pool must error");

        assert!(
            matches!(
                err,
                ResourcePoolDatabaseError::ResourcePool(ResourcePoolError::Empty)
            ),
            "empty auto-assign pool must map to ResourcePoolError::Empty, got {err:?}"
        );

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn allocate_exact_preserves_assignment_partitions(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let pool_handle =
            ResourcePool::<i32>::new("test-exact-pool".to_string(), ValueType::Integer);
        for auto_assign in [true, false] {
            let mut txn = pool.txn_begin().await?;
            populate(&pool_handle, &mut txn, vec![41, 42], auto_assign).await?;
            let allocated =
                allocate_exact(&pool_handle, &mut txn, OwnerType::Vpc, "owner", 42).await?;
            assert_eq!(allocated, 42);

            if auto_assign {
                let result =
                    allocate_exact(&pool_handle, &mut txn, OwnerType::Vpc, "owner", 42).await;
                assert!(matches!(result, Err(DatabaseError::FailedPrecondition(_))));
            }

            let rows: Vec<(
                i32,
                sqlx::types::Json<ResourcePoolEntryState>,
                Option<bool>,
                bool,
            )> = sqlx::query_as(
                "SELECT value::integer, state, allocated = NOW(), auto_assign
                     FROM resource_pool WHERE name = $1 ORDER BY value::integer",
            )
            .bind(pool_handle.name())
            .fetch_all(&mut *txn)
            .await?;
            assert_eq!(
                rows,
                vec![
                    (
                        41,
                        sqlx::types::Json(ResourcePoolEntryState::Free),
                        None,
                        auto_assign,
                    ),
                    (
                        42,
                        sqlx::types::Json(ResourcePoolEntryState::Allocated {
                            owner: "owner".to_string(),
                            owner_type: OwnerType::Vpc.to_string(),
                        }),
                        Some(true),
                        auto_assign,
                    ),
                ],
                "auto_assign={auto_assign}",
            );
            txn.rollback().await?;
        }
        Ok(())
    }

    #[crate::sqlx_test]
    async fn find_owned_allocation_returns_typed_value_and_rejects_duplicates(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::define::{ResourcePoolDef, ResourcePoolType};

        let mut txn = pool.txn_begin().await?;
        define(
            &mut txn,
            "test-owned-ipv6-pool",
            &ResourcePoolDef {
                prefix: Some("2001:db8::/126".to_string()),
                ranges: Vec::new(),
                pool_type: ResourcePoolType::Ipv6,
                delegate_prefix_len: None,
            },
        )
        .await?;
        let pool_handle =
            ResourcePool::<Ipv6Addr>::new("test-owned-ipv6-pool".to_string(), ValueType::Ipv6);

        assert_eq!(
            find_owned_allocation(&pool_handle, &mut txn, OwnerType::Machine, "owner-1",).await?,
            None
        );
        let first = allocate(&pool_handle, &mut txn, OwnerType::Machine, "owner-1", None).await?;
        assert_eq!(
            find_owned_allocation(&pool_handle, &mut txn, OwnerType::Machine, "owner-1",).await?,
            Some(first)
        );

        allocate(&pool_handle, &mut txn, OwnerType::Machine, "owner-1", None).await?;
        let error = find_owned_allocation(&pool_handle, &mut txn, OwnerType::Machine, "owner-1")
            .await
            .expect_err("duplicate reservations for one owner must be rejected");
        assert!(matches!(
            error,
            ResourcePoolDatabaseError::Database(ref boxed)
                if matches!(boxed.as_ref(), DatabaseError::FailedPrecondition(_))
        ));

        txn.rollback().await?;
        Ok(())
    }

    /// Missing assignment modes remain distinct from unavailable requested values.
    #[crate::sqlx_test]
    async fn allocate_distinguishes_missing_ranges_from_unavailable_values(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::define::{Range, ResourcePoolDef, ResourcePoolType};

        for (scenario, auto_assign, requested_value, missing_auto_assign) in [
            ("value outside explicit range", false, Some(99), None),
            ("value in automatic-only pool", true, Some(10), Some(false)),
            (
                "automatic allocation in explicit-only pool",
                false,
                None,
                Some(true),
            ),
        ] {
            let mut txn = pool.txn_begin().await?;
            define(
                &mut txn,
                "test-requested-unavail-pool",
                &ResourcePoolDef {
                    prefix: None,
                    ranges: vec![Range {
                        start: 10.to_string(),
                        end: 13.to_string(),
                        auto_assign,
                    }],
                    pool_type: ResourcePoolType::Integer,
                    delegate_prefix_len: None,
                },
            )
            .await?;

            let pool_handle = ResourcePool::<i64>::new(
                "test-requested-unavail-pool".to_string(),
                ValueType::Integer,
            );
            let err = allocate(
                &pool_handle,
                &mut txn,
                OwnerType::Machine,
                "owner",
                requested_value,
            )
            .await
            .expect_err("requesting an unavailable value must error");

            match missing_auto_assign {
                Some(expected_auto_assign) => {
                    assert!(
                        matches!(
                            &err,
                            ResourcePoolDatabaseError::ResourcePool(
                                ResourcePoolError::MissingAllocationRange { pool_name, auto_assign }
                            ) if pool_name == pool_handle.name() && *auto_assign == expected_auto_assign
                        ),
                        "{scenario}: expected missing range, got {err:?}"
                    );
                    assert!(!is_requested_value_unavailable(&err), "{scenario}");
                }
                None => {
                    assert!(is_requested_value_unavailable(&err), "{scenario}: {err:?}");
                }
            }
            let status = tonic::Status::from(DatabaseError::from(err));
            assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{scenario}");

            txn.rollback().await?;
        }
        Ok(())
    }

    #[test]
    fn missing_range_classification_survives_database_wrapping() {
        let missing_range = || ResourcePoolError::MissingAllocationRange {
            pool_name: "test-pool".to_string(),
            auto_assign: true,
        };
        for (scenario, error) in [
            (
                "pool error",
                ResourcePoolDatabaseError::from(missing_range()),
            ),
            (
                "database wrapper",
                ResourcePoolDatabaseError::from(DatabaseError::from(missing_range())),
            ),
        ] {
            assert_eq!(
                classify_resource_pool_failure(&error),
                ResourcePoolFailure::Configuration,
                "{scenario}"
            );
            assert!(!is_requested_value_unavailable(&error), "{scenario}");
            let status = tonic::Status::from(DatabaseError::from(error));
            assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{scenario}");
            assert_eq!(
                status.message(),
                "resource-pool `test-pool` has no automatic allocation range",
                "{scenario}"
            );
        }
    }

    /// Requesting a specific value from an EXHAUSTED non-auto-assign pool must
    /// map to `Empty`, not `FailedPrecondition`: exhaustion wins regardless of
    /// whether the requested value was ever in the pool. The no-row branch
    /// checks `free == 0` before the requested-value case on purpose — this
    /// pins that ordering, which the old pre-scan enforced.
    #[crate::sqlx_test]
    async fn allocate_requested_value_from_exhausted_pool_is_empty_error(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::define::{Range, ResourcePoolDef, ResourcePoolType};

        let mut txn = pool.txn_begin().await?;

        // A single non-auto-assign value, which we drain by requesting it.
        define(
            &mut txn,
            "test-exhausted-requested-pool",
            &ResourcePoolDef {
                prefix: None,
                ranges: vec![Range {
                    start: 20.to_string(),
                    end: 21.to_string(),
                    auto_assign: false,
                }],
                pool_type: ResourcePoolType::Integer,
                delegate_prefix_len: None,
            },
        )
        .await
        .unwrap();

        let pool_handle = ResourcePool::<i64>::new(
            "test-exhausted-requested-pool".to_string(),
            ValueType::Integer,
        );

        // Drain the only value.
        allocate(
            &pool_handle,
            &mut txn,
            OwnerType::Machine,
            "owner-1",
            Some(20),
        )
        .await?;

        // Requesting any value from the now-exhausted pool reports `Empty`.
        let err = allocate(
            &pool_handle,
            &mut txn,
            OwnerType::Machine,
            "owner-2",
            Some(20),
        )
        .await
        .expect_err("allocating from an exhausted pool must error");

        assert!(
            matches!(
                err,
                ResourcePoolDatabaseError::ResourcePool(ResourcePoolError::Empty)
            ),
            "an exhausted pool must map to ResourcePoolError::Empty even for a requested value, got {err:?}"
        );

        txn.rollback().await?;
        Ok(())
    }

    #[test]
    fn test_expand_int_range_uses_shared_hexadecimal_parser() {
        assert_eq!(expand_int_range("0X10", "0x0x12").unwrap(), vec![16, 17]);
    }

    #[test]
    fn test_expand_ipv6_prefix_120_values() {
        let values = expand_ipv6_prefix("fd00:abcd::/120").expect("valid /120 prefix");
        assert_eq!(values.len(), 256);
        assert_eq!(values[0], "fd00:abcd::".parse::<Ipv6Addr>().unwrap());
        assert_eq!(values[255], "fd00:abcd::ff".parse::<Ipv6Addr>().unwrap());
    }

    #[test]
    fn test_expand_ipv4_prefix_slash24() {
        let values = expand_ip_prefix("192.168.1.0/24").expect("valid /24 prefix");
        // /24 has 256 addresses; expand_ip_prefix excludes the broadcast,
        // yielding .0 .. .254 inclusive (255 entries).
        assert_eq!(values.len(), 255);
        assert_eq!(values[0], "192.168.1.0".parse::<Ipv4Addr>().unwrap());
        assert_eq!(values[254], "192.168.1.254".parse::<Ipv4Addr>().unwrap());
    }

    #[crate::sqlx_test]
    async fn test_ipv4_pool_all_snapshots(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::define::{Range, ResourcePoolDef, ResourcePoolType};

        let mut txn = pool.txn_begin().await?;

        // Define an IPv4 pool from a small range.
        define(
            &mut txn,
            "test-ipv4-pool",
            &ResourcePoolDef {
                prefix: None,
                ranges: vec![Range {
                    start: "10.0.0.1".to_string(),
                    end: "10.0.0.5".to_string(),
                    auto_assign: true,
                }],
                pool_type: ResourcePoolType::Ipv4,
                delegate_prefix_len: None,
            },
        )
        .await
        .unwrap();

        // Call `all()` and make sure types are correct.
        let snapshots = all(txn.as_mut()).await?;
        let ipv4_snap = snapshots
            .iter()
            .find(|s| s.name == "test-ipv4-pool")
            .unwrap();
        assert_eq!(ipv4_snap.min, "10.0.0.1");
        assert_eq!(ipv4_snap.max, "10.0.0.4");
        assert_eq!(ipv4_snap.stats.free, 4);

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_ipv6_pool_define_allocate_release(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::define::{ResourcePoolDef, ResourcePoolType};

        let mut txn = pool.txn_begin().await?;

        // Define an IPv6 pool from a /120 prefix (256 addresses).
        define(
            &mut txn,
            "test-ipv6-pool",
            &ResourcePoolDef {
                prefix: Some("fd00:abcd::/120".to_string()),
                ranges: vec![],
                pool_type: ResourcePoolType::Ipv6,
                delegate_prefix_len: None,
            },
        )
        .await
        .unwrap();

        // Verify pool stats.
        // /120 == 256 usable IPv6 addresses.
        let pool_stats = stats(txn.as_mut(), "test-ipv6-pool").await?;
        assert_eq!(pool_stats.free, 256);

        // `admin-cli resource-pool list` reads `all()`, so the IPv6 pool must
        // appear alongside the older integer and IPv4 pool types.
        let snapshots = all(txn.as_mut()).await?;
        let snapshot = snapshots
            .iter()
            .find(|snapshot| snapshot.name == "test-ipv6-pool")
            .expect("IPv6 pool should be listed");
        assert_eq!(snapshot.min, "fd00:abcd::");
        assert_eq!(snapshot.max, "fd00:abcd::ff");
        assert_eq!(snapshot.stats.free, 256);

        // Allocate an address.
        let pool_handle =
            ResourcePool::<Ipv6Addr>::new("test-ipv6-pool".to_string(), ValueType::Ipv6);
        let addr: Ipv6Addr = allocate(
            &pool_handle,
            &mut txn,
            OwnerType::Machine,
            "test-owner",
            None,
        )
        .await?;
        assert!(addr.to_string().starts_with("fd00:abcd::"));

        // Stats should show 1 used.
        let pool_stats = stats(txn.as_mut(), "test-ipv6-pool").await?;
        assert_eq!(pool_stats.used, 1);
        assert_eq!(pool_stats.free, 255);

        // Release the address.
        assert_eq!(
            release(
                &Instrumentation::noop(),
                &pool_handle,
                &mut txn,
                addr,
                OwnerType::Machine,
                "test-owner"
            )
            .await?,
            ConditionalWrite::Applied(())
        );
        let pool_stats = stats(txn.as_mut(), "test-ipv6-pool").await?;
        assert_eq!(pool_stats.used, 0);
        assert_eq!(pool_stats.free, 256);

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_ipv6_pool_define_by_range(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::define::{Range, ResourcePoolDef, ResourcePoolType};

        let mut txn = pool.txn_begin().await?;

        // Define an IPv6 pool from a range.
        define(
            &mut txn,
            "test-ipv6-range",
            &ResourcePoolDef {
                prefix: None,
                ranges: vec![Range {
                    start: "fd00::1".to_string(),
                    end: "fd00::11".to_string(),
                    auto_assign: true,
                }],
                pool_type: ResourcePoolType::Ipv6,
                delegate_prefix_len: None,
            },
        )
        .await
        .unwrap();

        // Should have 16 addresses (fd00::1 through fd00::10).
        let pool_stats = stats(txn.as_mut(), "test-ipv6-range").await?;
        assert_eq!(pool_stats.free, 16);

        txn.rollback().await?;
        Ok(())
    }

    #[test]
    fn test_expand_ipv6_prefix_rejects_large_prefix() {
        // A /64 would produce 2^64 addresses, which, as of this
        // writing, is beyond MAX_POOL_SIZE (and would cause us
        // to OOM anyway).
        let result = expand_ipv6_prefix("fd00::/64");
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            DefineResourcePoolError::TooBig(_, _)
        ));
    }

    #[test]
    fn test_expand_ipv6_prefix_boundary() {
        // MAX_POOL_SIZE (currently 250k) is the dividing line: a prefix
        // expands when its address count fits, and is rejected when it
        // doesn't. We assert on that count; the rejection error
        // (DefineResourcePoolError) isn't PartialEq, so the operation
        // discards it and we only assert that the case `Fails`.
        check_cases(
            [
                Case {
                    scenario: "/111 fits: 2^17 = 131,072 addresses",
                    input: "fd00::/111",
                    expect: Yields(131_072),
                },
                Case {
                    scenario: "/110 is too big: 2^18 = 262,144 addresses",
                    input: "fd00::/110",
                    expect: Fails,
                },
            ],
            |network| {
                expand_ipv6_prefix(network)
                    .map(|addrs| addrs.len())
                    .map_err(|_| ())
            },
        );
    }

    #[test]
    fn test_expand_ipv6_prefix_rejects_ipv4() {
        let result = expand_ipv6_prefix("192.168.1.0/24");
        assert!(result.is_err());
    }

    #[test]
    fn test_expand_ipv6_range() {
        let addrs = expand_ipv6_range("fd00::1", "fd00::4").unwrap();
        assert_eq!(addrs.len(), 3);
        assert_eq!(addrs[0], "fd00::1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(addrs[1], "fd00::2".parse::<Ipv6Addr>().unwrap());
        assert_eq!(addrs[2], "fd00::3".parse::<Ipv6Addr>().unwrap());
    }

    #[test]
    fn test_expand_ipv6_range_rejects_ipv4() {
        let result = expand_ipv6_range("192.168.1.1", "192.168.1.5");
        assert!(result.is_err());
    }

    #[test]
    fn test_expand_ipv6_prefix_delegation_48_to_64() {
        // /48 to /64 == 65,536 sub-prefixes.
        let prefixes = expand_ipv6_prefix_delegation("fd00:abcd::/48", 64).unwrap();
        assert_eq!(prefixes.len(), 65_536);
        assert_eq!(
            prefixes[0],
            "fd00:abcd::/64".parse::<Ipv6Network>().unwrap()
        );
        assert_eq!(
            prefixes[65_535],
            "fd00:abcd:0000:ffff::/64".parse::<Ipv6Network>().unwrap()
        );
    }

    #[test]
    fn test_expand_ipv6_prefix_delegation_112_to_120() {
        // /112 to /120 == 256 sub-prefixes.
        let prefixes = expand_ipv6_prefix_delegation("fd00:abcd::/112", 120).unwrap();
        assert_eq!(prefixes.len(), 256);
        assert_eq!(
            prefixes[0],
            "fd00:abcd::/120".parse::<Ipv6Network>().unwrap()
        );
        assert_eq!(
            prefixes[1],
            "fd00:abcd::100/120".parse::<Ipv6Network>().unwrap()
        );
        assert_eq!(
            prefixes[255],
            "fd00:abcd::ff00/120".parse::<Ipv6Network>().unwrap()
        );
    }

    #[test]
    fn test_expand_ipv6_prefix_delegation_rejects_invalid() {
        // Delegation prefix length cant be less than the parent prefix length.
        let result = expand_ipv6_prefix_delegation("fd00::/64", 64);
        assert!(matches!(
            result.unwrap_err(),
            DefineResourcePoolError::InvalidArgument(_)
        ));

        let result = expand_ipv6_prefix_delegation("fd00::/64", 48);
        assert!(matches!(
            result.unwrap_err(),
            DefineResourcePoolError::InvalidArgument(_)
        ));
    }

    #[test]
    fn test_expand_ipv6_prefix_delegation_rejects_too_large() {
        // /32 to /64 == 4 billion, which is over the MAX_POOL_SIZE,
        // at least as of this writing, which is 250k.
        let result = expand_ipv6_prefix_delegation("fd00::/32", 64);
        assert!(matches!(
            result.unwrap_err(),
            DefineResourcePoolError::TooBig(_, _)
        ));
    }

    #[test]
    fn test_expand_ipv6_prefix_delegation_rejects_ipv4() {
        let result = expand_ipv6_prefix_delegation("192.168.0.0/16", 24);
        assert!(matches!(
            result.unwrap_err(),
            DefineResourcePoolError::InvalidArgument(_)
        ));
    }

    #[test]
    fn test_expand_ipv6_prefix_range() {
        // Range of /120s -- fd00::100/120 to fd00::300/120 -- gives us 2,
        // since we exclude the ending prefix.
        let prefixes = expand_ipv6_prefix_range("fd00::100/120", "fd00::300/120").unwrap();
        assert_eq!(prefixes.len(), 2);
        assert_eq!(prefixes[0], "fd00::100/120".parse::<Ipv6Network>().unwrap());
        assert_eq!(prefixes[1], "fd00::200/120".parse::<Ipv6Network>().unwrap());
    }

    #[test]
    fn test_expand_ipv6_prefix_range_rejects_non_increasing_endpoints() {
        value_scenarios!(run = |(start, end)| {
            matches!(
                expand_ipv6_prefix_range(start, end),
                Err(DefineResourcePoolError::InvalidArgument(_))
            )
        };
            "empty /0 range" {
                ("::/0", "::/0") => true,
            }

            "reversed endpoints" {
                ("fd00::300/120", "fd00::100/120") => true,
            }
        );
    }

    #[test]
    fn test_expand_ipv6_prefix_range_rejects_mismatched_len() {
        let result = expand_ipv6_prefix_range("fd00::/64", "fd00:1::/48");
        assert!(matches!(
            result.unwrap_err(),
            DefineResourcePoolError::InvalidArgument(_)
        ));
    }

    #[test]
    fn test_expand_ipv6_prefix_range_rejects_unaligned() {
        // In this case, fd00::1/120 has host bits set, so it's
        // not a valid network prefix.
        let result = expand_ipv6_prefix_range("fd00::1/120", "fd00::200/120");
        assert!(matches!(
            result.unwrap_err(),
            DefineResourcePoolError::InvalidArgument(_)
        ));
    }

    #[crate::sqlx_test]
    async fn test_ipv6_prefix_pool_define_allocate_release(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::define::{ResourcePoolDef, ResourcePoolType};

        let mut txn = pool.txn_begin().await?;

        // Define pool w/ /112 and /120 delegation (giving us
        // 256 sub-prefixes).
        define(
            &mut txn,
            "test-ipv6prefix-pool",
            &ResourcePoolDef {
                prefix: Some("fd00:abcd::/112".to_string()),
                ranges: vec![],
                pool_type: ResourcePoolType::Ipv6Prefix,
                delegate_prefix_len: Some(120),
            },
        )
        .await
        .unwrap();

        // Verify pool stats.
        let pool_stats = stats(txn.as_mut(), "test-ipv6prefix-pool").await?;
        assert_eq!(pool_stats.free, 256);

        // Allocate a sub-prefix.
        let pool_handle = ResourcePool::<Ipv6Network>::new(
            "test-ipv6prefix-pool".to_string(),
            ValueType::Ipv6Prefix,
        );
        let prefix: Ipv6Network = allocate(
            &pool_handle,
            &mut txn,
            OwnerType::Machine,
            "test-owner",
            None,
        )
        .await?;
        assert_eq!(prefix.prefix(), 120);

        // Stats should show 1 used.
        let pool_stats = stats(txn.as_mut(), "test-ipv6prefix-pool").await?;
        assert_eq!(pool_stats.used, 1);
        assert_eq!(pool_stats.free, 255);

        // Release the sub-prefix.
        assert_eq!(
            release(
                &Instrumentation::noop(),
                &pool_handle,
                &mut txn,
                prefix,
                OwnerType::Machine,
                "test-owner"
            )
            .await?,
            ConditionalWrite::Applied(())
        );
        let pool_stats = stats(txn.as_mut(), "test-ipv6prefix-pool").await?;
        assert_eq!(pool_stats.used, 0);
        assert_eq!(pool_stats.free, 256);

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_ipv6_prefix_pool_define_by_range(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::define::{Range, ResourcePoolDef, ResourcePoolType};

        let mut txn = pool.txn_begin().await?;

        // Define pool from a range of /120s.
        define(
            &mut txn,
            "test-ipv6prefix-range",
            &ResourcePoolDef {
                prefix: None,
                ranges: vec![Range {
                    start: "fd00::0/120".to_string(),
                    end: "fd00::1000/120".to_string(),
                    auto_assign: true,
                }],
                pool_type: ResourcePoolType::Ipv6Prefix,
                delegate_prefix_len: None,
            },
        )
        .await
        .unwrap();

        // Here we've got fd00::0/120 to fd00::1000/120 (with our current
        // exclusive end), which gives us 16 prefixes.
        let pool_stats = stats(txn.as_mut(), "test-ipv6prefix-range").await?;
        assert_eq!(pool_stats.free, 16);

        txn.rollback().await?;
        Ok(())
    }

    /// Readiness follows the saved backend: local rows cannot replace remote
    /// acceptance, while Integrated and unbound pools still need free values.
    #[crate::sqlx_test]
    async fn common_pool_readiness_uses_the_saved_backend(pool: sqlx::PgPool) -> eyre::Result<()> {
        use model::resource_pool::binding::INTEGRATED_AUTHORITY_ID;
        use model::resource_pool::registration::ResourcePoolRegistration;
        use model::resource_pool::{
            ResourcePoolBackendKind, ResourcePoolSelection, ResourcePoolValueDomain,
        };

        let loopback = ResourcePool::<IpAddr>::new(LOOPBACK_IP.to_owned(), ValueType::Ipv4);
        let vlan = ResourcePool::<i16>::new(VLANID.to_owned(), ValueType::Integer);
        let vni = ResourcePool::<i32>::new(VNI.to_owned(), ValueType::Integer);
        let mut txn = pool.txn_begin().await?;
        populate(&loopback, &mut txn, vec!["192.0.2.1".parse()?], true).await?;
        for (name, value) in [(VNI, 42), (VPC_VNI, 43)] {
            let resource_pool = ResourcePool::<i32>::new(name.to_owned(), ValueType::Integer);
            populate(&resource_pool, &mut txn, vec![value], true).await?;
        }
        binding::bind_or_verify(
            &mut txn,
            &ResourcePoolSelection {
                pool_name: VNI.to_owned(),
                value_domain: ResourcePoolValueDomain::Integer,
                backend_name: None,
                backend_kind: ResourcePoolBackendKind::Integrated,
                authority_id: INTEGRATED_AUTHORITY_ID.to_owned(),
                remote_pool: VNI.to_owned(),
            },
        )
        .await?;
        let remote = binding::bind_or_verify(
            &mut txn,
            &ResourcePoolSelection {
                pool_name: VLANID.to_owned(),
                value_domain: ResourcePoolValueDomain::Integer,
                backend_name: Some("provider".to_owned()),
                backend_kind: ResourcePoolBackendKind::Grpc,
                authority_id: "test-authority".to_owned(),
                remote_pool: "tenant-vlans".to_owned(),
            },
        )
        .await?;
        // Leftover local capacity must not make this remote binding ready.
        populate(&vlan, &mut txn, vec![44], true).await?;
        txn.commit().await?;
        assert_eq!(stats(&pool, VLANID).await?.free, 1);
        let with_local_vlan = resource_pool_inventory(&pool).await?;

        let Err(error) =
            create_common_pools(&mut PgPoolReader::from(pool.clone()), HashSet::new()).await
        else {
            panic!("a remote mandatory pool needs an accepted definition");
        };
        assert_eq!(
            error.to_string(),
            "remote resource pool 'vlan-id' has no accepted definition"
        );
        assert_eq!(resource_pool_inventory(&pool).await?, with_local_vlan);

        let mut txn = pool.txn_begin().await?;
        registration::lock_binding(&mut txn, remote.binding_id).await?;
        registration::insert(
            &mut txn,
            &ResourcePoolRegistration {
                binding_id: remote.binding_id,
                revision: 1,
                // Request decoding belongs to registration's caller. This DB
                // test exercises only the persisted acceptance decision.
                request: vec![1, 2, 3],
                accepted: false,
            },
        )
        .await?;
        txn.commit().await?;

        let Err(error) =
            create_common_pools(&mut PgPoolReader::from(pool.clone()), HashSet::new()).await
        else {
            panic!("a pending definition does not make a remote pool ready");
        };
        assert_eq!(
            error.to_string(),
            "remote resource pool 'vlan-id' has no accepted definition"
        );
        assert_eq!(resource_pool_inventory(&pool).await?, with_local_vlan);

        // A pending successor must not hide the accepted revision, and remote
        // readiness must not depend on any remaining local values.
        let mut txn = pool.txn_begin().await?;
        registration::lock_binding(&mut txn, remote.binding_id).await?;
        registration::acknowledge(&mut txn, remote.binding_id, 1).await?;
        registration::insert(
            &mut txn,
            &ResourcePoolRegistration {
                binding_id: remote.binding_id,
                revision: 2,
                request: vec![4, 5, 6],
                accepted: false,
            },
        )
        .await?;
        sqlx::query("DELETE FROM resource_pool WHERE name = $1")
            .bind(VLANID)
            .execute(txn.as_mut())
            .await?;
        txn.commit().await?;
        let without_local_vlan = resource_pool_inventory(&pool).await?;
        create_common_pools(&mut PgPoolReader::from(pool.clone()), HashSet::new()).await?;
        assert_eq!(resource_pool_inventory(&pool).await?, without_local_vlan);
        let remote_rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM resource_pool WHERE name = $1")
                .bind(VLANID)
                .fetch_one(&pool)
                .await?;
        assert_eq!(remote_rows, 0);

        // PostgreSQL bindings use the same persisted acceptance gate. Reuse the
        // provider lifecycle proof above and check only the new backend kind here.
        let mut txn = pool.txn_begin().await?;
        let postgres = binding::bind_or_verify(
            &mut txn,
            &ResourcePoolSelection {
                pool_name: VPC_VNI.to_owned(),
                value_domain: ResourcePoolValueDomain::Integer,
                backend_name: Some("postgres".to_owned()),
                backend_kind: ResourcePoolBackendKind::Postgres,
                authority_id: "postgres-authority".to_owned(),
                remote_pool: "tenant-vpc-vnis".to_owned(),
            },
        )
        .await?;
        txn.commit().await?;
        assert_eq!(stats(&pool, VPC_VNI).await?.free, 1);
        let with_local_vpc_vni = resource_pool_inventory(&pool).await?;
        let Err(error) =
            create_common_pools(&mut PgPoolReader::from(pool.clone()), HashSet::new()).await
        else {
            panic!("a PostgreSQL mandatory pool needs an accepted definition");
        };
        assert_eq!(
            error.to_string(),
            "remote resource pool 'vpc-vni' has no accepted definition"
        );
        assert_eq!(resource_pool_inventory(&pool).await?, with_local_vpc_vni);

        let mut txn = pool.txn_begin().await?;
        registration::lock_binding(&mut txn, postgres.binding_id).await?;
        registration::insert(
            &mut txn,
            &ResourcePoolRegistration {
                binding_id: postgres.binding_id,
                revision: 1,
                request: vec![1, 2, 3],
                accepted: false,
            },
        )
        .await?;
        registration::acknowledge(&mut txn, postgres.binding_id, 1).await?;
        sqlx::query("DELETE FROM resource_pool WHERE name = $1")
            .bind(VPC_VNI)
            .execute(txn.as_mut())
            .await?;
        txn.commit().await?;
        let without_local_vpc_vni = resource_pool_inventory(&pool).await?;
        create_common_pools(&mut PgPoolReader::from(pool.clone()), HashSet::new()).await?;
        assert_eq!(resource_pool_inventory(&pool).await?, without_local_vpc_vni);

        // Acceptance does not bypass the retained Integrated capacity check.
        let mut txn = pool.txn_begin().await?;
        assert_eq!(
            allocate(&vni, &mut txn, OwnerType::Machine, "owner", None).await?,
            42
        );
        txn.commit().await?;
        let bound_exhausted_inventory = resource_pool_inventory(&pool).await?;
        let Err(error) =
            create_common_pools(&mut PgPoolReader::from(pool.clone()), HashSet::new()).await
        else {
            panic!("an exhausted Integrated mandatory pool must fail readiness");
        };
        assert_eq!(
            error.to_string(),
            "resource pool 'vni' missing or full. edit config file and restart"
        );
        assert_eq!(
            resource_pool_inventory(&pool).await?,
            bound_exhausted_inventory
        );
        let allocation = find_value(&pool, "42").await?.remove(0);
        assert_eq!(
            allocation.state.0,
            ResourcePoolEntryState::Allocated {
                owner: "owner".to_owned(),
                owner_type: OwnerType::Machine.to_string(),
            }
        );
        assert!(allocation.allocated.is_some());

        // Loopback is checked before VNI. Its exact diagnostic distinguishes
        // the unbound capacity check from the bound pool's existing failure.
        let mut txn = pool.txn_begin().await?;
        assert_eq!(
            allocate(
                &loopback,
                &mut txn,
                OwnerType::Machine,
                "unbound-owner",
                None
            )
            .await?,
            "192.0.2.1".parse::<IpAddr>()?
        );
        txn.commit().await?;
        assert_eq!(binding::load(&pool, LOOPBACK_IP).await?, None);
        let unbound_exhausted_inventory = resource_pool_inventory(&pool).await?;
        let Err(error) =
            create_common_pools(&mut PgPoolReader::from(pool.clone()), HashSet::new()).await
        else {
            panic!("an exhausted unbound mandatory pool must fail readiness");
        };
        assert_eq!(
            error.to_string(),
            "resource pool 'lo-ip' missing or full. edit config file and restart"
        );
        assert_eq!(
            resource_pool_inventory(&pool).await?,
            unbound_exhausted_inventory
        );
        Ok(())
    }

    /// Read complete inventory rows so ownership and timestamp changes remain observable.
    async fn resource_pool_inventory(
        pool: &sqlx::PgPool,
    ) -> Result<Vec<serde_json::Value>, sqlx::Error> {
        sqlx::query_scalar("SELECT to_jsonb(resource_pool) FROM resource_pool ORDER BY name, value")
            .fetch_all(pool)
            .await
    }

    /// Include `seeded_at` so replacing an unchanged seed definition is observable.
    async fn resource_pool_seed_snapshots(
        pool: &sqlx::PgPool,
    ) -> Result<Vec<serde_json::Value>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT to_jsonb(resource_pool_def) FROM resource_pool_def ORDER BY name",
        )
        .fetch_all(pool)
        .await
    }

    // the pool has never been seeded. `reconcile_pool_defs`
    // should run `define` *and* record the snapshot.
    #[crate::sqlx_test]
    async fn reconcile_pool_defs_seeds_new_pool(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::Range;

        let def = ResourcePoolDef {
            prefix: None,
            ranges: vec![Range {
                start: 100.to_string(),
                end: 105.to_string(),
                auto_assign: true,
            }],
            pool_type: ResourcePoolType::Integer,
            delegate_prefix_len: None,
        };

        let mut txn = pool.txn_begin().await?;

        let declared: HashMap<String, ResourcePoolDef> = [("brand-new".to_string(), def.clone())]
            .into_iter()
            .collect();

        reconcile_pool_defs(
            &mut txn,
            &declared,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await?;

        let stored = stored_def(txn.as_mut(), "brand-new").await?;
        assert_eq!(
            stored.as_ref(),
            Some(&def),
            "snapshot must match declared def"
        );

        let snapshots = all(txn.as_mut()).await?;
        assert!(
            snapshots.iter().any(|s| s.name == "brand-new"),
            "pool should have been seeded into resource_pool"
        );

        txn.rollback().await?;
        Ok(())
    }

    // a pool exists in `resource_pool` but has no snapshot —
    // the deployment was created before the snapshot table existed.
    #[crate::sqlx_test]
    async fn reconcile_pool_defs_backfills_existing_pool(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::Range;

        let mut txn = pool.txn_begin().await?;
        let def = ResourcePoolDef {
            prefix: None,
            ranges: vec![Range {
                start: 200.to_string(),
                end: 205.to_string(),
                auto_assign: true,
            }],
            pool_type: ResourcePoolType::Integer,
            delegate_prefix_len: None,
        };
        // Pre-seed: define the pool but skip insert_pool_def so the
        // snapshot table starts empty while resource_pool is non-empty.
        define(&mut txn, "preexisting", &def).await?;
        let row_count_before = all(txn.as_mut()).await?.len();

        let declared: HashMap<String, ResourcePoolDef> = [("preexisting".to_string(), def.clone())]
            .into_iter()
            .collect();

        reconcile_pool_defs(
            &mut txn,
            &declared,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await?;

        let stored = stored_def(txn.as_mut(), "preexisting").await?;
        assert_eq!(stored.as_ref(), Some(&def), "snapshot must be backfilled");

        // Backfill must not call `define` again — `all()` row count
        // should be unchanged.
        let row_count_after = all(txn.as_mut()).await?.len();
        assert_eq!(
            row_count_before, row_count_after,
            "backfill path must not re-seed an existing pool"
        );

        txn.rollback().await?;
        Ok(())
    }

    /// A failed binding read propagates its query error. After caller rollback,
    /// committed inventory and seed snapshots remain unchanged.
    #[crate::sqlx_test]
    async fn reconcile_pool_defs_binding_read_failure_preserves_inventory(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::Range;

        let original = ResourcePoolDef {
            prefix: None,
            ranges: vec![Range {
                start: "600".to_owned(),
                end: "605".to_owned(),
                auto_assign: true,
            }],
            pool_type: ResourcePoolType::Integer,
            delegate_prefix_len: None,
        };
        let mut txn = pool.txn_begin().await?;
        define(&mut txn, "existing", &original).await?;
        insert_pool_def(&mut txn, "existing", &original).await?;
        txn.commit().await?;
        let inventory_before = resource_pool_inventory(&pool).await?;
        let snapshots_before = resource_pool_seed_snapshots(&pool).await?;

        // This test owns its database. Renaming the table fails the real binding
        // query while leaving snapshots and inventory available for inspection.
        sqlx::query(
            "ALTER TABLE resource_pool_binding RENAME TO unavailable_resource_pool_binding",
        )
        .execute(&pool)
        .await?;
        let declared = HashMap::from([
            ("existing".to_owned(), original.clone()),
            ("prospective".to_owned(), original),
        ]);
        let mut txn = pool.txn_begin().await?;
        let error = reconcile_pool_defs(
            &mut txn,
            &declared,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await
        .expect_err("a failed binding read must fail reconciliation");
        let DefineResourcePoolError::DatabaseError(DatabaseError::Sqlx(query_error)) = &error
        else {
            panic!("expected a binding query failure, got {error:?}");
        };
        assert!(
            query_error
                .to_string()
                .contains("SELECT * FROM resource_pool_binding ORDER BY pool_name")
        );
        assert_eq!(
            query_error
                .source
                .as_database_error()
                .expect("undefined table is a database error")
                .code()
                .as_deref(),
            Some("42P01")
        );
        txn.rollback().await?;

        assert_eq!(resource_pool_inventory(&pool).await?, inventory_before);
        assert_eq!(resource_pool_seed_snapshots(&pool).await?, snapshots_before);
        Ok(())
    }

    // snapshot exists and matches the declared def. Reconcile
    // should be a silent no-op.
    #[crate::sqlx_test]
    async fn reconcile_pool_defs_in_sync_is_noop(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::Range;
        let def = ResourcePoolDef {
            prefix: None,
            ranges: vec![Range {
                start: 300.to_string(),
                end: 305.to_string(),
                auto_assign: true,
            }],
            pool_type: ResourcePoolType::Integer,
            delegate_prefix_len: None,
        };

        let mut txn = pool.txn_begin().await?;

        define(&mut txn, "stable", &def).await?;
        insert_pool_def(&mut txn, "stable", &def).await?;
        txn.commit().await?;
        let inventory_before = resource_pool_inventory(&pool).await?;
        let snapshots_before = resource_pool_seed_snapshots(&pool).await?;

        let declared: HashMap<String, ResourcePoolDef> =
            [("stable".to_string(), def.clone())].into_iter().collect();

        let mut txn = pool.txn_begin().await?;
        let (result, logs) = capture_logs_async(reconcile_pool_defs(
            &mut txn,
            &declared,
            &carbide_instrument::Instrumentation::noop(),
        ))
        .await;
        result?;
        txn.commit().await?;

        assert_eq!(resource_pool_seed_snapshots(&pool).await?, snapshots_before);
        assert_eq!(resource_pool_inventory(&pool).await?, inventory_before);
        assert!(
            logs.iter().all(|log| {
                log.field("name") != Some("stable") && log.field("pool_name") != Some("stable")
            }),
            "an unchanged pool must not produce reseed or drift diagnostics"
        );
        Ok(())
    }

    // snapshot exists but is different from the declared def. The
    // reconciler must *not* update either the pool or its snapshot — it
    // only logs a warning. Operator must intervene.
    #[crate::sqlx_test]
    async fn reconcile_pool_defs_drift_does_not_apply(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::Range;
        let original = ResourcePoolDef {
            prefix: None,
            ranges: vec![Range {
                start: 400.to_string(),
                end: 405.to_string(),
                auto_assign: true,
            }],
            pool_type: ResourcePoolType::Integer,
            delegate_prefix_len: None,
        };

        let drifted = ResourcePoolDef {
            prefix: None,
            ranges: vec![Range {
                start: 400.to_string(),
                end: 999.to_string(),
                auto_assign: true,
            }],
            pool_type: ResourcePoolType::Integer,
            delegate_prefix_len: None,
        };
        let mut txn = pool.txn_begin().await?;

        define(&mut txn, "drifty", &original).await?;
        insert_pool_def(&mut txn, "drifty", &original).await?;
        txn.commit().await?;
        let inventory_before = resource_pool_inventory(&pool).await?;
        let snapshots_before = resource_pool_seed_snapshots(&pool).await?;

        let declared: HashMap<String, ResourcePoolDef> = [("drifty".to_string(), drifted.clone())]
            .into_iter()
            .collect();

        let mut txn = pool.txn_begin().await?;
        let (result, logs) = capture_logs_async(reconcile_pool_defs(
            &mut txn,
            &declared,
            &carbide_instrument::Instrumentation::noop(),
        ))
        .await;
        result?;
        txn.commit().await?;

        assert_eq!(resource_pool_seed_snapshots(&pool).await?, snapshots_before);
        assert_eq!(resource_pool_inventory(&pool).await?, inventory_before);
        let drift_logs: Vec<_> = logs
            .iter()
            .filter(|log| {
                log.metadata_name == "config_definition_drifted"
                    && log.field("name") == Some("drifty")
            })
            .collect();
        assert_eq!(drift_logs.len(), 1);
        assert_eq!(drift_logs[0].level, tracing::Level::WARN);
        assert_eq!(drift_logs[0].field("resource_kind"), Some("resource_pool"));
        assert_eq!(drift_logs[0].field("drift_kind"), Some("changed"));
        Ok(())
    }

    // snapshot exists but the pool has no rows in `resource_pool`.
    // The reconciler must surface the anomaly and leave the snapshot alone
    // so an operator can investigate.
    #[crate::sqlx_test]
    async fn reconcile_pool_defs_snapshot_without_pool_logs_error(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::resource_pool::Range;
        let def = ResourcePoolDef {
            prefix: None,
            ranges: vec![Range {
                start: 500.to_string(),
                end: 505.to_string(),
                auto_assign: true,
            }],
            pool_type: ResourcePoolType::Integer,
            delegate_prefix_len: None,
        };
        let mut txn = pool.txn_begin().await?;

        // Pre-seed only the snapshot — skip define() so the pool has no
        // rows in resource_pool.
        insert_pool_def(&mut txn, "orphaned-snapshot", &def).await?;
        txn.commit().await?;
        let snapshots_before = resource_pool_seed_snapshots(&pool).await?;

        let declared: HashMap<String, ResourcePoolDef> =
            [("orphaned-snapshot".to_string(), def.clone())]
                .into_iter()
                .collect();

        // Reconciliation succeeds but leaves an error diagnostic for the operator.
        let mut txn = pool.txn_begin().await?;
        let (result, logs) = capture_logs_async(reconcile_pool_defs(
            &mut txn,
            &declared,
            &carbide_instrument::Instrumentation::noop(),
        ))
        .await;
        result?;
        txn.commit().await?;

        assert_eq!(resource_pool_seed_snapshots(&pool).await?, snapshots_before);
        assert!(resource_pool_inventory(&pool).await?.is_empty());
        let anomaly_logs: Vec<_> = logs
            .iter()
            .filter(|log| log.field("pool_name") == Some("orphaned-snapshot"))
            .collect();
        assert_eq!(anomaly_logs.len(), 1);
        assert_eq!(anomaly_logs[0].level, tracing::Level::ERROR);
        assert!(anomaly_logs[0].message.contains("manual recovery required"));
        Ok(())
    }
}
