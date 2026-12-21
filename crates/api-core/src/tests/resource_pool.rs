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

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use carbide_uuid::machine::MachineId;
use common::api_fixtures::{TestEnv, create_test_env};
use db::TransactionVending as _;
use ipnetwork::Ipv6Network;
use model::machine::ManagedHostState;
use model::resource_pool::binding::{
    INTEGRATED_AUTHORITY_ID, ResourcePoolBackendKind, ResourcePoolBinding, ResourcePoolSelection,
    ResourcePoolValueDomain,
};
use model::resource_pool::common::{LOOPBACK_IP_V6, VPC_VNI};
use model::resource_pool::{
    OwnerType, ResourcePool, ResourcePoolError, ResourcePoolStats as St, ValueType,
};
use rpc::forge::forge_server::Forge;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::cfg::file::{AuthConfig, CarbideConfig, InitialObjectsConfig, ListenMode};
use crate::cfg::resource_pool::{ResourcePoolBackendConfig, ResourcePoolTlsConfig};
use crate::tests::common;
use crate::tests::common::resource_pool::{
    REMOTE_POOL, RemotePool, RemotePoolFixture, with_sql_stall_pool,
};

mod postgres;
mod startup;

// Define an IPv4 pool from a range via the admin grpc
#[crate::sqlx_test]
async fn test_define_range(db_pool: sqlx::PgPool) -> Result<(), eyre::Report> {
    let env = create_test_env(db_pool.clone()).await;
    let toml = r#"
[test_define_range]
type = "ipv4"
ranges = [{ start = "172.0.1.0", end = "172.0.1.255" }]
"#;
    let rp_req = rpc::forge::GrowResourcePoolRequest {
        text: toml.to_string(),
    };
    env.api
        .admin_grow_resource_pool(tonic::Request::new(rp_req))
        .await
        .unwrap();

    let pool: ResourcePool<Ipv4Addr> =
        ResourcePool::new("test_define_range".to_string(), ValueType::Ipv4);

    assert_eq!(
        db::resource_pool::stats(&db_pool, pool.name()).await?,
        St {
            used: 0,
            free: 255,
            auto_assign_free: 255,
            auto_assign_used: 0,
            non_auto_assign_free: 0,
            non_auto_assign_used: 0
        }
    );

    Ok(())
}

// Define an IPv4 pool from a prefix via the admin grpc
#[crate::sqlx_test]
async fn test_define_prefix(db_pool: sqlx::PgPool) -> Result<(), eyre::Report> {
    let env = create_test_env(db_pool.clone()).await;
    let toml = r#"
[test_define_range]
type = "ipv4"
prefix = "172.0.1.0/24"
"#;
    let rp_req = rpc::forge::GrowResourcePoolRequest {
        text: toml.to_string(),
    };
    env.api
        .admin_grow_resource_pool(tonic::Request::new(rp_req))
        .await
        .unwrap();

    let pool: ResourcePool<Ipv4Addr> =
        ResourcePool::new("test_define_range".to_string(), ValueType::Ipv4);

    assert_eq!(
        db::resource_pool::stats(&db_pool, pool.name()).await?,
        St {
            used: 0,
            free: 255,
            auto_assign_free: 255,
            auto_assign_used: 0,
            non_auto_assign_free: 0,
            non_auto_assign_used: 0
        }
    );

    Ok(())
}

#[crate::sqlx_test]
async fn test_grow_ipv6_loopback_pool_backfills_existing_dpus(
    db_pool: sqlx::PgPool,
) -> Result<(), eyre::Report> {
    let env = create_test_env(db_pool.clone()).await;
    let dpu_machine_ids = [
        MachineId::from_str("fm100dskla0ihp0pn4tv7v1js2k2mo37sl0jjr8141okqg8pjpdpfihaa80")?,
        MachineId::from_str("fm100ds27v4uuq7sgs4gsjummskt0b3tedugtpevjrbfh6su081n9jufcq0")?,
    ];

    // These rows predate the optional pool. Growing `lo-ip-v6` at runtime must
    // reconcile them without waiting for another API restart or discovery.
    let mut txn = db_pool.txn_begin().await?;
    for machine_id in &dpu_machine_ids {
        db::machine::create(
            txn.as_mut(),
            None,
            machine_id,
            ManagedHostState::Ready,
            None,
            2,
        )
        .await?;
    }
    txn.commit().await?;

    let toml = r#"
[lo-ip-v6]
type = "ipv6"
prefix = "2001:db8:2389::/126"
"#;
    let grow = || rpc::forge::GrowResourcePoolRequest {
        text: toml.to_string(),
    };
    env.api
        .admin_grow_resource_pool(tonic::Request::new(grow()))
        .await?;

    let mut assigned = HashSet::new();
    let mut versions = Vec::new();
    for machine_id in &dpu_machine_ids {
        let config = db::machine::get_network_config(&db_pool, machine_id).await?;
        assigned.insert(
            config
                .value
                .loopback_ip_v6
                .expect("runtime pool growth should backfill every existing DPU"),
        );
        versions.push(config.version);
    }
    assert_eq!(assigned.len(), dpu_machine_ids.len());

    let stats_after_backfill = db::resource_pool::stats(&db_pool, LOOPBACK_IP_V6).await?;
    assert_eq!(stats_after_backfill.used, dpu_machine_ids.len());

    // Replaying the additive grow request also replays reconciliation. Both the
    // persisted addresses and their group versions must remain unchanged.
    env.api
        .admin_grow_resource_pool(tonic::Request::new(grow()))
        .await?;
    for (machine_id, version) in dpu_machine_ids.iter().zip(versions) {
        let config = db::machine::get_network_config(&db_pool, machine_id).await?;
        assert!(assigned.contains(&config.value.loopback_ip_v6.unwrap()));
        assert_eq!(config.version, version);
    }
    assert_eq!(
        db::resource_pool::stats(&db_pool, LOOPBACK_IP_V6).await?,
        stats_after_backfill
    );

    Ok(())
}

