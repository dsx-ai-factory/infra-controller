// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Provider and API fixtures for resource-pool startup and consumer tests.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use carbide_instrument::testing::{CapturedLog, capture_logs_async};
use carbide_resource_pool::PoolDefinitionSource;
use carbide_resource_pool::remote::RemoteResourcePool;
use carbide_resource_pool_api::testing::LocalProvider;
use carbide_resource_pool_api::v1;
use carbide_resource_pool_api::v1::resource_pool_server::{ResourcePool, ResourcePoolServer};
use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::vpc::VpcId;
use db::TransactionVending as _;
use model::resource_pool::allocation::{AllocationState, ResourcePoolAllocation};
use model::resource_pool::{
    OwnerType, Range, ResourcePoolBackendKind, ResourcePoolDef, ResourcePoolSelection,
    ResourcePoolType, ResourcePoolValueDomain,
};
use model::vpc::VpcDpuLoopback;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::net::TcpListener;
use tokio::sync::{Barrier, Notify};
use tokio::task::JoinSet;
use tokio_stream::wrappers::TcpListenerStream;
use tokio_util::sync::CancellationToken;
use tonic::transport::Server;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::cfg::resource_pool::ResourcePoolBackendConfig;
use crate::resource_pool::{ResourcePoolMonitor, configured_providers};
use crate::test_support::builder::TestApiBuilder;
use crate::tests::common::api_fixtures::{
    TestEnv, TestEnvOverrides, create_test_env_with_overrides,
};

/// `REMOTE_POOL` allocates automatically from the test provider.
pub(in crate::tests) const REMOTE_POOL: &str = "test-remote-integer";
/// `SECOND_REMOTE_POOL` shares the provider but requires a requested value.
pub(in crate::tests) const SECOND_REMOTE_POOL: &str = "test-remote-manual";

const AUTHORITY: &str = "test-fabric";
const PROVIDER_POOL: &str = "test-integers";

/// Run deliberate resource pool SQL stalls one at a time across these fixtures.
pub(in crate::tests) static RESOURCE_POOL_SQL_STALL_GATE: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

/// Wait before opening the harness pool so queued tests leave its connections
/// available for fixture setup. TestEnv opens a separate pool for API queries.
pub(in crate::tests) async fn with_sql_stall_pool<Fut: Future<Output = eyre::Result<()>>>(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
    run: impl FnOnce(PgPool) -> Fut,
) -> eyre::Result<()> {
    let _gate = RESOURCE_POOL_SQL_STALL_GATE.lock().await;
    let database = pool_options.connect_lazy_with(options);
    let result = Box::pin(run(database.clone())).await;
    match tokio::time::timeout(Duration::from_secs(10), database.close()).await {
        Ok(()) => result,
        Err(timeout) => Err(match result {
            Err(error) => error.wrap_err("the test database also timed out during cleanup"),
            Ok(()) => timeout.into(),
        }),
    }
}

/// `RemotePool` binds one logical pool to the provider. Integer fixtures seed
/// `start` and `start + 1`; the IPv4 fixture seeds three consecutive addresses.
/// All values use the configured automatic or manual partition.
pub(in crate::tests) struct RemotePool {
    pub(in crate::tests) name: &'static str,
    pub(in crate::tests) start: i64,
    pub(in crate::tests) auto_assign: bool,
}

/// `RemotePoolFixture` runs a local gRPC provider alongside the test API.
/// `start` prepares independent integer pools. `initialize` binds and registers
/// them while leaving the mandatory Integrated pools in place. Consumer tests
/// use `start_with` to select the pools they exercise.
/// Build a test controller from the rebuilt API when exercising a remote pool.
/// Controllers created with the original test environment still use its registry.
pub(in crate::tests) struct RemotePoolFixture {
    pub(in crate::tests) env: TestEnv,
    pub(in crate::tests) provider: ObservedProvider,
    pub(in crate::tests) selections: HashMap<String, ResourcePoolSelection>,
    pub(in crate::tests) definitions: HashMap<String, ResourcePoolDef>,
    pub(in crate::tests) cancel: CancellationToken,
    server: JoinSet<Result<(), tonic::transport::Error>>,
}

