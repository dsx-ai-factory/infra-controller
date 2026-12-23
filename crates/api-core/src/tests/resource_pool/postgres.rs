// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::io::Write as _;
use std::net::Ipv6Addr;
use std::sync::Arc;
use std::time::Duration;

use carbide_resource_pool::{PoolDefinitionSource, ResourcePoolRegistry};
use carbide_resource_pool_api::v1::operation_status::State;
use carbide_resource_pool_api::v1::{Eligibility, Empty, OperationStatus};
use db::resource_pool::{binding, registration, remote};
use db::{ConditionalWrite, TransactionVending as _};
use eyre::OptionExt;
use model::resource_pool::allocation::AllocationState;
use model::resource_pool::{
    OwnerType, Range, ResourcePool, ResourcePoolBackendKind, ResourcePoolDef, ResourcePoolType,
    ValueType,
};
use prost::Message as _;
use rpc::forge;
use rpc::forge::forge_server::Forge as _;
use sqlx::postgres::PgConnectOptions;
use sqlx::testing::{TestArgs, TestSupport};
use sqlx::{ConnectOptions as _, Connection as _, PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
use tonic::{Code, Request};
use url::Url;
use uuid::Uuid;

use super::{pool_database_snapshot, pool_startup_config, start_and_stop_runtime};
use crate::cfg::file::CarbideConfig;
use crate::cfg::resource_pool::{ResourcePoolBackendConfig, initialize_postgres};
use crate::cfg::{postgres_connect_options, postgres_url_option_supported};
use crate::resource_pool::{ResourcePoolMonitor, configured_providers};
use crate::test_support::builder::TestApiBuilder;
use crate::tests::common::api_fixtures::{TestEnv, create_test_env};

const POOL: &str = "postgres-startup-integers";
const PROVIDER_POOL: &str = "provider-integers";
const AUTHORITY: &str = "postgres-startup";
const BACKEND: &str = "provider-database";

/// Preserve resolved credentials and original query settings while selecting the test database.
fn provider_database_url(database_url: &str, options: &PgConnectOptions) -> eyre::Result<Url> {
    let original =
        Url::parse(database_url).map_err(|_| eyre::eyre!("invalid test database URL"))?;
    let mut connect_options = options.clone();
    // PGHOST may supply a socket directory without setting SQLx's socket field.
    // SQLx 0.9 also omits URL brackets when serializing a bare IPv6 host.
    if connect_options.get_socket().is_none() {
        if connect_options.get_host().starts_with('/') {
            let socket = connect_options.get_host().to_owned();
            connect_options = connect_options.socket(socket);
        } else if let Ok(address) = connect_options.get_host().parse::<Ipv6Addr>() {
            connect_options = connect_options.host(&format!("[{address}]"));
        }
    }
    let mut url = connect_options.to_url_lossy();
    // SQLx renders TLS paths as "file: <path>" and omits startup options.
    // Keep supported query settings and environment fallbacks, plus the password
    // SQLx already resolved before test_context changed the database name.
    url.set_query(None);
    url.query_pairs_mut().extend_pairs(
        original
            .query_pairs()
            .filter(|(key, _)| postgres_url_option_supported(key)),
    );
    url.query_pairs_mut().append_pair(
        "dbname",
        options
            .get_database()
            .ok_or_eyre("test database name is missing")?,
    );
    Ok(url)
}

/// Credential conversion preserves IPv6, TLS paths, passwords, and startup options.
#[test]
fn provider_database_url_preserves_connection_settings() {
    let database_url = concat!(
        "postgres://fixture:fixture%40password%25@localhost/master?",
        "hostaddr=2001:db8::1&dbname=master-query&sslmode=verify-full&",
        "sslrootcert=/tmp/test-ca.pem&sslcert=/tmp/client%20cert.pem&",
        "sslkey=/tmp/client%20key.pem&options=-c%20statement_timeout%3D5000&",
        "options%5Bsearch_path%5D=public&connect_timeout=7",
    );
    let options = database_url
        .parse::<PgConnectOptions>()
        .expect("parse fixture connection settings")
        .database("provider");
    assert_eq!(options.get_host(), "2001:db8::1");
    let url = provider_database_url(database_url, &options).expect("serialize fixture credentials");
    assert!(!url.query_pairs().any(|(key, _)| key == "connect_timeout"));
    assert_eq!(url.password(), Some("fixture%40password%25"));
    let restored = postgres_connect_options(url.as_str()).expect("parse fixture credential URL");
    assert_eq!(restored.get_host(), options.get_host());
    assert_eq!(restored.get_database(), Some("provider"));
    assert!(matches!(
        restored.get_ssl_mode(),
        sqlx::postgres::PgSslMode::VerifyFull
    ));
    assert_eq!(restored.get_options(), options.get_options());
}

/// Production startup rejects invalid first declarations without retaining them.
/// Corrected configuration and restart use the independent database through the
/// shared allocation, inspection, and cleanup paths.
#[crate::sqlx_test]
async fn postgres_startup_and_recovery_use_the_shared_lifecycle(
    database: PgPool,
) -> eyre::Result<()> {
    let provider_database = tokio::time::timeout(
        Duration::from_secs(30),
        sqlx::Postgres::test_context(&TestArgs::new(concat!(
            module_path!(),
            "::postgres_startup_and_recovery_use_the_shared_lifecycle::provider"
        ))),
    )
    .await??;
    let proof = tokio::time::timeout(Duration::from_secs(90), async {
        let mut inventory = tempfile::NamedTempFile::new()?;
        let valid_inventory = format!(
            "authority_id = '{AUTHORITY}'\n[pools.{PROVIDER_POOL}]\ntype = 'integer'\n\
             ranges = [{{ start = '6999', end = '7002' }}]\n"
        );
        // Validate the complete inventory before migrating or saving its first
        // valid pool. A later malformed declaration must leave the database empty.
        write!(
            inventory,
            "{valid_inventory}\n[pools.z-invalid]\ntype = 'integer'\n\
            ranges = [{{ start = '8000', end = 'invalid' }}]\n"
        )?;
        let error = initialize_postgres(provider_database.connect_opts.clone(), inventory.path())
            .await
            .err()
            .ok_or_eyre("invalid inventory initialized the provider")?;
        eyre::ensure!(
            format!("{error:#}").contains("invalid resource pool integer"),
            "{error:#}"
        );
        let mut inspector = PgConnection::connect_with(&provider_database.connect_opts).await?;
        let provider_tables = "SELECT count(*) FROM pg_tables
            WHERE schemaname = 'public' AND tablename LIKE 'provider_%'";
        let tables: i64 = sqlx::query_scalar(provider_tables)
            .fetch_one(&mut inspector)
            .await?;
        eyre::ensure!(tables == 0, "invalid inventory applied the provider schema");
        let mut credentials = tempfile::NamedTempFile::new()?;
        let database_url = std::env::var("DATABASE_URL")
            .map_err(|_| eyre::eyre!("DATABASE_URL is unavailable"))?;
        let url = provider_database_url(&database_url, &provider_database.connect_opts)?;
        write!(credentials, "{url}")?;

        let env = create_test_env(database.clone()).await;
        let mut config = pool_startup_config(&env);
        config.resource_pool_backends.insert(
            BACKEND.to_owned(),
            ResourcePoolBackendConfig::Postgres {
                authority_id: AUTHORITY.to_owned(),
                database_url_file: credentials.path().to_owned(),
            },
        );
        // An unused declaration must not turn absent mounted credentials into
        // a startup failure while the selected provider remains usable.
        config.resource_pool_backends.insert(
            "unused-provider".to_owned(),
            ResourcePoolBackendConfig::Postgres {
                authority_id: "unused-authority".to_owned(),
                database_url_file: credentials.path().with_extension("absent"),
            },
        );
        config.pools = Some(HashMap::from([(
            POOL.to_owned(),
            ResourcePoolDef {
                pool_type: ResourcePoolType::Integer,
                ranges: vec![Range {
                    start: "7000".to_owned(),
                    end: "7001".to_owned(),
                    auto_assign: true,
                }],
                prefix: None,
                delegate_prefix_len: None,
            }
            .into(),
        )]));
        let selection = config
            .pools
            .as_mut()
            .ok_or_eyre("configured pools")?
            .get_mut(POOL)
            .ok_or_eyre("test pool")?;
        selection.backend = Some(BACKEND.to_owned());
        selection.remote_pool = Some(PROVIDER_POOL.to_owned());

        // These errors precede Define, so correcting either declaration must
        // remain possible without deleting a binding or saved seed by hand.
        let before = pool_database_snapshot(&database).await?;
        let registrations_before: i64 =
            sqlx::query_scalar("SELECT count(*) FROM resource_pool_registration")
                .fetch_one(&database)
                .await?;
        // Runtime credentials connect to the existing database, but startup
        // must not apply the provider schema or retain an unusable Core binding.
        let error = start_and_stop_runtime(&env, config.clone())
            .await
            .err()
            .ok_or_eyre("uninitialized provider became ready")?;
        eyre::ensure!(
            format!("{error:#}").contains("resource pool RPC returned Internal"),
            "{error:#}"
        );
        let tables: i64 = sqlx::query_scalar(provider_tables)
            .fetch_one(&mut inspector)
            .await?;
        eyre::ensure!(tables == 0, "runtime startup applied the provider schema");
        eyre::ensure!(
            pool_database_snapshot(&database).await? == before,
            "uninitialized provider startup retained pool state"
        );
        let registrations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM resource_pool_registration")
                .fetch_one(&database)
                .await?;
        eyre::ensure!(
            registrations == registrations_before,
            "uninitialized provider startup saved a registration"
        );
        std::fs::write(inventory.path(), valid_inventory)?;
        initialize_postgres(provider_database.connect_opts.clone(), inventory.path()).await?;

        for (scenario, bad_range, expected) in [
            (
                "invalid range endpoint",
                true,
                "invalid resource pool integer",
            ),
            (
                "unknown provider pool",
                false,
                "resource pool RPC returned NotFound",
            ),
        ] {
            let mut invalid = config.clone();
            let declaration = invalid
                .pools
                .as_mut()
                .ok_or_eyre("configured pools")?
                .get_mut(POOL)
                .ok_or_eyre("test pool")?;
            if bad_range {
                declaration.definition.ranges[0].end = "invalid".to_owned();
            } else {
                declaration.remote_pool = Some("unknown-provider-pool".to_owned());
            }
            let error = start_and_stop_runtime(&env, invalid)
                .await
                .err()
                .ok_or_eyre("invalid declaration reached startup")?;
            eyre::ensure!(
                format!("{error:#}").contains(expected),
                "{scenario}: {error:#}"
            );
            eyre::ensure!(
                pool_database_snapshot(&database).await? == before,
                "{scenario} retained pool state"
            );
            let registrations: i64 =
                sqlx::query_scalar("SELECT count(*) FROM resource_pool_registration")
                    .fetch_one(&database)
                    .await?;
            eyre::ensure!(
                registrations == registrations_before,
                "{scenario} saved a registration"
            );
        }
        eyre::ensure!(
            start_and_stop_runtime(&env, config.clone()).await?.port() != 0,
            "production startup did not bind its listener"
        );

        let saved_binding = binding::load(&database, POOL)
            .await?
            .ok_or_eyre("startup binding")?;
        eyre::ensure!(saved_binding.backend_kind == ResourcePoolBackendKind::Postgres);
        eyre::ensure!(
            saved_binding.authority_id == AUTHORITY && saved_binding.remote_pool == PROVIDER_POOL
        );
        let accepted = registration::latest(&database, saved_binding.binding_id)
            .await?
            .ok_or_eyre("startup registration")?;
        eyre::ensure!(accepted.accepted);
        let native_rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM resource_pool WHERE name = $1")
                .bind(POOL)
                .fetch_one(&database)
                .await?;
        eyre::ensure!(
            native_rows == 0,
            "provider selection populated native inventory"
        );

        // Without its configured selection, the saved pool needs its retained
        // backend alias. An absent listen-only pool with the same authority must
        // not replace those working credentials with a missing file.
        let mut listen_only = config.clone();
        listen_only.listen_only = true;
        let pools = listen_only.pools.as_mut().ok_or_eyre("configured pools")?;
        let mut absent = pools.remove(POOL).ok_or_eyre("saved pool selection")?;
        absent.backend = Some("unused-provider".to_owned());
        pools.insert("absent-provider-pool".to_owned(), absent);
        let absent_credentials = credentials.path().with_extension("absent");
        eyre::ensure!(
            !absent_credentials.try_exists()?,
            "unused provider credential fixture unexpectedly exists"
        );
        listen_only.resource_pool_backends.insert(
            "unused-provider".to_owned(),
            ResourcePoolBackendConfig::Postgres {
                authority_id: AUTHORITY.to_owned(),
                database_url_file: absent_credentials,
            },
        );
        eyre::ensure!(
            start_and_stop_runtime(&env, listen_only).await?.port() != 0,
            "listen-only restart did not bind its listener"
        );
        eyre::ensure!(
            binding::load(&database, "absent-provider-pool")
                .await?
                .is_none()
        );
        eyre::ensure!(
            db::resource_pool::stored_def(&database, "absent-provider-pool")
                .await?
                .is_none()
        );
        eyre::ensure!(binding::load(&database, POOL).await? == Some(saved_binding.clone()));
        eyre::ensure!(
            registration::latest(&database, saved_binding.binding_id).await?
                == Some(accepted.clone())
        );

        let operations = async {
            let definition: Vec<u8> = sqlx::query_scalar("SELECT request FROM provider_definition")
                .fetch_one(&mut inspector)
                .await?;
            eyre::ensure!(
                definition == accepted.request,
                "startup did not submit its saved definition"
            );
            let inventory: Vec<Vec<u8>> = sqlx::query_scalar("SELECT inventory FROM provider_pool")
                .fetch_one(&mut inspector)
                .await?;
            eyre::ensure!(inventory.len() == 1);
            let inventory = Eligibility::decode(inventory[0].as_slice())?;
            let expected_inventory =
                carbide_resource_pool::value::ResourcePoolEligibility::try_from(ResourcePoolDef {
                    pool_type: ResourcePoolType::Integer,
                    ranges: vec![Range {
                        start: "6999".to_owned(),
                        end: "7002".to_owned(),
                        auto_assign: true,
                    }],
                    prefix: None,
                    delegate_prefix_len: None,
                })?;
            eyre::ensure!(
                inventory == expected_inventory.entries[0],
                "startup changed provider inventory"
            );
            let pool = ResourcePool::<i64>::new(POOL.to_owned(), ValueType::Integer);
            let owner = Uuid::new_v4().to_string();
            let cancel = CancellationToken::new();
            let (request_id, provider_allocation_id) = {
                let registry = retained_registry(&env, &config, &cancel).await?;
                let api = TestApiBuilder::new(
                    database.clone(),
                    env.common_pools.clone(),
                    env.api.work_lock_manager_handle.clone(),
                )
                .with_resource_pool_registry(registry.clone())
                .with_runtime_config(Arc::new(config.clone()))
                .with_instrumentation(env.api.instrumentation.clone())
                .build();
                let inspected = api
                    .admin_inspect_resource_pools(Request::new(
                        forge::InspectResourcePoolsRequest {},
                    ))
                    .await?
                    .into_inner()
                    .pools
                    .into_iter()
                    .find(|pool| pool.name == POOL)
                    .ok_or_eyre("postgres pool inspection")?;
                eyre::ensure!(inspected.backend_kind() == forge::ResourcePoolBackendKind::Postgres);
                eyre::ensure!(
                    inspected.stats_status() == forge::ResourcePoolStatsStatus::Unknown
                        && inspected.stats.is_none()
                        && inspected.observed_at.is_none()
                );
                eyre::ensure!(
                    inspected.provider_pool_id.as_deref() == Some(PROVIDER_POOL)
                        && inspected.accepted_revision.as_deref() == Some("1")
                );
                let listing = api
                    .admin_list_resource_pools(Request::new(forge::ListResourcePoolsRequest {
                        auto_assignable: None,
                    }))
                    .await
                    .err()
                    .ok_or_eyre("legacy listing accepted unknown provider capacity")?;
                eyre::ensure!(listing.code() == Code::FailedPrecondition);

                // The real sampler must preserve unknown capacity as well;
                // its first poll runs immediately without a minute-long wait.
                let metrics = carbide_instrument::testing::MetricsCapture::owned();
                let stats_cancel = CancellationToken::new();
                let mut tasks = tokio::task::JoinSet::new();
                let stats = crate::resource_pool::metrics::start_pool_stats(
                    api.resource_pool_monitor.clone(),
                    &env.common_pools,
                    &mut tasks,
                    stats_cancel.clone(),
                    metrics.instrumentation().clone(),
                )?;
                let sampled = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let observation =
                            stats.lock().expect("pool samples").get(POOL).map(|sample| {
                                let mut has_counts = false;
                                sample.last_success.if_available(|_, _| has_counts = true);
                                (sample.latest_status, has_counts)
                            });
                        if let Some((forge::ResourcePoolStatsStatus::Unknown, has_counts)) =
                            observation
                        {
                            eyre::ensure!(
                                !has_counts,
                                "sampler published fabricated provider counts"
                            );
                            return Ok::<_, eyre::Report>(());
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await;
                stats_cancel.cancel();
                while let Some(joined) = tasks.join_next().await {
                    joined?;
                }
                sampled??;
                for failure in ["unknown", "unavailable"] {
                    eyre::ensure!(
                        metrics.counter_delta(
                            "carbide_resourcepool_stats_poll_failures_total",
                            &[("backend", "postgres"), ("failure", failure)],
                        ) == 0.0,
                        "healthy provider statistics counted as {failure}"
                    );
                }
                // A monitor without the retained provider client must still
                // count the unavailable observation in the same destination.
                crate::resource_pool::metrics::poll_resource_pool_stats(
                    database.clone(),
                    metrics.instrumentation(),
                )
                .await?;
                eyre::ensure!(
                    metrics.counter_delta(
                        "carbide_resourcepool_stats_poll_failures_total",
                        &[("backend", "postgres"), ("failure", "unavailable")],
                    ) > 0.0,
                    "unavailable provider statistics were suppressed"
                );

                let selected = registry
                    .select(&mut env.api.db_reader(), &pool)
                    .await?
                    .ok_or_eyre("selected provider pool")?;
                let allocation = selected
                    .prepare_allocation(&database, OwnerType::Vpc, &owner, "vni", None, &cancel)
                    .await?;
                let pending =
                    remote::latest_for_owner_slot(&database, OwnerType::Vpc, &owner, "vni")
                        .await?
                        .ok_or_eyre("pending allocation")?;
                eyre::ensure!(pending.state == AllocationState::Pending);
                let mut txn = database.txn_begin().await?;
                eyre::ensure!(
                    allocation.allocate(&mut txn).await? == 7000,
                    "shared allocation did not use provider inventory"
                );
                txn.rollback().await?;
                eyre::ensure!(
                    remote::load(&database, pending.allocation_id).await? == Some(pending.clone()),
                    "rolled-back attachment changed the saved request"
                );
                let operations_before: Vec<Vec<u8>> = sqlx::query_scalar(
                    "SELECT result FROM provider_operation ORDER BY request_key",
                )
                .fetch_all(&mut inspector)
                .await?;
                eyre::ensure!(operations_before.len() == 1);
                let mut txn = database.txn_begin().await?;
                eyre::ensure!(allocation.allocate(&mut txn).await? == 7000);
                txn.commit().await?;
                let attached =
                    remote::latest_for_owner_slot(&database, OwnerType::Vpc, &owner, "vni")
                        .await?
                        .ok_or_eyre("attached allocation")?;
                eyre::ensure!(attached.state == AllocationState::Attached);
                eyre::ensure!(
                    attached.allocation_id == pending.allocation_id
                        && attached.source == pending.source
                );
                let operations_after: Vec<Vec<u8>> = sqlx::query_scalar(
                    "SELECT result FROM provider_operation ORDER BY request_key",
                )
                .fetch_all(&mut inspector)
                .await?;
                eyre::ensure!(
                    operations_after == operations_before,
                    "reattachment created another provider operation"
                );

                let Some(State::Allocated(provider_allocation)) =
                    OperationStatus::decode(operations_after[0].as_slice())?.state
                else {
                    eyre::bail!("provider did not save the first allocation");
                };

                // Grow through Forge, reconstruct the provider registry, then
                // allocate a newly eligible value without disturbing this grant.
                api.admin_grow_resource_pool(Request::new(forge::GrowResourcePoolRequest {
                    text: format!(
                        "[{POOL}]\ntype='integer'\nranges=[{{start='7001',end='7002'}},{{start='7001',end='7002'}}]\n"
                    ),
                }))
                .await?;
                drop(api);
                drop(allocation);
                drop(registry);
                let grown_registry = retained_registry(&env, &config, &cancel).await?;
                let grown = grown_registry
                    .select(&mut env.api.db_reader(), &pool)
                    .await?
                    .ok_or_eyre("grown provider pool after restart")?;
                let extra_owner = Uuid::new_v4().to_string();
                let extra = grown
                    .prepare_allocation(
                        &database,
                        OwnerType::Vpc,
                        &extra_owner,
                        "vni",
                        None,
                        &cancel,
                    )
                    .await?;
                let extra_row =
                    remote::latest_for_owner_slot(&database, OwnerType::Vpc, &extra_owner, "vni")
                        .await?
                        .ok_or_eyre("allocation from grown eligibility")?;
                let mut txn = database.txn_begin().await?;
                eyre::ensure!(extra.allocate(&mut txn).await? == 7001);
                txn.rollback().await?;
                eyre::ensure!(
                    remote::load(&database, attached.allocation_id).await?
                        == Some(attached.clone())
                );
                let reservations: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM provider_reservation")
                        .fetch_one(&mut inspector)
                        .await?;
                eyre::ensure!(reservations == 2, "growth lost the earlier reservation");
                // Discard the extra entity attempt, retaining the first grant for
                // the restart/release proof below.
                extra.cancel(&database).await?;
                grown_registry
                    .get(POOL)
                    .ok_or_eyre("grown pool")?
                    .backend
                    .remote()
                    .ok_or_eyre("grown coordinator")?
                    .reconcile(extra_row.allocation_id, &cancel)
                    .await?;

                let mut txn = database.txn_begin().await?;
                let owned = grown_registry
                    .find_owned(&pool, &mut txn, OwnerType::Vpc, &owner, "vni")
                    .await?
                    .ok_or_eyre("shared ownership lookup")?;
                eyre::ensure!(
                    matches!(
                        owned.release(&env.api.instrumentation, &mut txn).await?,
                        ConditionalWrite::Applied(())
                    ),
                    "shared release did not save its intent"
                );
                txn.commit().await?;
                let pending = remote::load(&database, attached.allocation_id)
                    .await?
                    .ok_or_eyre("saved release intent")?;
                eyre::ensure!(pending.state == AllocationState::ReleaseRequested);
                let reservations: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM provider_reservation")
                        .fetch_one(&mut inspector)
                        .await?;
                eyre::ensure!(
                    reservations == 1,
                    "core release intent freed the provider before recovery"
                );
                (attached.allocation_id, provider_allocation.allocation_id)
            };

            // The first registry and provider connection pool are gone. Rebuild
            // from retained bindings without a configured pool selection, then
            // drive the existing coordinator once instead of waiting for its timer.
            let restarted = retained_registry(&env, &config, &cancel).await?;
            let coordinator = restarted
                .get(POOL)
                .ok_or_eyre("retained pool")?
                .backend
                .remote()
                .ok_or_eyre("shared provider coordinator")?;
            coordinator.reconcile(request_id, &cancel).await?;
            let released = remote::load(&database, request_id)
                .await?
                .ok_or_eyre("recovered release")?;
            eyre::ensure!(released.state == AllocationState::Released);
            let reservations: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_reservation")
                .fetch_one(&mut inspector)
                .await?;
            let result: Vec<u8> = sqlx::query_scalar(
                "SELECT result FROM provider_operation WHERE allocation_id = $1",
            ).bind(provider_allocation_id).fetch_one(&mut inspector).await?;
            eyre::ensure!(reservations == 0);
            eyre::ensure!(
                OperationStatus::decode(result.as_slice())?.state
                    == Some(State::Released(Empty {}))
            );
            eyre::ensure!(
                binding::load(&database, POOL).await? == Some(saved_binding),
                "recovery changed the saved binding"
            );
            let grown = registration::latest(&database, accepted.binding_id)
                .await?
                .ok_or_eyre("accepted growth after restart")?;
            let grown_request = carbide_resource_pool_api::v1::DefineRequest::decode(grown.request.as_slice())?;
            let original_request = carbide_resource_pool_api::v1::DefineRequest::decode(accepted.request.as_slice())?;
            eyre::ensure!(
                grown_request.eligibility.len() == 2
                    && grown_request.eligibility.starts_with(&original_request.eligibility),
                "growth changed order or retained duplicate entries"
            );
            eyre::ensure!(
                grown.accepted && grown.revision == 2,
                "recovery lost the accepted growth revision"
            );
            Ok::<_, eyre::Report>(())
        }
        .await;
        let closed = inspector.close().await;
        operations?;
        closed?;
        Ok::<_, eyre::Report>(())
    })
    .await;
    // Monitor destruction drops its provider pool. Observe session closure
    // before removing the database, including when the proof returned an error.
    let disconnected = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let sessions: i64 =
                sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname = $1")
                    .bind(&provider_database.db_name)
                    .fetch_one(&database)
                    .await?;
            if sessions == 0 {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    let cleanup = tokio::time::timeout(
        Duration::from_secs(30),
        sqlx::Postgres::cleanup_test(&provider_database.db_name),
    )
    .await;
    proof??;
    disconnected??;
    cleanup??;
    Ok(())
}

async fn retained_registry(
    env: &TestEnv,
    config: &CarbideConfig,
    cancel: &CancellationToken,
) -> eyre::Result<ResourcePoolRegistry> {
    let configured = HashMap::new();
    let bindings = binding::all(&env.pool).await?;
    let mut monitor = ResourcePoolMonitor::prepare(
        env.pool.clone(),
        &config.resource_pool_backends,
        &configured,
        PoolDefinitionSource::ListenOnly,
        &bindings,
        configured_providers(&config.resource_pool_backends)?,
    )
    .await?;
    let mut txn = env.pool.txn_begin().await?;
    let registry = monitor
        .resolve_registry(
            PoolDefinitionSource::ListenOnly,
            &mut txn,
            &configured,
            &env.api.work_lock_manager_handle,
            &env.api.instrumentation,
        )
        .await?;
    txn.commit().await?;
    monitor
        .register_pools(
            &registry,
            PoolDefinitionSource::ListenOnly,
            &HashMap::new(),
            cancel,
        )
        .await?;
    Ok(registry)
}