/// Runtime growth commits before backfill without conflating database failures.
#[crate::sqlx_test]
async fn test_grow_ipv6_loopback_pool_preserves_error_kinds_after_commit(
    db_pool: sqlx::PgPool,
) -> Result<(), eyre::Report> {
    use std::error::Error as _;
    use std::time::Duration;

    use futures_util::future::maybe_done;
    use tokio::time::timeout;

    use crate::errors::{CarbideError, CarbideErrorWithLocation};

    let env = create_test_env(db_pool.clone()).await;
    let dpu_id =
        MachineId::from_str("fm100dskla0ihp0pn4tv7v1js2k2mo37sl0jjr8141okqg8pjpdpfihaa80")?;
    let mut setup = db_pool.txn_begin().await?;
    db::machine::create(
        setup.as_mut(),
        None,
        &dpu_id,
        ManagedHostState::Ready,
        None,
        2,
    )
    .await?;
    assert!(!db::resource_pool::pool_has_rows(setup.as_mut(), LOOPBACK_IP_V6).await?);
    setup.commit().await?;
    let before = db::machine::find_one(&db_pool, &dpu_id, Default::default())
        .await?
        .expect("the standalone Ready DPU exists");
    assert!(before.network_config.loopback_ip_v6.is_none());
    let grow = || rpc::forge::GrowResourcePoolRequest {
        text: r#"
[lo-ip-v6]
type = "ipv6"
prefix = "2001:db8:2390::/126"
"#
        .to_string(),
    };

    let mut gate = db_pool.txn_begin().await?;
    sqlx::query("SELECT id FROM machines WHERE id = $1 FOR NO KEY UPDATE")
        .bind(dpu_id)
        .fetch_one(gate.as_mut())
        .await?;
    let api = env.api.clone();
    let request = grow();
    let task = tokio::spawn(async move {
        api.admin_grow_resource_pool(tonic::Request::new(request))
            .await
    });
    let abort_grow = task.abort_handle();
    let task = maybe_done(task);
    tokio::pin!(task);
    let completed_while_held = timeout(Duration::from_secs(10), &mut task).await.is_ok();
    let at_gate = timeout(Duration::from_secs(10), async {
        let current = db::machine::find_one(&db_pool, &dpu_id, Default::default())
            .await?
            .ok_or_else(|| eyre::eyre!("the gated DPU is missing"))?;
        let stats = db::resource_pool::stats(&db_pool, LOOPBACK_IP_V6).await?;
        let allocations: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM resource_pool_allocations WHERE pool_name = $1 AND owner_id = $2",
        )
        .bind(LOOPBACK_IP_V6)
        .bind(dpu_id)
        .fetch_one(&db_pool)
        .await?;
        let bindings = db::resource_pool::binding::all(&db_pool).await?;
        Ok::<_, eyre::Report>((current, stats, allocations, bindings))
    })
    .await;
    let released = gate.rollback().await;
    let joined_after_release = timeout(Duration::from_secs(30), &mut task).await.is_ok();
    if !joined_after_release {
        abort_grow.abort();
        timeout(Duration::from_secs(30), &mut task)
            .await
            .expect("cancelled GrowResourcePool must join after releasing the DPU");
    }
    let result = task
        .as_mut()
        .take_output()
        .expect("GrowResourcePool task joined");
    tracing::info!(
        ?completed_while_held,
        ?joined_after_release,
        ?result,
        "Joined pool growth before checking committed growth and rejected backfill"
    );
    released?;
    assert!(
        completed_while_held,
        "NOWAIT backfill must finish while the eligible DPU remains busy"
    );
    assert!(
        joined_after_release,
        "GrowResourcePool required cancellation after gate release"
    );
    let (current, stats, allocations, bindings) =
        at_gate.expect("observe committed growth while the DPU remains locked")?;
    let error = result?.expect_err("the busy DPU must leave backfill incomplete");
    let message = "resource pool growth committed; IPv6 loopback backfill is busy";
    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert_eq!(error.message(), message);
    assert_eq!(
        error.metadata().get("nico-error-code").unwrap(),
        "NICO-API-503"
    );
    assert_eq!(error.metadata().get("nico-error-text").unwrap(), message);
    assert_eq!(
        error.metadata().get("nico-error-mitigation").unwrap(),
        "Pool growth has committed. Check the current pool configuration and remaining IPv6 loopback assignments before retrying the same growth request after database contention clears."
    );
    let wrapped = error
        .source()
        .expect("standard typed status source")
        .downcast_ref::<CarbideErrorWithLocation>()
        .expect("Carbide error and location");
    let CarbideError::Ipv6LoopbackBackfillContended { source } = &wrapped.error else {
        panic!("expected the source-bearing backfill error: {wrapped:?}");
    };
    assert!(wrapped.location.contains("handlers/resource_pool.rs"));
    let db::DatabaseError::Sqlx(annotated) = source.as_ref() else {
        panic!("expected the original annotated SQLx error: {source:?}");
    };
    assert_eq!(
        annotated
            .source
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("55P03")
    );
    assert_eq!(current.state.value, ManagedHostState::Ready);
    assert_eq!(current.state.version, before.state.version);
    assert_eq!(current.network_config.value, before.network_config.value);
    assert_eq!(
        current.network_config.version,
        before.network_config.version
    );
    assert_eq!(
        allocations, 0,
        "failed backfill attempts must release reservations"
    );
    assert_eq!(stats.used, 0);
    assert_eq!(stats.free, 4, "the IPv6 pool growth remains committed");
    let binding = bindings
        .iter()
        .find(|binding| binding.pool_name == LOOPBACK_IP_V6)
        .expect("the growth binding commits with the pool values");
    assert_eq!(binding.backend_kind, ResourcePoolBackendKind::Integrated);
    assert_eq!(binding.value_domain, ResourcePoolValueDomain::IpAddress);
    assert_eq!(binding.authority_id, INTEGRATED_AUTHORITY_ID);

    env.api
        .admin_grow_resource_pool(tonic::Request::new(grow()))
        .await?;
    let reconciled = db::machine::get_network_config(&db_pool, &dpu_id).await?;
    let mut expected = before.network_config.value;
    expected.loopback_ip_v6 = reconciled.loopback_ip_v6;
    assert!(expected.loopback_ip_v6.is_some());
    assert_eq!(reconciled.value, expected);
    assert_eq!(
        reconciled.version.version_nr(),
        before.network_config.version.version_nr() + 1
    );
    assert_eq!(db::resource_pool::binding::all(&db_pool).await?, bindings);
    let stats = db::resource_pool::stats(&db_pool, LOOPBACK_IP_V6).await?;
    assert_eq!(stats.used, 1);
    assert_eq!(stats.free, 3);

    // Reuse the committed pool for a distinct failure boundary: a non-lock
    // SQLx error must keep its ordinary Internal conversion after growth.
    let second_dpu =
        MachineId::from_str("fm100ds27v4uuq7sgs4gsjummskt0b3tedugtpevjrbfh6su081n9jufcq0")?;
    let mut setup = db_pool.txn_begin().await?;
    db::machine::create(
        setup.as_mut(),
        None,
        &second_dpu,
        ManagedHostState::Ready,
        None,
        2,
    )
    .await?;
    sqlx::raw_sql(
        "CREATE FUNCTION reject_test_ipv6_backfill() RETURNS trigger AS $$
         BEGIN
             RAISE EXCEPTION 'test backfill constraint failure' USING ERRCODE = '23514';
         END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER reject_test_ipv6_backfill
             BEFORE UPDATE OF network_config ON machines
             FOR EACH ROW WHEN (NEW.network_config->>'loopback_ip_v6' IS NOT NULL)
             EXECUTE FUNCTION reject_test_ipv6_backfill()",
    )
    .execute(setup.as_mut())
    .await?;
    setup.commit().await?;
    let more_capacity = || rpc::forge::GrowResourcePoolRequest {
        text: "[lo-ip-v6]\ntype = \"ipv6\"\nprefix = \"2001:db8:2391::/126\"\n".to_string(),
    };
    let error = env
        .api
        .admin_grow_resource_pool(tonic::Request::new(more_capacity()))
        .await
        .expect_err("the injected non-lock database failure must propagate");
    assert_eq!(error.code(), tonic::Code::Internal);
    assert_eq!(error.message(), "internal database error");
    assert!(
        error
            .metadata()
            .get("nico-error-mitigation")
            .unwrap()
            .to_str()?
            .starts_with("Pool growth has committed or been acknowledged.")
    );
    let wrapped = error
        .source()
        .unwrap()
        .downcast_ref::<CarbideErrorWithLocation>()
        .unwrap();
    let CarbideError::DBError(annotated) = &wrapped.error else {
        panic!("non-lock failures must retain the ordinary DBError: {wrapped:?}");
    };
    assert_eq!(
        annotated
            .source
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("23514")
    );
    let stats = db::resource_pool::stats(&db_pool, LOOPBACK_IP_V6).await?;
    assert_eq!(stats.used, 1);
    assert_eq!(stats.free, 7, "the second growth also remains committed");
    assert_eq!(db::resource_pool::binding::all(&db_pool).await?, bindings);
    sqlx::raw_sql(
        "DROP TRIGGER reject_test_ipv6_backfill ON machines;
         DROP FUNCTION reject_test_ipv6_backfill()",
    )
    .execute(&db_pool)
    .await?;
    // A native allocator failure is wrapped one level deeper than a machine
    // write failure. It must still expose 55P03 as retryable contention.
    sqlx::raw_sql(
        "CREATE FUNCTION reject_native_ipv6_allocation() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'test native lock timeout' USING ERRCODE = '55P03'; END; $$;
         CREATE TRIGGER reject_native_ipv6_allocation BEFORE INSERT ON resource_pool_allocations
         FOR EACH ROW WHEN (NEW.pool_name = 'lo-ip-v6')
         EXECUTE FUNCTION reject_native_ipv6_allocation();",
    )
    .execute(&db_pool)
    .await?;
    let error = env
        .api
        .admin_grow_resource_pool(tonic::Request::new(more_capacity()))
        .await
        .expect_err("native lock timeout must leave backfill incomplete");
    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert_eq!(
        error.metadata().get("nico-error-code").unwrap(),
        "NICO-API-503"
    );
    assert_eq!(
        db::resource_pool::stats(&db_pool, LOOPBACK_IP_V6)
            .await?
            .used,
        1
    );
    assert!(
        db::machine::get_network_config(&db_pool, &second_dpu)
            .await?
            .loopback_ip_v6
            .is_none()
    );
    sqlx::raw_sql("DROP TRIGGER reject_native_ipv6_allocation ON resource_pool_allocations; DROP FUNCTION reject_native_ipv6_allocation();")
        .execute(&db_pool).await?;
    env.api
        .admin_grow_resource_pool(tonic::Request::new(more_capacity()))
        .await?;
    assert!(
        db::machine::get_network_config(&db_pool, &second_dpu)
            .await?
            .loopback_ip_v6
            .is_some()
    );
    Ok(())
}