impl RemotePoolFixture {
    /// `start` prepares the provider without submitting definitions, so a test
    /// can interrupt registration during the first startup attempt.
    pub(in crate::tests) async fn start(database: PgPool) -> eyre::Result<Self> {
        Self::start_with(
            database,
            &[
                RemotePool {
                    name: REMOTE_POOL,
                    start: 20_001,
                    auto_assign: true,
                },
                RemotePool {
                    name: SECOND_REMOTE_POOL,
                    start: 50_001,
                    auto_assign: false,
                },
            ],
            None,
        )
        .await
    }

    /// `start_with` binds `pools` to one provider pool, which returns
    /// `route_target_policy` with every assignment. A pool the API fixture
    /// already seeded, such as `vpc-vni`, moves to the provider before anything
    /// allocates from it. The first pool's name is the alias each binding uses.
    pub(in crate::tests) async fn start_with(
        database: PgPool,
        pools: &[RemotePool],
        route_target_policy: Option<v1::RouteTargetPolicy>,
    ) -> eyre::Result<Self> {
        Self::start_with_values(
            database,
            pools,
            &[20_001, 20_002, 20_003, 50_001, 50_002],
            route_target_policy,
        )
        .await
    }

    /// `start_with_values` works like `start_with`, but the provider holds only
    /// `values`. A value can fit a pool's definition and still be one its consumer
    /// rejects, such as a VNI wider than 24 bits.
    pub(in crate::tests) async fn start_with_values(
        database: PgPool,
        pools: &[RemotePool],
        values: &[i64],
        route_target_policy: Option<v1::RouteTargetPolicy>,
    ) -> eyre::Result<Self> {
        Self::start_with_typed_values(
            database,
            pools,
            values.iter().copied().map(Into::into).collect(),
            v1::ValueDomain::Integer,
            route_target_policy,
        )
        .await
    }

    /// `start_ipv4` moves the DPU loopback pool to a real IPv4 provider.
    pub(in crate::tests) async fn start_ipv4(database: PgPool) -> eyre::Result<Self> {
        Self::start_ipv4_pool(database, model::resource_pool::common::LOOPBACK_IP).await
    }

    /// Give the selected pool three IPv4 addresses from the test provider.
    pub(in crate::tests) async fn start_ipv4_pool(
        database: PgPool,
        pool_name: &'static str,
    ) -> eyre::Result<Self> {
        let first = std::net::Ipv4Addr::new(198, 51, 100, 10);
        Self::start_with_typed_values(
            database,
            &[RemotePool {
                name: pool_name,
                start: u32::from(first).into(),
                auto_assign: true,
            }],
            vec![
                first.into(),
                std::net::Ipv4Addr::new(198, 51, 100, 11).into(),
                std::net::Ipv4Addr::new(198, 51, 100, 12).into(),
            ],
            v1::ValueDomain::IpAddress,
            None,
        )
        .await
    }

    /// Attach a real provider grant to a DPU/VPC association so cleanup tests can
    /// exercise the release path independently of network rendering.
    pub(in crate::tests) async fn attach_vpc_loopback(
        &self,
        dpu: DpuMachineId,
        vpc: VpcId,
    ) -> eyre::Result<(VpcDpuLoopback, ResourcePoolAllocation)> {
        let env = &self.env;
        let owner = dpu.to_string();
        let slot = VpcDpuLoopback::allocation_slot(&vpc);
        let pool = env
            .api
            .resource_pool_registry
            .select(
                &mut env.db_reader(),
                &env.common_pools.ethernet.pool_vpc_dpu_loopback_ip,
            )
            .await?
            .expect("configured VPC-DPU pool");
        let prepared = pool
            .prepare_allocation(
                &env.pool,
                OwnerType::Machine,
                &owner,
                &slot,
                None,
                &self.cancel,
            )
            .await?;
        let mut txn = env.pool.txn_begin().await?;
        let ip = prepared.allocate(&mut txn).await?;
        let association =
            db::vpc_dpu_loopback::persist(VpcDpuLoopback::new(dpu, vpc, ip), &mut txn).await?;
        txn.commit().await?;
        let saved = db::resource_pool::remote::latest_for_owner_slot(
            &env.pool,
            OwnerType::Machine,
            &owner,
            &slot,
        )
        .await?
        .expect("attached loopback");
        assert_eq!(saved.state, AllocationState::Attached);
        Ok((association, saved))
    }