#[crate::sqlx_test]
async fn test_simple(db_pool: sqlx::PgPool) -> Result<(), eyre::Report> {
    let mut txn = db_pool.txn_begin().await?;
    let pool = ResourcePool::new("test_simple".to_string(), ValueType::Integer);

    // one auto-assignable value in the pool
    db::resource_pool::populate(&pool, &mut txn, vec!["1".to_string()], true).await?;

    // one non-auto-assignable value in the pool
    db::resource_pool::populate(&pool, &mut txn, vec!["2".to_string()], false).await?;

    // Get an auto-allocated value
    let auto_allocated =
        db::resource_pool::allocate(&pool, &mut txn, OwnerType::Machine, "123", None).await?;
    assert_eq!(auto_allocated, "1");
    assert_eq!(
        db::resource_pool::stats(&mut *txn, pool.name()).await?,
        St {
            used: 1,
            free: 1,
            auto_assign_free: 0,
            auto_assign_used: 1,
            non_auto_assign_free: 1,
            non_auto_assign_used: 0
        }
    );

    // no more auto values
    match db::resource_pool::allocate(&pool, &mut txn, OwnerType::Machine, "id456", None).await {
        Err(db::resource_pool::ResourcePoolDatabaseError::ResourcePool(
            ResourcePoolError::Empty,
        )) => {} // expected
        Err(err) => panic!("Unexpected err: {err}"),
        Ok(_) => panic!("Pool should be empty"),
    }

    // Get an non-auto-allocated value
    let non_auto_allocated = db::resource_pool::allocate(
        &pool,
        &mut txn,
        OwnerType::Machine,
        "123",
        Some("2".to_string()),
    )
    .await?;
    assert_eq!(non_auto_allocated, "2");
    assert_eq!(
        db::resource_pool::stats(&mut *txn, pool.name()).await?,
        St {
            used: 2,
            free: 0,
            auto_assign_free: 0,
            auto_assign_used: 1,
            non_auto_assign_free: 0,
            non_auto_assign_used: 1
        }
    );

    // return the values
    assert_eq!(
        db::resource_pool::release(
            &carbide_instrument::Instrumentation::noop(),
            &pool,
            &mut txn,
            auto_allocated,
            OwnerType::Machine,
            "123"
        )
        .await?,
        db::ConditionalWrite::Applied(()),
    );
    assert_eq!(
        db::resource_pool::release(
            &carbide_instrument::Instrumentation::noop(),
            &pool,
            &mut txn,
            non_auto_allocated,
            OwnerType::Machine,
            "123",
        )
        .await?,
        db::ConditionalWrite::Applied(()),
    );

    assert_eq!(
        db::resource_pool::stats(&mut *txn, pool.name()).await?,
        St {
            used: 0,
            free: 2,
            auto_assign_free: 1,
            auto_assign_used: 0,
            non_auto_assign_free: 1,
            non_auto_assign_used: 0
        }
    );

    txn.rollback().await?;
    Ok(())
}

#[crate::sqlx_test]
async fn test_rollback(db_pool: sqlx::PgPool) -> Result<(), eyre::Report> {
    let pool = ResourcePool::new("test_rollback".to_string(), ValueType::Integer);

    // Pool has a single value
    let mut txn = db_pool.txn_begin().await?;
    db::resource_pool::populate(&pool, &mut txn, vec![1], true).await?;
    txn.commit().await?;

    // Which we allocate then rollback
    let mut txn = db_pool.txn_begin().await?;
    db::resource_pool::allocate(&pool, &mut txn, OwnerType::Machine, "my_id", None).await?;
    assert_eq!(
        db::resource_pool::stats(&mut *txn, pool.name()).await?,
        St {
            used: 1,
            free: 0,
            auto_assign_free: 0,
            auto_assign_used: 1,
            non_auto_assign_free: 0,
            non_auto_assign_used: 0
        }
    );
    txn.rollback().await?;

    // The single value should be available
    assert_eq!(
        db::resource_pool::stats(&db_pool, pool.name()).await?,
        St {
            used: 0,
            free: 1,
            auto_assign_free: 1,
            auto_assign_used: 0,
            non_auto_assign_free: 0,
            non_auto_assign_used: 0
        }
    );
    let mut txn = db_pool.txn_begin().await?;
    db::resource_pool::allocate(&pool, &mut txn, OwnerType::Machine, "my_id", None).await?;
    txn.commit().await?;

    // And now it's really allocated
    assert_eq!(
        db::resource_pool::stats(&db_pool, pool.name()).await?,
        St {
            used: 1,
            free: 0,
            auto_assign_free: 0,
            auto_assign_used: 1,
            non_auto_assign_free: 0,
            non_auto_assign_used: 0
        }
    );

    Ok(())
}

/// The database listing helper preserves integer, address, and prefix bounds
/// while keeping automatic and manual inventory counts separate.
#[crate::sqlx_test]
async fn test_list(db_pool: sqlx::PgPool) -> Result<(), eyre::Report> {
    let mut txn = db_pool.txn_begin().await?;
    let names = &["a", "b", "ib_fabrics.test.pkey"];
    let max = &[10, 100, 500];

    // Setup
    let pool1 = ResourcePool::new(names[0].to_string(), ValueType::Integer);
    let pool2 = ResourcePool::new(names[1].to_string(), ValueType::Integer);
    let pool3 = ResourcePool::new(names[2].to_string(), ValueType::Integer);
    db::resource_pool::populate(&pool1, &mut txn, (1..=max[0]).collect::<Vec<_>>(), true).await?;
    db::resource_pool::populate(&pool2, &mut txn, (1..=max[1]).collect::<Vec<_>>(), true).await?;
    db::resource_pool::populate(&pool3, &mut txn, (1..=max[2]).collect::<Vec<_>>(), true).await?;
    for _ in 1..=5 {
        let _ = db::resource_pool::allocate(&pool1, &mut txn, OwnerType::Machine, "my_id", None)
            .await
            .unwrap();
    }

    // Growing an address pool with the other family still leaves one logical
    // pool. Its bounds are addresses, without `/32` or `/128` suffixes.
    let address_pool = ResourcePool::<IpAddr>::new("mixed-address".to_owned(), ValueType::Ipv4);
    db::resource_pool::populate(&address_pool, &mut txn, vec!["192.0.2.2".parse()?], true).await?;
    let address_pool = ResourcePool::<IpAddr>::new("mixed-address".to_owned(), ValueType::Ipv6);
    db::resource_pool::populate(&address_pool, &mut txn, vec!["2001:db8::2".parse()?], true)
        .await?;

    // Delegated prefixes need the length as part of their bounds. Include both
    // assignment modes so the added SQL branch must preserve all six counts.
    let prefix_pool = ResourcePool::<Ipv6Network>::new("prefix".to_owned(), ValueType::Ipv6Prefix);
    db::resource_pool::populate(
        &prefix_pool,
        &mut txn,
        vec!["2001:db8::/120".parse()?, "2001:db8::100/120".parse()?],
        true,
    )
    .await?;
    db::resource_pool::populate(
        &prefix_pool,
        &mut txn,
        vec!["2001:db8::200/120".parse()?],
        false,
    )
    .await?;
    db::resource_pool::allocate(
        &prefix_pool,
        &mut txn,
        OwnerType::Machine,
        "prefix-owner",
        None,
    )
    .await?;

    let all = db::resource_pool::all(&mut txn).await?;

    assert_eq!(
        all.iter()
            .map(|snapshot| snapshot.name.as_str())
            .collect::<Vec<_>>(),
        ["a", "b", "ib_fabrics.test.pkey", "mixed-address", "prefix"],
    );
    for (i, snapshot) in all.iter().take(names.len()).enumerate() {
        assert_eq!(names[i], snapshot.name);
        assert_eq!(1, snapshot.min.parse::<i32>()?);
        assert_eq!(max[i], snapshot.max.parse::<i32>()?);
        if i == 0 {
            assert_eq!(5, snapshot.stats.used);
            assert_eq!(5, snapshot.stats.free);
        } else {
            assert_eq!(0, snapshot.stats.used);
        }
    }
    let addresses = &all[3];
    assert_eq!(addresses.min, "192.0.2.2");
    assert_eq!(addresses.max, "2001:db8::2");
    assert_eq!(addresses.stats.free, 2);

    let prefixes = &all[4];
    assert_eq!(prefixes.min, "2001:db8::/120");
    assert_eq!(prefixes.max, "2001:db8::200/120");
    assert_eq!(
        prefixes.stats,
        St {
            used: 1,
            free: 2,
            auto_assign_used: 1,
            auto_assign_free: 1,
            non_auto_assign_used: 0,
            non_auto_assign_free: 1,
        },
    );

    Ok(())
}

#[crate::sqlx_test]
async fn test_allocate(db_pool: sqlx::PgPool) -> Result<(), eyre::Report> {
    let pool = ResourcePool::new("test_rollback".to_string(), ValueType::Integer);

    let mut txn = db_pool.txn_begin().await?;
    db::resource_pool::populate(&pool, &mut txn, vec![1, 2], true).await?; // Auto-assign
    txn.commit().await?;

    // allocate in one transaction
    let mut txn1 = db_pool.txn_begin().await?;
    let v1 =
        db::resource_pool::allocate(&pool, &mut txn1, OwnerType::Machine, "my_id", None).await?;
    assert_eq!(
        db::resource_pool::stats(&mut *txn1, pool.name()).await?,
        St {
            used: 1,
            free: 1,
            auto_assign_free: 1,
            auto_assign_used: 1,
            non_auto_assign_free: 0,
            non_auto_assign_used: 0
        }
    );

    // allocate in second transaction
    let mut txn2 = db_pool.txn_begin().await?;
    let v2 =
        db::resource_pool::allocate(&pool, &mut txn2, OwnerType::Machine, "my_id", None).await?;
    assert_eq!(
        db::resource_pool::stats(&mut *txn2, pool.name()).await?,
        St {
            used: 1,
            free: 1,
            auto_assign_free: 1,
            auto_assign_used: 1,
            non_auto_assign_free: 0,
            non_auto_assign_used: 0
        }
    );
    // commit second transaction
    txn2.commit().await.expect("txn2 commit failed");
    txn1.commit().await.expect("txn1 commit failed");

    assert_eq!(
        db::resource_pool::stats(&db_pool, pool.name()).await?,
        St {
            used: 2,
            free: 0,
            auto_assign_free: 0,
            auto_assign_used: 2,
            non_auto_assign_free: 0,
            non_auto_assign_used: 0
        }
    );
    assert_ne!(v1, v2);
    Ok(())
}

/// An unknown provider pool fails before Core persists the binding or seeds its inventory.
/// A corrected alias serves VPCs across restarts with and without the original seed.
#[crate::sqlx_test]
async fn startup_allocates_from_a_configured_and_then_retained_grpc_pool(
    db_pool: sqlx::PgPool,
) -> eyre::Result<()> {
    use carbide_resource_pool::provider::ResourcePoolProviderError;
    use carbide_resource_pool_api::v1;

    let fixture = RemotePoolFixture::start(db_pool.clone()).await?;
    let mut config = pool_startup_config(&fixture.env);
    config.listen_only = false;
    config.resource_pool_backends = fixture.env.config.resource_pool_backends.clone();
    let initial_objects: InitialObjectsConfig = toml::from_str(
        r#"
        [pools.vpc-vni]
        type = "integer"
        backend = "fabric"
        remote_pool = "test-remote-integer"
        ranges = [{ start = "20001", end = "20004" }]

        [vpcs.first-vpc]
        network_virtualization_type = "flat"
        organization_id = "grpc-tenant"
        "#,
    )?;
    config.pools = initial_objects.pools.clone();
    config.vpcs = initial_objects.vpcs.clone();
    // An existing Integrated binding cannot be transferred by changing TOML.
    let before = pool_database_snapshot(&db_pool).await?;
    let error = start_and_stop_runtime(&fixture.env, config.clone())
        .await
        .expect_err("vpc-vni is already bound to Integrated");
    assert!(
        format!("{error:#}").contains("cannot change its saved backend"),
        "{error:#}"
    );
    assert_eq!(fixture.provider.describes.load(Ordering::SeqCst), 0);
    assert_eq!(pool_database_snapshot(&db_pool).await?, before);

    // Set up the same configuration on a site with a fresh vpc-vni pool.
    remove_fixture_pool(&db_pool, VPC_VNI).await?;
    // An unrelated unbound pool must not be adopted during an invalid boot.
    let native = ResourcePool::new("unbound-local".into(), ValueType::Integer);
    let mut txn = db_pool.txn_begin().await?;
    db::resource_pool::populate(&native, &mut txn, vec![42], true).await?;
    txn.commit().await?;
    let before = pool_database_snapshot(&db_pool).await?;

    // Even if the provider agrees with an IPv4 declaration, VPCs consume integers.
    let mut wrong_domain = config.clone();
    let ipv4_definition = toml::from_str(
        r#"
        type = "ipv4"
        prefix = "192.0.2.0/24"
        "#,
    )?;
    wrong_domain
        .pools
        .as_mut()
        .expect("pool seeds")
        .get_mut(VPC_VNI)
        .expect("VNI pool")
        .definition = ipv4_definition;
    *fixture
        .provider
        .describe_response
        .lock()
        .expect("Describe response") = Some(v1::DescribeResponse {
        authority_id: "test-fabric".into(),
        pool_id: "test-integers".into(),
        value_domain: v1::ValueDomain::IpAddress as i32,
        ..Default::default()
    });
    let error = start_and_stop_runtime(&fixture.env, wrong_domain)
        .await
        .expect_err("VNI pool needs integers");
    let diagnostic = format!("{error:#}");
    assert!(
        diagnostic.contains(VPC_VNI) && diagnostic.contains("requires integer"),
        "{diagnostic}"
    );
    assert_eq!(fixture.provider.describes.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 0);
    assert_eq!(pool_database_snapshot(&db_pool).await?, before);
    *fixture
        .provider
        .describe_response
        .lock()
        .expect("Describe response") = None;

    let mut missing_alias = config.clone();
    missing_alias
        .pools
        .as_mut()
        .expect("pool seeds")
        .get_mut(VPC_VNI)
        .expect("VNI pool")
        .remote_pool = None;
    let error = start_and_stop_runtime(&fixture.env, missing_alias)
        .await
        .expect_err("provider does not recognize the logical vpc-vni name");
    assert!(error.to_string().contains(VPC_VNI), "{error:#}");
    assert!(
        matches!(error.downcast_ref::<ResourcePoolProviderError>(),
            Some(ResourcePoolProviderError::Rpc(status)) if status.code() == tonic::Code::NotFound),
        "{error:#}"
    );
    assert_eq!(pool_database_snapshot(&db_pool).await?, before);
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 0);

    let mut from_initial_objects = config.clone();
    from_initial_objects.pools = None;
    from_initial_objects.vpcs = None;
    start_and_stop_runtime_with_initial_objects(
        &fixture.env,
        from_initial_objects,
        Some(initial_objects),
    )
    .await?;
    let binding = db::resource_pool::binding::load(&db_pool, VPC_VNI)
        .await?
        .expect("configured VNI pool binding");
    assert_eq!(binding.backend_kind, ResourcePoolBackendKind::Grpc);
    assert_eq!(binding.backend_name.as_deref(), Some("fabric"));
    assert_eq!(binding.authority_id, "test-fabric");
    assert_eq!(binding.remote_pool, REMOTE_POOL);
    let definition = carbide_resource_pool::registration::latest_accepted(&db_pool, &binding)
        .await?
        .expect("registered VNI pool");
    assert_eq!(
        definition.pool.expect("provider pool").pool_id,
        "test-integers"
    );
    let first = db::vpc::find_by_name(&db_pool, "first-vpc").await?;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].status.vni, Some(20_001));

    // Allocating a fresh VNI proves each new runtime can use its registry.
    for (pool_seeds, name, vni) in [
        (config.pools.take(), "second-vpc", 20_002),
        (Some(HashMap::new()), "third-vpc", 20_003),
    ] {
        config.pools = pool_seeds;
        let vpcs = config.vpcs.as_mut().expect("VPC seeds");
        vpcs.insert(name.to_owned(), vpcs["first-vpc"].clone());
        start_and_stop_runtime(&fixture.env, config.clone()).await?;
        let retained = db::resource_pool::binding::load(&db_pool, VPC_VNI).await?;
        assert_eq!(retained.as_ref(), Some(&binding));
        let created = db::vpc::find_by_name(&db_pool, name).await?;
        assert_eq!(created.len(), 1, "{name}");
        assert_eq!(created[0].status.vni, Some(vni), "{name}");
    }
    assert_eq!(db::vpc::find_by_name(&db_pool, "first-vpc").await?, first);
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 3);
    fixture.stop().await
}