    /// `start_ipv6` moves the optional DPU IPv6 loopback pool to the provider.
    /// The three provisioned values can be exposed incrementally by growth.
    pub(in crate::tests) async fn start_ipv6(database: PgPool) -> eyre::Result<Self> {
        Self::start_ipv6_pool(database, model::resource_pool::common::LOOPBACK_IP_V6).await
    }

    /// Give the selected address pool an IPv6-only provider and a matching definition.
    pub(in crate::tests) async fn start_ipv6_pool(
        database: PgPool,
        pool_name: &'static str,
    ) -> eyre::Result<Self> {
        let mut fixture = Self::start_with_typed_values(
            database,
            &[RemotePool {
                name: pool_name,
                start: 0xa,
                auto_assign: true,
            }],
            [0xa, 0xb, 0xc]
                .into_iter()
                .map(|last| std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, last).into())
                .collect(),
            v1::ValueDomain::IpAddress,
            None,
        )
        .await?;
        // Address fixtures are not registered until initialize; replace the
        // generic fixture's IPv4 declaration with this pool's actual family.
        fixture.definitions.insert(
            pool_name.to_owned(),
            ResourcePoolDef {
                pool_type: ResourcePoolType::Ipv6,
                prefix: None,
                ranges: vec![Range {
                    start: "2001:db8::a".to_owned(),
                    end: "2001:db8::d".to_owned(),
                    auto_assign: true,
                }],
                delegate_prefix_len: None,
            },
        );
        Ok(fixture)
    }

    /// `start_loopbacks` gives each family its own eligibility over one IP
    /// provider, so sibling preparation failures can prove exact cleanup.
    pub(in crate::tests) async fn start_loopbacks(database: PgPool) -> eyre::Result<Self> {
        let first = std::net::Ipv4Addr::new(198, 51, 100, 10);
        let mut values = vec![
            first.into(),
            std::net::Ipv4Addr::new(198, 51, 100, 11).into(),
        ];
        values.extend(
            [0xa, 0xb, 0xc]
                .map(|last| std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, last).into()),
        );
        let mut fixture = Self::start_with_typed_values(
            database,
            &[
                RemotePool {
                    name: model::resource_pool::common::LOOPBACK_IP,
                    start: i64::from(u32::from(first)),
                    auto_assign: true,
                },
                RemotePool {
                    name: model::resource_pool::common::LOOPBACK_IP_V6,
                    start: 0xa,
                    auto_assign: true,
                },
            ],
            values,
            v1::ValueDomain::IpAddress,
            None,
        )
        .await?;
        fixture.definitions.insert(
            model::resource_pool::common::LOOPBACK_IP_V6.to_owned(),
            ResourcePoolDef {
                pool_type: ResourcePoolType::Ipv6,
                prefix: None,
                ranges: vec![Range {
                    start: "2001:db8::a".to_owned(),
                    end: "2001:db8::d".to_owned(),
                    auto_assign: true,
                }],
                delegate_prefix_len: None,
            },
        );
        Ok(fixture)
    }

    /// `start_asn` moves only the DPU ASN pool, retaining discovery's networks.
    pub(in crate::tests) async fn start_asn(database: PgPool) -> eyre::Result<Self> {
        Self::start_asn_with_policy(database, None).await
    }

    pub(in crate::tests) async fn start_asn_with_policy(
        database: PgPool,
        policy: Option<v1::RouteTargetPolicy>,
    ) -> eyre::Result<Self> {
        Self::start_with_values(
            database,
            &[RemotePool {
                name: model::resource_pool::common::FNN_ASN,
                start: 64_512,
                auto_assign: true,
            }],
            &[64_512, 64_513],
            policy,
        )
        .await
    }

    /// `start_with_typed_values` runs one provider with the requested value
    /// domain and inventory, then binds the fixture's selected pools to it.
    async fn start_with_typed_values(
        database: PgPool,
        pools: &[RemotePool],
        values: Vec<v1::Value>,
        value_domain: v1::ValueDomain,
        route_target_policy: Option<v1::RouteTargetPolicy>,
    ) -> eyre::Result<Self> {
        let alias = pools.first().expect("at least one remote pool").name;
        let ipv4 = value_domain == v1::ValueDomain::IpAddress;
        let overrides = if ipv4
            || pools
                .iter()
                .any(|pool| pool.name == model::resource_pool::common::FNN_ASN)
        {
            TestEnvOverrides::default()
        } else {
            TestEnvOverrides::no_network_segments()
        };
        let mut env =
            create_test_env_with_overrides(database, overrides.with_fnn_config(None)).await;
        let provider = ObservedProvider {
            local: LocalProvider::new(
                v1::PoolBinding {
                    authority_id: AUTHORITY.into(),
                    pool_id: PROVIDER_POOL.into(),
                    binding_id: Uuid::new_v4().to_string(),
                    logical_pool: alias.into(),
                },
                value_domain,
                values,
                route_target_policy,
            )?,
            allocations: Arc::default(),
            recoveries: Arc::default(),
            allocation_unavailable: Arc::default(),
            reject_allocate_call: Arc::default(),
            lose_allocate_reply: Arc::default(),
            allocate_pause: Arc::default(),
            allocate_barrier: Arc::default(),
            releases: Arc::default(),
            release_unavailable: Arc::default(),
            describes: Arc::default(),
            defines: Arc::default(),
            define_requests: Arc::default(),
            describe_response: Arc::default(),
            stats_unavailable: Arc::default(),
            lose_define_reply: Arc::default(),
            reject_define_call: Arc::default(),
            define_pause: Arc::default(),
            release_pause: Arc::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?).parse()?;
        let cancel = CancellationToken::new();
        let mut server = JoinSet::new();
        server.spawn(
            Server::builder()
                .add_service(ResourcePoolServer::new(provider.clone()))
                .serve_with_incoming_shutdown(
                    TcpListenerStream::new(listener),
                    cancel.clone().cancelled_owned(),
                ),
        );
        let mut config = env.config.as_ref().clone();
        config.resource_pool_backends.insert(
            "fabric".into(),
            ResourcePoolBackendConfig::Grpc {
                endpoint,
                tls: None,
            },
        );
        env.config = Arc::new(config);

        // Keep the API fixture's other Integrated pools. A pool it already seeded,
        // such as `vpc-vni`, loses its Integrated inventory and binding before
        // it moves; a new test pool has none of these rows yet.
        let mut txn = env.pool.txn_begin().await?;
        let mut definitions = db::resource_pool::all_stored_defs(&mut *txn).await?;
        for pool in pools {
            let allocations: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM resource_pool_allocations WHERE pool_name = $1",
            )
            .bind(pool.name)
            .fetch_one(&mut *txn)
            .await?;
            assert_eq!(
                allocations, 0,
                "`{}` must be unused before it moves",
                pool.name
            );
            for query in [
                "DELETE FROM resource_pool WHERE name = $1",
                "DELETE FROM resource_pool_binding WHERE pool_name = $1",
                "DELETE FROM resource_pool_def WHERE name = $1",
            ] {
                sqlx::query(query)
                    .bind(pool.name)
                    .execute(&mut *txn)
                    .await?;
            }
            definitions.insert(
                pool.name.into(),
                ResourcePoolDef {
                    pool_type: if ipv4 {
                        ResourcePoolType::Ipv4
                    } else {
                        ResourcePoolType::Integer
                    },
                    ranges: vec![Range {
                        start: if ipv4 {
                            std::net::Ipv4Addr::from(u32::try_from(pool.start)?).to_string()
                        } else {
                            pool.start.to_string()
                        },
                        end: if ipv4 {
                            std::net::Ipv4Addr::from(u32::try_from(pool.start + 3)?).to_string()
                        } else {
                            (pool.start + 2).to_string()
                        },
                        auto_assign: pool.auto_assign,
                    }],
                    prefix: None,
                    delegate_prefix_len: None,
                },
            );
        }
        txn.commit().await?;
        let selections = pools
            .iter()
            .map(|pool| {
                (
                    pool.name.into(),
                    ResourcePoolSelection {
                        pool_name: pool.name.into(),
                        value_domain: if ipv4 {
                            ResourcePoolValueDomain::IpAddress
                        } else {
                            ResourcePoolValueDomain::Integer
                        },
                        backend_name: Some("fabric".into()),
                        backend_kind: ResourcePoolBackendKind::Grpc,
                        authority_id: AUTHORITY.into(),
                        // The alias differs from the provider ID returned by Describe.
                        remote_pool: alias.into(),
                    },
                )
            })
            .collect();
        Ok(Self {
            env,
            provider,
            selections,
            definitions,
            cancel,
            server,
        })
    }

    /// `new` accepts both definitions before a test allocates from either pool.
    pub(in crate::tests) async fn new(database: PgPool) -> eyre::Result<Self> {
        let mut fixture = Self::start(database).await?;
        fixture
            .initialize(PoolDefinitionSource::SeedConfiguration)
            .await?;
        Ok(fixture)
    }

    /// `initialize` rebuilds the API over the same database and provider.
    /// Preserve TestEnv's mock endpoint reports when rebuilding its API.
    /// The returned logs let tests check the seed reconciler's drift diagnostics.
    /// Recovery stays stopped so tests can inspect queued release requests
    /// before starting the worker that contacts the provider.
    pub(in crate::tests) async fn initialize(
        &mut self,
        source: PoolDefinitionSource,
    ) -> eyre::Result<Vec<CapturedLog>> {
        self.initialize_with_registration_definitions(source, &HashMap::new())
            .await
    }

    /// `initialize_with_registration_definitions` also supplies fabric-only
    /// ranges for first registration, without recording ordinary seed snapshots.
    pub(in crate::tests) async fn initialize_with_registration_definitions(
        &mut self,
        source: PoolDefinitionSource,
        initial_definitions: &HashMap<String, ResourcePoolDef>,
    ) -> eyre::Result<Vec<CapturedLog>> {
        let monitor = self
            .cancel
            .run_until_cancelled(async {
                let bindings = db::resource_pool::binding::all(&self.env.pool).await?;
                let monitor = ResourcePoolMonitor::prepare(
                    self.env.pool.clone(),
                    &self.env.config.resource_pool_backends,
                    &self.selections,
                    source,
                    &bindings,
                    configured_providers(&self.env.config.resource_pool_backends)?,
                )
                .await?;
                if matches!(source, PoolDefinitionSource::SeedConfiguration) {
                    monitor
                        .preflight_new(
                            &self.selections,
                            &self.definitions,
                            initial_definitions,
                            &bindings,
                        )
                        .await?;
                }
                Ok::<_, eyre::Report>(monitor)
            })
            .await
            .ok_or_else(|| eyre::eyre!("resource pool preparation cancelled"))??;
        self.initialize_with_monitor(monitor, source, initial_definitions)
            .await
    }

    /// `initialize_with_monitor` resolves bindings and registers pools using
    /// supplied provider connections, without preparing configuration again.
    pub(in crate::tests) async fn initialize_with_monitor(
        &mut self,
        mut monitor: ResourcePoolMonitor,
        source: PoolDefinitionSource,
        initial_definitions: &HashMap<String, ResourcePoolDef>,
    ) -> eyre::Result<Vec<CapturedLog>> {
        let mut txn = self.env.pool.txn_begin().await?;
        let registry = monitor
            .resolve_registry(
                source,
                &mut txn,
                &self.selections,
                &self.env.api.work_lock_manager_handle,
                &self.env.api.instrumentation,
            )
            .await?;
        let logs = if matches!(source, PoolDefinitionSource::SeedConfiguration) {
            // Capture the drift producer without changing the subscriber used
            // by provider preparation and its blocking tasks.
            let (result, logs) = capture_logs_async(db::resource_pool::reconcile_pool_defs(
                &mut txn,
                &self.definitions,
                &self.env.api.instrumentation,
            ))
            .await;
            result?;
            logs
        } else {
            Vec::new()
        };
        txn.commit().await?;
        monitor
            .register_pools(&registry, source, initial_definitions, &self.cancel)
            .await?;
        self.env.api = Arc::new(
            TestApiBuilder::new(
                self.env.pool.clone(),
                self.env.common_pools.clone(),
                self.env.api.work_lock_manager_handle.clone(),
            )
            .with_resource_pool_registry(registry)
            .with_instrumentation(self.env.api.instrumentation.clone())
            .with_endpoint_explorer(self.env.endpoint_explorer.clone())
            .with_credential_reader(self.env.bmc_root_reader.clone())
            .with_runtime_config(self.env.config.clone())
            .build(),
        );
        Ok(logs)
    }

    /// `remote` reads the coordinator installed in the API without constructing a
    /// second allocation path for the test.
    pub(in crate::tests) fn remote(&self, name: &str) -> &RemoteResourcePool {
        self.env
            .api
            .resource_pool_registry
            .get(name)
            .expect("registered test pool")
            .backend
            .remote()
            .expect("remote test pool")
    }

    /// `stop` joins the local provider before its database fixture is torn down.
    pub(in crate::tests) async fn stop(mut self) -> eyre::Result<()> {
        self.cancel.cancel();
        while let Some(result) =
            tokio::time::timeout(Duration::from_secs(5), self.server.join_next()).await?
        {
            result??;
        }
        Ok(())
    }
}

/// Wraps the local provider so tests can observe calls, pause them, and inject
/// failures during registration, allocation, recovery, inspection, or release.
#[derive(Clone)]
pub(in crate::tests) struct ObservedProvider {
    pub(in crate::tests) local: LocalProvider,
    pub(in crate::tests) allocations: Arc<AtomicUsize>,
    /// Incoming Recover calls, including unavailable attempts.
    pub(in crate::tests) recoveries: Arc<AtomicUsize>,
    /// Makes Allocate, AllocateExact and Recover return Unavailable.
    pub(in crate::tests) allocation_unavailable: Arc<AtomicBool>,
    /// Rejects this one-based Allocate call before reserving; zero disables it.
    pub(in crate::tests) reject_allocate_call: Arc<AtomicUsize>,
    /// Loses one successful Allocate reply after the provider saves its value.
    pub(in crate::tests) lose_allocate_reply: Arc<AtomicBool>,
    /// Pauses Allocate after reserving, before Core receives the reply.
    pub(in crate::tests) allocate_pause: Arc<PausedCall>,
    /// Holds Allocate calls until every participant reaches the barrier.
    pub(in crate::tests) allocate_barrier: Arc<Mutex<Option<Arc<Barrier>>>>,
    pub(in crate::tests) releases: Arc<AtomicUsize>,
    /// Makes Release return Unavailable without freeing the provider's value.
    pub(in crate::tests) release_unavailable: Arc<AtomicBool>,
    pub(in crate::tests) describes: Arc<AtomicUsize>,
    pub(in crate::tests) defines: Arc<AtomicUsize>,
    pub(in crate::tests) define_requests: Arc<Mutex<Vec<v1::DefineRequest>>>,
    /// Replaces the whole successful Describe response until cleared.
    pub(in crate::tests) describe_response: Arc<Mutex<Option<v1::DescribeResponse>>>,
    pub(in crate::tests) stats_unavailable: Arc<AtomicBool>,
    pub(in crate::tests) lose_define_reply: Arc<AtomicBool>,
    /// Rejects this one-based Define call number; zero disables rejection.
    pub(in crate::tests) reject_define_call: Arc<AtomicUsize>,
    /// Pauses after the local provider has accepted Define.
    pub(in crate::tests) define_pause: Arc<PausedCall>,
    /// Pauses before the local provider releases the allocation.
    pub(in crate::tests) release_pause: Arc<PausedCall>,
}