/// An unbound native allocation or seed still belongs to Integrated. A listener
/// skips only genuinely absent pools; neither startup mode transfers ownership.
#[crate::sqlx_test]
async fn grpc_startup_preserves_unbound_native_allocations(
    db_pool: sqlx::PgPool,
) -> eyre::Result<()> {
    use carbide_resource_pool::ResourcePoolRegistryError;

    let fixture = RemotePoolFixture::start(db_pool.clone()).await?;
    let mut config = pool_startup_config(&fixture.env);
    config.resource_pool_backends = fixture.env.config.resource_pool_backends.clone();
    let selection: model::resource_pool::ResourcePoolConfig = toml::from_str(
        r#"
        type = "integer"
        backend = "fabric"
        remote_pool = "test-integers"
        ranges = [{ start = "41", end = "44" }]
        "#,
    )?;
    let pool = ResourcePool::new("legacy-vni".to_owned(), ValueType::Integer);
    config.pools = Some(HashMap::from([(pool.name().to_owned(), selection.clone())]));

    // A listener skips a configuration-only pool even with a reachable provider.
    config.listen_only = true;
    start_and_stop_runtime(&fixture.env, config.clone()).await?;
    assert_eq!(fixture.provider.describes.load(Ordering::SeqCst), 0);
    assert!(
        db::resource_pool::binding::load(&db_pool, pool.name())
            .await?
            .is_none()
    );

    let mut txn = db_pool.txn_begin().await?;
    db::resource_pool::insert_pool_def(&mut txn, "seed-only", &selection.definition).await?;
    db::resource_pool::populate(&pool, &mut txn, vec![42], true).await?;
    db::resource_pool::allocate(&pool, &mut txn, OwnerType::Vpc, "existing-vpc", None).await?;
    txn.commit().await?;
    let before = pool_database_snapshot(&db_pool).await?;
    for (listen_only, pool_name) in [
        (true, "seed-only"),
        (true, pool.name()),
        (false, pool.name()),
    ] {
        config.listen_only = listen_only;
        config.pools = Some(HashMap::from([(pool_name.to_owned(), selection.clone())]));
        let error = start_and_stop_runtime(&fixture.env, config.clone())
            .await
            .expect_err("unbound native inventory cannot move to a provider");
        assert!(
            matches!(
                error.downcast_ref::<ResourcePoolRegistryError>(),
                Some(ResourcePoolRegistryError::IntegratedInventory { name }) if name == pool_name
            ),
            "listen_only={listen_only}: {error:#}"
        );
        assert_eq!(pool_database_snapshot(&db_pool).await?, before);
        assert_eq!(fixture.provider.describes.load(Ordering::SeqCst), 0);
    }
    fixture.stop().await
}