/// `PausedCall` signals entry and holds one RPC until the test notifies
/// `resume` or the caller drops it. `dropped` is cancelled only by a drop, and
/// stays cancelled, so create a new instance for another pause.
#[derive(Default)]
pub(in crate::tests) struct PausedCall {
    pub(in crate::tests) pause_next: AtomicBool,
    pub(in crate::tests) entered: Notify,
    pub(in crate::tests) resume: Notify,
    pub(in crate::tests) dropped: CancellationToken,
}

impl PausedCall {
    /// `wait` pauses at most one call, so a restarted caller can retry normally.
    async fn wait(&self) {
        if self.pause_next.swap(false, Ordering::SeqCst) {
            let dropped = self.dropped.clone().drop_guard();
            self.entered.notify_one();
            self.resume.notified().await;
            dropped.disarm();
        }
    }
}

#[tonic::async_trait]
impl ResourcePool for ObservedProvider {
    async fn describe(
        &self,
        request: Request<v1::DescribeRequest>,
    ) -> Result<Response<v1::DescribeResponse>, Status> {
        self.describes.fetch_add(1, Ordering::SeqCst);
        let mut response = self.local.describe(request).await?;
        // An alias can still resolve while identifying a different provider pool.
        if let Some(replacement) = self
            .describe_response
            .lock()
            .expect("Describe response")
            .as_ref()
        {
            *response.get_mut() = replacement.clone();
        }
        Ok(response)
    }

    async fn define(
        &self,
        request: Request<v1::DefineRequest>,
    ) -> Result<Response<v1::DefineResponse>, Status> {
        let call = self.defines.fetch_add(1, Ordering::SeqCst) + 1;
        self.define_requests
            .lock()
            .expect("Define requests")
            .push(request.get_ref().clone());
        if self.reject_define_call.load(Ordering::SeqCst) == call {
            return Err(Status::permission_denied("injected registration rejection"));
        }
        let lose_reply = self.lose_define_reply.load(Ordering::SeqCst)
            && request
                .get_ref()
                .pool
                .as_ref()
                .is_some_and(|pool| pool.logical_pool == REMOTE_POOL);
        let response = self.local.define(request).await?;
        self.define_pause.wait().await;
        // The provider accepted the definition, but Core never gets its reply.
        if lose_reply {
            return Err(Status::unavailable("injected loss of registration reply"));
        }
        Ok(response)
    }

    async fn allocate(
        &self,
        request: Request<v1::AllocateRequest>,
    ) -> Result<Response<v1::AllocateResponse>, Status> {
        let call = self.allocations.fetch_add(1, Ordering::SeqCst) + 1;
        if self.allocation_unavailable.load(Ordering::SeqCst) {
            return Err(Status::unavailable("allocation provider disabled"));
        }
        let barrier = self
            .allocate_barrier
            .lock()
            .expect("Allocate barrier")
            .clone();
        if let Some(barrier) = barrier {
            barrier.wait().await;
        }
        if self.reject_allocate_call.load(Ordering::SeqCst) == call {
            return Err(Status::permission_denied("injected allocation rejection"));
        }
        let response = self.local.allocate(request).await?;
        self.allocate_pause.wait().await;
        if self.lose_allocate_reply.swap(false, Ordering::SeqCst) {
            return Err(Status::unavailable("injected loss of allocation reply"));
        }
        Ok(response)
    }