/// A stalled lookup of the legacy seed must identify the pool and return within
/// Core's inventory-read budget even without a PostgreSQL statement timeout.
#[crate::sqlx_test]
async fn grpc_startup_bounds_a_stalled_native_inventory_read(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    let options = options.options([("statement_timeout", "0"), ("lock_timeout", "0")]);
    // The blocker, inventory reader, and lock observer each need a connection.
    with_sql_stall_pool(pool_options.max_connections(3), options, |database| async move {
        let mut blocker = database.txn_begin().await?;
        let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await?;
        sqlx::query("LOCK TABLE resource_pool_def IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *blocker)
            .await?;
        let mut lookup = Box::pin(crate::resource_pool::has_integrated_inventory(&database, "locked-pool"));
        tokio::select! {
            result = &mut lookup => panic!("inventory lookup finished before reaching the lock: {result:?}"),
            _ = crate::tests::wait_for_blocked_query(&database, blocker_pid, "FROM resource_pool_def") => {},
        }
        let result = tokio::time::timeout(Duration::from_secs(10), lookup).await;
        blocker.rollback().await?;
        let error = result?.expect_err("Core's read deadline must expire while the seed is locked");
        assert!(error.is::<tokio::time::error::Elapsed>(), "{error:#}");
        assert!(error.to_string().contains("locked-pool"), "{error:#}");
        Ok(())
    })
    .await
}

#[crate::sqlx_test]
async fn listen_only_restart_preserves_existing_pools_and_skips_new_declarations(
    db_pool: sqlx::PgPool,
) -> eyre::Result<()> {
    let env = create_test_env(db_pool.clone()).await;
    // Add a pool as it existed before backend bindings. Listen-only startup
    // must adopt it without adding or changing any of its allocation values.
    let legacy_pool = ResourcePool::new("listen-only-legacy".to_owned(), ValueType::Integer);
    let mut txn = db_pool.txn_begin().await?;
    db::resource_pool::populate(&legacy_pool, &mut txn, vec![42], true).await?;
    txn.commit().await?;

    let provider = std::net::TcpListener::bind("127.0.0.1:0")?;
    provider.set_nonblocking(true)?;
    let absent_certificate = std::env::temp_dir().join(format!(
        "missing-resource-pool-{}.pem",
        uuid::Uuid::new_v4()
    ));
    assert!(!absent_certificate.exists());
    let original_bindings = db::resource_pool::binding::all(&db_pool).await?;
    assert!(
        original_bindings
            .iter()
            .all(|binding| binding.pool_name != legacy_pool.name())
    );
    let original_inventory: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT to_jsonb(resource_pool) FROM resource_pool ORDER BY name, value",
    )
    .fetch_all(&db_pool)
    .await?;
    let original_definitions = db::resource_pool::all_stored_defs(&db_pool).await?;
    let pkey_name = model::resource_pool::common::ib_pkey_pool_name("default");
    let original_pkey_stats = db::resource_pool::stats(&db_pool, &pkey_name).await?;
    let mut adopted_binding = None;

    for restart in [false, true] {
        let mut config = pool_startup_config(&env);
        config.listen_only = true;
        config.ib_config = Some(carbide_ib_fabric::config::IBFabricConfig {
            enabled: true,
            ..Default::default()
        });
        config.ib_fabrics.get_mut("default").unwrap().pkeys = vec![model::resource_pool::Range {
            start: "2000".to_owned(),
            end: "2003".to_owned(),
            auto_assign: true,
        }];
        config.resource_pool_backends.insert(
            "fabric".to_owned(),
            ResourcePoolBackendConfig::Grpc {
                endpoint: format!("https://{}", provider.local_addr()?).parse()?,
                tls: Some(ResourcePoolTlsConfig {
                    ca_cert_file: Some(absent_certificate.clone()),
                    client_cert_file: Some(absent_certificate.clone()),
                    client_key_file: Some(absent_certificate.clone()),
                }),
            },
        );
        config.resource_pool_backends.insert(
            "local-alias".to_owned(),
            ResourcePoolBackendConfig::Integrated,
        );
        // A new pool may reference a provider whose credentials have not been mounted.
        let backend = if restart { "fabric" } else { "local-alias" };
        config.pools = Some(HashMap::from([(
            "listen-only-new".to_owned(),
            model::resource_pool::ResourcePoolConfig {
                definition: model::resource_pool::ResourcePoolDef {
                    pool_type: model::resource_pool::ResourcePoolType::Ipv4,
                    prefix: Some("192.0.2.0/30".to_owned()),
                    ranges: Vec::new(),
                    delegate_prefix_len: None,
                },
                backend: Some(backend.to_owned()),
                remote_pool: None,
            },
        )]));

        // Seed declarations do not change an existing pool's value type.
        config.pools.get_or_insert_default().insert(
            model::resource_pool::common::LOOPBACK_IP.to_owned(),
            model::resource_pool::ResourcePoolDef {
                pool_type: model::resource_pool::ResourcePoolType::Integer,
                prefix: None,
                ranges: vec![model::resource_pool::Range {
                    start: "1".to_owned(),
                    end: "3".to_owned(),
                    auto_assign: true,
                }],
                delegate_prefix_len: None,
            }
            .into(),
        );

        assert_ne!(start_and_stop_runtime(&env, config).await?.port(), 0);
        let mut bindings = db::resource_pool::binding::all(&db_pool).await?;
        let legacy_index = bindings
            .iter()
            .position(|binding| binding.pool_name == legacy_pool.name())
            .expect("listen-only startup must bind the existing legacy pool");
        let legacy_binding = bindings.remove(legacy_index);
        assert_eq!(
            legacy_binding.value_domain,
            ResourcePoolValueDomain::Integer
        );
        assert_eq!(
            legacy_binding.backend_kind,
            ResourcePoolBackendKind::Integrated
        );
        assert_eq!(legacy_binding.backend_name, None);
        assert_eq!(legacy_binding.authority_id, INTEGRATED_AUTHORITY_ID);
        assert_eq!(legacy_binding.remote_pool, legacy_pool.name());
        assert!(!legacy_binding.binding_id.is_nil());
        if let Some(original) = &adopted_binding {
            assert_eq!(&legacy_binding, original);
        } else {
            adopted_binding = Some(legacy_binding);
        }
        assert_eq!(bindings, original_bindings);
        let inventory: Vec<serde_json::Value> = sqlx::query_scalar(
            "SELECT to_jsonb(resource_pool) FROM resource_pool ORDER BY name, value",
        )
        .fetch_all(&db_pool)
        .await?;
        assert_eq!(inventory, original_inventory);
        assert_eq!(
            db::resource_pool::all_stored_defs(&db_pool).await?,
            original_definitions
        );
        assert_eq!(
            db::resource_pool::stats(&db_pool, &pkey_name).await?,
            original_pkey_stats
        );
        let seeded_rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM resource_pool WHERE name = 'listen-only-new'")
                .fetch_one(&db_pool)
                .await?;
        assert_eq!(seeded_rows, 0);
        assert_eq!(
            provider.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    Ok(())
}

#[crate::sqlx_test]
async fn authoritative_restart_grows_pkeys_and_preserves_allocations_and_seeded_pools(
    db_pool: sqlx::PgPool,
) -> eyre::Result<()> {
    let env = create_test_env(db_pool.clone()).await;
    let pkey_pool = &env.common_pools.infiniband.pkey_pools["default"];
    remove_fixture_pool(&db_pool, pkey_pool.name()).await?;
    let mut config = pool_startup_config(&env);
    config.listen_only = false;
    config.ib_config = Some(carbide_ib_fabric::config::IBFabricConfig {
        enabled: true,
        ..Default::default()
    });
    config.ib_fabrics.get_mut("default").unwrap().pkeys = vec![model::resource_pool::Range {
        start: "2000".to_owned(),
        end: "2001".to_owned(),
        auto_assign: true,
    }];
    config.pools = Some(HashMap::from([(
        "startup-seed".to_owned(),
        model::resource_pool::ResourcePoolDef {
            pool_type: model::resource_pool::ResourcePoolType::Ipv4,
            prefix: Some("192.0.2.0/30".to_owned()),
            ranges: Vec::new(),
            delegate_prefix_len: None,
        }
        .into(),
    )]));
    assert_ne!(
        start_and_stop_runtime(&env, config.clone()).await?.port(),
        0
    );
    let mut txn = db_pool.txn_begin().await?;
    let pkey = db::resource_pool::allocate(
        pkey_pool,
        &mut txn,
        OwnerType::IBPartition,
        "existing-partition",
        None,
    )
    .await?;
    txn.commit().await?;
    assert_eq!(pkey, 2000);
    let original = pool_database_snapshot(&db_pool).await?;
    let binding = original
        .bindings
        .iter()
        .find(|binding| binding.pool_name == pkey_pool.name())
        .unwrap();
    assert!(!binding.binding_id.is_nil());
    assert_eq!(binding.value_domain, ResourcePoolValueDomain::Integer);

    // PKey ranges grow on restart; ordinary pool declarations remain seeds.
    config.ib_fabrics.get_mut("default").unwrap().pkeys[0].end = "2002".to_owned();
    config
        .pools
        .as_mut()
        .unwrap()
        .get_mut("startup-seed")
        .unwrap()
        .definition
        .prefix = Some("198.51.100.0/30".to_owned());
    assert_ne!(start_and_stop_runtime(&env, config).await?.port(), 0);
    let mut restarted = pool_database_snapshot(&db_pool).await?;
    let new_pkey = restarted
        .inventory
        .iter()
        .position(|row| row["name"] == pkey_pool.name() && row["value"] == "2001")
        .expect("restart must extend the enabled fabric's PKey inventory");
    restarted.inventory.remove(new_pkey);
    assert_eq!(restarted, original);

    let mut txn = db_pool.txn_begin().await?;
    let added_pkey = db::resource_pool::allocate(
        pkey_pool,
        &mut txn,
        OwnerType::IBPartition,
        "new-partition",
        None,
    )
    .await?;
    txn.commit().await?;
    assert_eq!(added_pkey, 2001);
    Ok(())
}

/// Configured fabric growth uses the production startup helper, preserving
/// existing assignments and seed snapshots while accepting new eligibility.
#[crate::sqlx_test]
async fn remote_pkey_startup_grows_configured_ranges_without_reseeding(
    database: sqlx::PgPool,
) -> eyre::Result<()> {
    use carbide_resource_pool::{PoolDefinitionSource, registration};
    use carbide_uuid::infiniband::IBPartitionId;
    use model::ib::DEFAULT_IB_FABRIC_NAME;
    use model::ib_partition::PKEY_ALLOCATION_SLOT;
    use model::resource_pool::allocation::{AllocationSource, AllocationState};
    use model::resource_pool::remote::AllocationResult;
    use model::resource_pool::{Range, ResourcePoolDef, ResourcePoolType};

    const PKEY_POOL: &str = "ib_fabrics.default.pkey";
    let mut fixture = RemotePoolFixture::start_with_values(
        database,
        &[RemotePool {
            name: PKEY_POOL,
            start: 2000,
            auto_assign: true,
        }],
        &[2000, 2001, 2002, 2003],
        None,
    )
    .await?;
    let mut fabrics = fixture.env.config.ib_fabrics.clone();
    fabrics
        .get_mut(DEFAULT_IB_FABRIC_NAME)
        .expect("default fabric")
        .pkeys = vec![Range {
        start: "2001".into(),
        end: "2004".into(),
        auto_assign: false,
    }];
    let fabric_definitions = crate::resource_pool::ib_fabric_pool_definitions(&fabrics);
    // The ordinary seed takes precedence over different fabric ranges when
    // registering for the first time. Growth adds the fabric ranges afterward.
    fixture
        .initialize_with_registration_definitions(
            PoolDefinitionSource::SeedConfiguration,
            &fabric_definitions,
        )
        .await?;
    let owner_id = IBPartitionId::new().to_string();
    let pool = &fixture.env.common_pools.infiniband.pkey_pools[DEFAULT_IB_FABRIC_NAME];
    let registry = &fixture.env.api.resource_pool_registry;
    let selected = registry
        .select(&mut fixture.env.api.db_reader(), pool)
        .await?
        .expect("configured PKey pool");
    let allocation = selected
        .prepare_allocation(
            &fixture.env.pool,
            OwnerType::IBPartition,
            &owner_id,
            PKEY_ALLOCATION_SLOT,
            None,
            &fixture.cancel,
        )
        .await?;
    let mut txn = fixture.env.pool.txn_begin().await?;
    allocation.allocate(&mut txn).await?;
    txn.commit().await?;
    let original = db::resource_pool::remote::latest_for_owner_slot(
        &fixture.env.pool,
        OwnerType::IBPartition,
        &owner_id,
        PKEY_ALLOCATION_SLOT,
    )
    .await?
    .expect("original PKey assignment");
    assert_eq!(original.state, AllocationState::Attached);
    let AllocationSource::Remote {
        result: Some(AllocationResult::Allocated(assignment)),
        ..
    } = &original.source
    else {
        panic!("original PKey must retain its provider assignment");
    };
    assert!(
        fixture
            .provider
            .local
            .is_provisioned(&assignment.allocation_id)
    );
    let binding = registry
        .get(PKEY_POOL)
        .expect("PKey binding")
        .binding
        .clone();
    let initial = registration::latest_accepted(&fixture.env.pool, &binding)
        .await?
        .expect("initial PKey registration");
    assert_eq!(
        initial.eligibility,
        carbide_resource_pool::value::ResourcePoolEligibility::try_from(
            fixture.definitions[PKEY_POOL].clone(),
        )?
        .entries
    );
    let snapshot = pool_database_snapshot(&fixture.env.pool).await?;

    // An ordinary same-name seed stays unchanged. Fabric ranges grow additively,
    // including overlap with already acknowledged ranges.
    fixture.definitions.insert(
        PKEY_POOL.into(),
        ResourcePoolDef {
            pool_type: ResourcePoolType::Integer,
            ranges: vec![Range {
                start: "3000".into(),
                end: "3002".into(),
                auto_assign: true,
            }],
            prefix: None,
            delegate_prefix_len: None,
        },
    );
    let logs = fixture
        .initialize_with_registration_definitions(
            PoolDefinitionSource::SeedConfiguration,
            &fabric_definitions,
        )
        .await?;
    assert!(logs.iter().any(|log| {
        log.metadata_name == "config_definition_drifted"
            && log.field("name") == Some(PKEY_POOL)
            && log.field("drift_kind") == Some("changed")
    }));
    assert_eq!(pool_database_snapshot(&fixture.env.pool).await?, snapshot);
    assert_eq!(
        registration::latest_accepted(&fixture.env.pool, &binding).await?,
        Some(initial.clone())
    );
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 1);

    // Startup already resolved its bindings. Fabric growth must not discover
    // and bind an unrelated pool added afterward.
    let unrelated = ResourcePool::<i64>::new("unrelated-growth".to_owned(), ValueType::Integer);
    let mut txn = fixture.env.pool.txn_begin().await?;
    db::resource_pool::populate(&unrelated, &mut txn, vec![1], true).await?;
    txn.commit().await?;
    let snapshot = pool_database_snapshot(&fixture.env.pool).await?;
    let monitor = &fixture.env.api.resource_pool_monitor;
    for _ in 0..2 {
        monitor
            .initialize_ib_pkey_pools(
                &fixture.env.api.resource_pool_registry,
                &fabrics,
                &fixture.cancel,
            )
            .await?;
    }
    let grown = registration::latest_accepted(&fixture.env.pool, &binding)
        .await?
        .expect("acknowledged configured PKey growth");
    assert_eq!(grown.eligibility_revision, "2");
    assert_eq!(grown.previous_revision, Some(initial.eligibility_revision));
    let delta = carbide_resource_pool::value::ResourcePoolEligibility::try_from(
        fabric_definitions[PKEY_POOL].clone(),
    )?;
    let mut expected = initial.eligibility;
    expected.extend(delta.entries);
    assert_eq!(grown.eligibility, expected);
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 2);
    assert_eq!(
        db::resource_pool::binding::load(&fixture.env.pool, unrelated.name()).await?,
        None
    );
    assert_eq!(pool_database_snapshot(&fixture.env.pool).await?, snapshot);
    assert!(
        fixture
            .provider
            .local
            .is_provisioned(&assignment.allocation_id)
    );
    assert_eq!(
        db::resource_pool::remote::load(&fixture.env.pool, original.allocation_id).await?,
        Some(original)
    );

    let pool = &fixture.env.common_pools.infiniband.pkey_pools[DEFAULT_IB_FABRIC_NAME];
    let selected = fixture
        .env
        .api
        .resource_pool_registry
        .select(&mut fixture.env.api.db_reader(), pool)
        .await?
        .expect("configured PKey pool");
    let allocation = selected
        .prepare_allocation(
            &fixture.env.pool,
            OwnerType::IBPartition,
            &IBPartitionId::new().to_string(),
            PKEY_ALLOCATION_SLOT,
            Some(2003),
            &fixture.cancel,
        )
        .await?;
    let mut txn = fixture.env.pool.txn_begin().await?;
    assert_eq!(allocation.allocate(&mut txn).await?, 2003);
    txn.commit().await?;
    fixture.stop().await
}