    async fn allocate_exact(
        &self,
        request: Request<v1::AllocateExactRequest>,
    ) -> Result<Response<v1::AllocateExactResponse>, Status> {
        self.allocations.fetch_add(1, Ordering::SeqCst);
        if self.allocation_unavailable.load(Ordering::SeqCst) {
            return Err(Status::unavailable("allocation provider disabled"));
        }
        self.local.allocate_exact(request).await
    }

    async fn recover(
        &self,
        request: Request<v1::RecoverRequest>,
    ) -> Result<Response<v1::RecoverResponse>, Status> {
        self.recoveries.fetch_add(1, Ordering::SeqCst);
        if self.allocation_unavailable.load(Ordering::SeqCst) {
            return Err(Status::unavailable("allocation provider disabled"));
        }
        self.local.recover(request).await
    }

    async fn cancel(
        &self,
        request: Request<v1::CancelRequest>,
    ) -> Result<Response<v1::CancelResponse>, Status> {
        self.local.cancel(request).await
    }

    async fn release(
        &self,
        request: Request<v1::ReleaseRequest>,
    ) -> Result<Response<v1::ReleaseResponse>, Status> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        if self.release_unavailable.load(Ordering::SeqCst) {
            return Err(Status::unavailable("release provider disabled"));
        }
        self.release_pause.wait().await;
        self.local.release(request).await
    }

    async fn lookup(
        &self,
        request: Request<v1::LookupRequest>,
    ) -> Result<Response<v1::LookupResponse>, Status> {
        self.local.lookup(request).await
    }

    async fn stats(
        &self,
        request: Request<v1::StatsRequest>,
    ) -> Result<Response<v1::StatsResponse>, Status> {
        if self.stats_unavailable.load(Ordering::SeqCst) {
            return Err(Status::unavailable("injected statistics failure"));
        }
        self.local.stats(request).await
    }
}