#[crate::sqlx_test]
async fn authoritative_startup_rejects_persisted_ip_address_pkey_pool_without_changes(
    db_pool: sqlx::PgPool,
) -> eyre::Result<()> {
    let env = create_test_env(db_pool.clone()).await;
    let pkey_name = model::resource_pool::common::ib_pkey_pool_name("default");
    remove_fixture_pool(&db_pool, &pkey_name).await?;
    let mut txn = db_pool.txn_begin().await?;
    let existing_pool = ResourcePool::new(pkey_name.clone(), ValueType::Ipv4);
    db::resource_pool::populate(
        &existing_pool,
        &mut txn,
        vec!["192.0.2.10".parse::<Ipv4Addr>()?],
        true,
    )
    .await?;
    txn.commit().await?;
    let original = pool_database_snapshot(&db_pool).await?;
    let mut config = pool_startup_config(&env);
    config.listen_only = false;
    config.pools = Some(HashMap::new());
    config.ib_config = Some(carbide_ib_fabric::config::IBFabricConfig {
        enabled: true,
        ..Default::default()
    });
    config.ib_fabrics.get_mut("default").unwrap().pkeys = vec![model::resource_pool::Range {
        start: "2000".to_owned(),
        end: "2001".to_owned(),
        auto_assign: true,
    }];
    let error = start_and_stop_runtime(&env, config)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains(&pkey_name), "{error}");
    assert!(
        error.contains("requires integer values, but its stored value domain is ip_address"),
        "{error}"
    );
    assert_eq!(pool_database_snapshot(&db_pool).await?, original);
    Ok(())
}

#[crate::sqlx_test]
async fn grow_preserves_alias_binding_and_binds_new_pool(
    db_pool: sqlx::PgPool,
) -> eyre::Result<()> {
    let env = create_test_env(db_pool.clone()).await;
    let mut txn = db_pool.txn_begin().await?;
    let binding = db::resource_pool::binding::bind_or_verify(
        &mut txn,
        &ResourcePoolSelection {
            pool_name: "alias-pool".to_owned(),
            value_domain: ResourcePoolValueDomain::Integer,
            backend_name: Some("local-alias".to_owned()),
            backend_kind: ResourcePoolBackendKind::Integrated,
            authority_id: INTEGRATED_AUTHORITY_ID.to_owned(),
            remote_pool: "alias-pool".to_owned(),
        },
    )
    .await?;
    txn.commit().await?;
    env.api
        .admin_grow_resource_pool(tonic::Request::new(rpc::forge::GrowResourcePoolRequest {
            text: r#"
[alias-pool]
type = "integer"
ranges = [{ start = "1", end = "3" }]
[new-pool]
type = "integer"
ranges = [{ start = "5", end = "7" }]
"#
            .to_owned(),
        }))
        .await?;
    let bindings = db::resource_pool::binding::all(&db_pool).await?;
    assert_eq!(
        bindings
            .iter()
            .find(|stored| stored.pool_name == "alias-pool"),
        Some(&binding)
    );
    let new_binding = bindings
        .iter()
        .find(|stored| stored.pool_name == "new-pool")
        .unwrap();
    assert_eq!(
        new_binding.backend_kind,
        ResourcePoolBackendKind::Integrated
    );
    assert_eq!(new_binding.backend_name, None);
    assert_eq!(new_binding.remote_pool, "new-pool");
    assert_eq!(
        db::resource_pool::stats(&db_pool, "alias-pool").await?.free,
        2
    );
    assert_eq!(
        db::resource_pool::stats(&db_pool, "new-pool").await?.free,
        2
    );
    Ok(())
}

#[crate::sqlx_test]
async fn grow_preserves_binding_when_adding_another_ip_family(
    db_pool: sqlx::PgPool,
) -> eyre::Result<()> {
    let env = create_test_env(db_pool.clone()).await;
    let grow = |pool_type, start, end| {
        tonic::Request::new(rpc::forge::GrowResourcePoolRequest {
            text: format!(
                r#"
[mixed-family-growth]
type = "{pool_type}"
ranges = [{{ start = "{start}", end = "{end}" }}]
"#
            ),
        })
    };
    env.api
        .admin_grow_resource_pool(grow("ipv4", "192.0.2.10", "192.0.2.11"))
        .await?;
    let original_binding = db::resource_pool::binding::all(&db_pool)
        .await?
        .into_iter()
        .find(|binding| binding.pool_name == "mixed-family-growth")
        .unwrap();
    assert_eq!(
        original_binding.value_domain,
        ResourcePoolValueDomain::IpAddress
    );
    let pool = ResourcePool::<IpAddr>::new("mixed-family-growth".to_owned(), ValueType::Ipv4);
    let mut txn = db_pool.txn_begin().await?;
    let ipv4 =
        db::resource_pool::allocate(&pool, &mut txn, OwnerType::Machine, "first-owner", None)
            .await?;
    txn.commit().await?;
    assert_eq!(ipv4, "192.0.2.10".parse::<IpAddr>()?);
    let original_allocation: serde_json::Value = sqlx::query_scalar(
        "SELECT to_jsonb(resource_pool) FROM resource_pool WHERE name = $1 AND value = $2",
    )
    .bind(pool.name())
    .bind(ipv4.to_string())
    .fetch_one(&db_pool)
    .await?;

    env.api
        .admin_grow_resource_pool(grow("ipv6", "2001:db8::10", "2001:db8::11"))
        .await?;
    assert_eq!(
        db::resource_pool::binding::all(&db_pool)
            .await?
            .into_iter()
            .find(|binding| binding.pool_name == "mixed-family-growth"),
        Some(original_binding),
    );
    let allocation: serde_json::Value = sqlx::query_scalar(
        "SELECT to_jsonb(resource_pool) FROM resource_pool WHERE name = $1 AND value = $2",
    )
    .bind(pool.name())
    .bind(ipv4.to_string())
    .fetch_one(&db_pool)
    .await?;
    assert_eq!(allocation, original_allocation);

    let mut txn = db_pool.txn_begin().await?;
    let ipv6 =
        db::resource_pool::allocate(&pool, &mut txn, OwnerType::Machine, "second-owner", None)
            .await?;
    txn.commit().await?;
    assert_eq!(ipv6, "2001:db8::10".parse::<IpAddr>()?);
    Ok(())
}

#[crate::sqlx_test]
async fn grow_rejects_invalid_batches_without_changing_bindings_or_inventory(
    db_pool: sqlx::PgPool,
) -> eyre::Result<()> {
    let env = create_test_env(db_pool.clone()).await;
    let original = pool_database_snapshot(&db_pool).await?;
    for (scenario, text, expected_code, expected_error) in [
        (
            "invalid second range rolls back inventory and binding",
            r#"
[invalid-growth]
type = "integer"
ranges = [{ start = "1", end = "3" }, { start = "not-an-integer", end = "7" }]
"#,
            tonic::Code::InvalidArgument,
            "invalid digit found in string",
        ),
        (
            "blank logical name is rejected before binding",
            r#"
[valid-growth]
type = "integer"
ranges = [{ start = "1", end = "3" }]
["   "]
type = "integer"
ranges = [{ start = "5", end = "7" }]
"#,
            tonic::Code::InvalidArgument,
            "resource pool name must not be empty",
        ),
        (
            "IPv6 loopback rejects an IPv4 delta before any batch writes",
            r#"
[valid-growth]
type = "integer"
ranges = [{ start = "1", end = "3" }]
[lo-ip-v6]
type = "ipv4"
ranges = [{ start = "192.0.2.10", end = "192.0.2.11" }]
"#,
            tonic::Code::InvalidArgument,
            "lo-ip-v6 requires an IPv6 address pool",
        ),
        (
            "growth cannot change an existing pool's value domain",
            r#"
[valid-growth]
type = "integer"
ranges = [{ start = "1", end = "3" }]
[vni]
type = "ipv4"
ranges = [{ start = "192.0.2.10", end = "192.0.2.11" }]
"#,
            tonic::Code::FailedPrecondition,
            "pool \"vni\" has stored value domain integer but configured value domain ip_address",
        ),
    ] {
        let error = env
            .api
            .admin_grow_resource_pool(tonic::Request::new(rpc::forge::GrowResourcePoolRequest {
                text: text.to_owned(),
            }))
            .await
            .unwrap_err();
        assert_eq!(error.code(), expected_code, "{scenario}");
        assert!(
            error.message().contains(expected_error),
            "{scenario}: {error}"
        );
        assert_eq!(
            pool_database_snapshot(&db_pool).await?,
            original,
            "{scenario}",
        );
    }
    Ok(())
}

#[crate::sqlx_test]
async fn grow_rejects_retained_remote_binding_without_inventory(
    db_pool: sqlx::PgPool,
) -> eyre::Result<()> {
    let env = create_test_env(db_pool.clone()).await;
    let mut txn = db_pool.txn_begin().await?;
    db::resource_pool::binding::bind_or_verify(
        &mut txn,
        &ResourcePoolSelection {
            pool_name: "remote-pool".to_owned(),
            value_domain: ResourcePoolValueDomain::Integer,
            backend_name: Some("remote".to_owned()),
            backend_kind: ResourcePoolBackendKind::Grpc,
            authority_id: "remote-authority".to_owned(),
            remote_pool: "remote-pool".to_owned(),
        },
    )
    .await?;
    txn.commit().await?;
    let original_bindings = db::resource_pool::binding::all(&db_pool).await?;
    let error = env
        .api
        .admin_grow_resource_pool(tonic::Request::new(rpc::forge::GrowResourcePoolRequest {
            text: r#"
[valid-growth]
type = "integer"
ranges = [{ start = "1", end = "3" }]
[remote-pool]
type = "integer"
ranges = [{ start = "5", end = "7" }]
"#
            .to_owned(),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("remote-pool"));
    assert!(
        error.message().contains("unsupported allocation authority"),
        "{error}"
    );
    assert_eq!(
        db::resource_pool::binding::all(&db_pool).await?,
        original_bindings
    );
    let new_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM resource_pool WHERE name IN ('valid-growth', 'remote-pool')",
    )
    .fetch_one(&db_pool)
    .await?;
    assert_eq!(new_rows, 0);
    Ok(())
}

/// `PoolDatabaseSnapshot` compares stored pool values, definitions, and bindings
/// before and after an API operation.
#[derive(Debug, PartialEq)]
pub(super) struct PoolDatabaseSnapshot {
    inventory: Vec<serde_json::Value>,
    definitions: Vec<serde_json::Value>,
    bindings: Vec<ResourcePoolBinding>,
}

fn pool_startup_config(env: &TestEnv) -> CarbideConfig {
    let mut config = (*env.api.runtime_config).clone();
    config.listen = SocketAddr::from(([127, 0, 0, 1], 0));
    config.listen_mode = ListenMode::PlaintextHttp2;
    config.tls = None;
    config.dpf.enabled = false;
    config.rms.api_url = None;
    config.component_manager = None;
    config.ssh_console_url = None;
    config.ewethers_config = None;
    config.enable_admin_ui = true;
    config.auth = Some(AuthConfig {
        permissive_mode: false,
        allow_machineatron_scout_stream: false,
        casbin_policy_file: None,
        cli_certs: None,
        trust: Some(carbide_authn::config::TrustConfig {
            spiffe_trust_domain: "resource-pool.test".to_owned(),
            spiffe_service_base_paths: vec!["/services".to_owned()],
            spiffe_machine_base_path: "/machines".to_owned(),
            additional_issuer_cns: Vec::new(),
        }),
    });
    config
}

async fn start_and_stop_runtime(env: &TestEnv, config: CarbideConfig) -> eyre::Result<SocketAddr> {
    start_and_stop_runtime_with_initial_objects(env, config, None).await
}

/// Start the runtime with its independently loaded initial objects and join its tasks on shutdown.
async fn start_and_stop_runtime_with_initial_objects(
    env: &TestEnv,
    config: CarbideConfig,
    initial_objects: Option<InitialObjectsConfig>,
) -> eyre::Result<SocketAddr> {
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let mut join_set = tokio::task::JoinSet::new();
    let started = Box::pin(crate::start_runtime(crate::bootstrap::RuntimeInputs {
        carbide_config: Arc::new(config),
        initial_objects,
        meter: env.test_meter.meter(),
        instrumentation: env.api.instrumentation.clone(),
        per_object_metrics: None,
        join_set: &mut join_set,
        runtime_prelude: crate::bootstrap::RuntimePrelude {
            dynamic_settings: env.api.dynamic_settings.clone(),
        },
        credential_manager: env.api.credential_manager.clone(),
        certificate_provider: env.api.certificate_provider.clone(),
        db_pool: env.pool.clone(),
        work_lock_manager_handle: env.api.work_lock_manager_handle.clone(),
        secrets_context: None,
        admin_ui_routes_builder: Box::new(|_, _| {
            Ok(tower_http::normalize_path::NormalizePath::trim_trailing_slash(axum::Router::new()))
        }),
        cancel_token: cancel_token.clone(),
    }))
    .await;
    cancel_token.cancel();
    join_set.join_all().await;
    started
}

/// Remove a fixture's native seed so startup can register a fresh pool of the same name.
async fn remove_fixture_pool(db_pool: &sqlx::PgPool, name: &str) -> eyre::Result<()> {
    let mut txn = db_pool.txn_begin().await?;
    sqlx::query("DELETE FROM resource_pool WHERE name = $1")
        .bind(name)
        .execute(&mut *txn)
        .await?;
    sqlx::query("DELETE FROM resource_pool_def WHERE name = $1")
        .bind(name)
        .execute(&mut *txn)
        .await?;
    sqlx::query("DELETE FROM resource_pool_binding WHERE pool_name = $1")
        .bind(name)
        .execute(&mut *txn)
        .await?;
    txn.commit().await?;
    Ok(())
}

/// Reload the pool tables in a stable order so tests can detect unexpected writes.
pub(super) async fn pool_database_snapshot(
    db_pool: &sqlx::PgPool,
) -> eyre::Result<PoolDatabaseSnapshot> {
    Ok(PoolDatabaseSnapshot {
        inventory: sqlx::query_scalar(
            "SELECT to_jsonb(resource_pool) FROM resource_pool ORDER BY name, value",
        )
        .fetch_all(db_pool)
        .await?,
        definitions: sqlx::query_scalar(
            "SELECT to_jsonb(resource_pool_def) FROM resource_pool_def ORDER BY name",
        )
        .fetch_all(db_pool)
        .await?,
        bindings: db::resource_pool::binding::all(db_pool).await?,
    })
}
