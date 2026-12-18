// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use carbide_resource_pool::grpc::GrpcResourcePoolError;
use carbide_resource_pool::provider::ResourcePoolProvider;
use carbide_resource_pool::value::ResourcePoolEligibility;
use carbide_resource_pool::{PoolDefinitionSource, registration};
use carbide_resource_pool_api::v1;
use carbide_resource_pool_api::v1::resource_pool_server::ResourcePool as ProviderResourcePool;
use carbide_utils::test_support::test_meter::TestMeter;
use db::resource_pool::{binding, registration as stored_registration, remote};
use db::{ConditionalWrite, TransactionVending as _};
use futures::StreamExt;
use model::ib::DEFAULT_IB_FABRIC_NAME;
use model::resource_pool::allocation::{AllocationSource, AllocationState};
use model::resource_pool::registration::ResourcePoolRegistration;
use model::resource_pool::remote::AllocationResult;
use model::resource_pool::{
    OwnerType, Range, ResourcePool, ResourcePoolBackendKind, ResourcePoolDef,
    ResourcePoolSelection, ResourcePoolType, ResourcePoolValueDomain, ValueType,
};
use prost::Message;
use rpc::forge;
use rpc::forge::forge_server::Forge;
use sqlx::PgPool;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tonic::{Code, Request};
use uuid::Uuid;

use crate::cfg::resource_pool::ResourcePoolBackendConfig;
use crate::resource_pool::{ResourcePoolMonitor, configured_providers, ib_fabric_pool_definitions};
use crate::test_support::builder::TestApiBuilder;
use crate::tests::common::resource_pool::{
    REMOTE_POOL, RemotePool, RemotePoolFixture, SECOND_REMOTE_POOL,
};
use crate::tests::resource_pool::{
    pool_database_snapshot, pool_startup_config, start_and_stop_runtime,
};

/// A repointed alias cannot acknowledge a pending Define or bind another pool.
/// Restoring the provider replays the saved request and registers the new pool.
#[crate::sqlx_test]
async fn pending_registration_checks_its_provider_before_replay_or_binding(
    database: PgPool,
) -> eyre::Result<()> {
    let fixture = RemotePoolFixture::start(database.clone()).await?;
    let mut config = pool_startup_config(&fixture.env);
    config.listen_only = false;
    config.resource_pool_backends = fixture.env.config.resource_pool_backends.clone();
    let seed = |name: &str| model::resource_pool::ResourcePoolConfig {
        definition: fixture.definitions[name].clone(),
        backend: Some("fabric".into()),
        remote_pool: Some(REMOTE_POOL.into()),
    };
    config.pools = Some(HashMap::from([(REMOTE_POOL.into(), seed(REMOTE_POOL))]));

    // Core saves the request and loses its reply after the provider accepts it.
    fixture
        .provider
        .lose_define_reply
        .store(true, Ordering::SeqCst);
    let error = start_and_stop_runtime(&fixture.env, config.clone())
        .await
        .expect_err("first Define reply is lost");
    assert!(
        matches!(
            error.downcast_ref::<registration::RegistrationError>(),
            Some(registration::RegistrationError::Provider(GrpcResourcePoolError::Rpc(status)))
                if status.code() == Code::Unavailable
        ),
        "{error:#}"
    );
    assert!(format!("{error:#}").contains(REMOTE_POOL), "{error:#}");
    let binding = binding::load(&database, REMOTE_POOL)
        .await?
        .expect("saved binding");
    let pending = stored_registration::latest(&database, binding.binding_id)
        .await?
        .expect("saved Define");
    assert!(!pending.accepted);
    let request = v1::DefineRequest::decode(pending.request.as_slice())?;
    let stats = fixture
        .provider
        .local
        .stats(Request::new(v1::StatsRequest {
            pool: request.pool.clone(),
            eligibility_revision: request.eligibility_revision.clone(),
        }))
        .await?
        .into_inner()
        .stats
        .expect("provider accepted the saved definition");
    assert_eq!((stats.used, stats.free), (0, 2));
    let before = pool_database_snapshot(&database).await?;
    fixture
        .provider
        .lose_define_reply
        .store(false, Ordering::SeqCst);

    for (scenario, seeds, authority, pool_id, expected_error) in [
        (
            "retained pool alone",
            HashMap::new(),
            binding.authority_id.as_str(),
            "replacement-pool",
            "resolved provider pool differs from the saved definition",
        ),
        (
            "new pool on the same backend",
            HashMap::from([(SECOND_REMOTE_POOL.into(), seed(SECOND_REMOTE_POOL))]),
            "replacement-authority",
            request.pool.as_ref().expect("saved pool").pool_id.as_str(),
            "provider identity or value domain differs from the binding",
        ),
    ] {
        config.pools = Some(seeds);
        *fixture
            .provider
            .describe_response
            .lock()
            .expect("Describe response") = Some(v1::DescribeResponse {
            authority_id: authority.into(),
            pool_id: pool_id.into(),
            value_domain: v1::ValueDomain::Integer as i32,
            ..Default::default()
        });
        let error = start_and_stop_runtime(&fixture.env, config.clone())
            .await
            .expect_err("the saved alias must still identify the issuing pool");
        assert!(
            matches!(
                error.downcast_ref::<registration::RegistrationError>(),
                Some(registration::RegistrationError::Invalid(message)) if *message == expected_error
            ),
            "{scenario}: {error:#}"
        );
        assert_eq!(
            fixture.provider.defines.load(Ordering::SeqCst),
            1,
            "{scenario}"
        );
        assert_eq!(
            pool_database_snapshot(&database).await?,
            before,
            "{scenario}"
        );
        let after = stored_registration::latest(&database, binding.binding_id).await?;
        assert_eq!(after.as_ref(), Some(&pending), "{scenario}");
    }
    // With the issuing provider available, the same mixed configuration can start.
    *fixture
        .provider
        .describe_response
        .lock()
        .expect("Describe response") = None;
    start_and_stop_runtime(&fixture.env, config).await?;
    assert_eq!(
        stored_registration::latest(&database, binding.binding_id).await?,
        Some(ResourcePoolRegistration {
            accepted: true,
            ..pending
        })
    );
    assert_eq!(
        fixture
            .provider
            .define_requests
            .lock()
            .expect("Define requests")
            .iter()
            .filter(|sent| **sent == request)
            .count(),
        2
    );
    let new_binding = binding::load(&database, SECOND_REMOTE_POOL)
        .await?
        .expect("new pool binding");
    assert!(
        stored_registration::latest_accepted(&database, new_binding.binding_id)
            .await?
            .is_some()
    );
    fixture.stop().await
}

/// Startup retries the saved definition after losing its acknowledgement. Edited
/// seed declarations still report drift, and unavailable Stats cannot prevent it.
/// Accepted registrations still require Describe to identify the original pool.
/// Renaming the backend alias keeps inspection on the saved binding, and
/// simultaneously selected aliases must agree on the provider configuration.
#[crate::sqlx_test]
async fn registration_restart_keeps_seed_and_pending_request(database: PgPool) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start(database).await?;
    // Only one pool should require registration while its reply is withheld.
    fixture.selections.remove(SECOND_REMOTE_POOL);
    fixture.definitions.remove(SECOND_REMOTE_POOL);
    fixture
        .provider
        .lose_define_reply
        .store(true, Ordering::SeqCst);
    let error = fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await
        .expect_err("first Define acknowledgement is lost");
    // The error must leave a pending request even though the provider has
    // already accepted it. Reload both sides before attempting any recovery.
    assert!(
        matches!(
            error.downcast_ref::<registration::RegistrationError>(),
            Some(registration::RegistrationError::Provider(GrpcResourcePoolError::Rpc(status)))
                if status.code() == Code::Unavailable
        ),
        "{error:?}"
    );
    let pending_binding = binding::load(&fixture.env.pool, REMOTE_POOL)
        .await?
        .expect("test pool binding");
    assert!(error.to_string().contains(REMOTE_POOL), "{error:#}");
    assert!(
        error
            .to_string()
            .contains(&pending_binding.binding_id.to_string()),
        "{error:#}"
    );
    let pending = stored_registration::latest(&fixture.env.pool, pending_binding.binding_id)
        .await?
        .expect("pending test pool registration");
    assert!(!pending.accepted);
    assert_eq!(pending.revision, 1);
    let definition = v1::DefineRequest::decode(pending.request.as_slice())?;
    let provider_stats = fixture
        .provider
        .local
        .stats(Request::new(v1::StatsRequest {
            pool: definition.pool,
            eligibility_revision: definition.eligibility_revision,
        }))
        .await?
        .into_inner()
        .stats
        .expect("provider accepted the definition");
    assert_eq!((provider_stats.used, provider_stats.free), (0, 2));
    let seeded = db::resource_pool::all_stored_defs(&fixture.env.pool).await?;
    assert_eq!(seeded, fixture.definitions);
    assert_eq!(
        db::resource_pool::stats(&fixture.env.pool, REMOTE_POOL)
            .await?
            .free,
        0
    );

    // Listen-only startup cannot finish a pending definition or acknowledge it.
    let defines = fixture.provider.defines.load(Ordering::SeqCst);
    let error = fixture
        .initialize(PoolDefinitionSource::ListenOnly)
        .await
        .expect_err("listen-only startup needs an accepted definition");
    let diagnostic = format!("{error:#}");
    assert!(
        diagnostic.contains("no accepted definition"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains(&pending_binding.binding_id.to_string()),
        "{diagnostic}"
    );
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), defines);
    assert_eq!(
        stored_registration::latest(&fixture.env.pool, pending.binding_id).await?,
        Some(pending.clone())
    );
    assert!(
        registration::latest_accepted(&fixture.env.pool, &pending_binding)
            .await?
            .is_none()
    );

    // The next startup must finish the saved request, rather than interpreting
    // an edited TOML range as permission to grow the provider's definition.
    fixture
        .definitions
        .get_mut(&pending_binding.pool_name)
        .expect("configured pool")
        .ranges[0]
        .end = "90000".into();
    fixture
        .provider
        .lose_define_reply
        .store(false, Ordering::SeqCst);
    // Stats is optional for readiness; losing it must not block registration.
    fixture
        .provider
        .stats_unavailable
        .store(true, Ordering::SeqCst);
    let logs = fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    assert!(logs.iter().any(|log| {
        log.metadata_name == "config_definition_drifted"
            && log.field("name") == Some(pending_binding.pool_name.as_str())
            && log.field("drift_kind") == Some("changed")
    }));
    let accepted = stored_registration::latest(&fixture.env.pool, pending.binding_id)
        .await?
        .expect("accepted retry");
    assert!(accepted.accepted);
    assert_eq!(accepted.request, pending.request);
    assert_eq!(accepted.revision, pending.revision);
    assert_eq!(
        db::resource_pool::all_stored_defs(&fixture.env.pool).await?,
        seeded
    );
    let local_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM resource_pool WHERE name IN ($1, $2)")
            .bind(REMOTE_POOL)
            .bind(SECOND_REMOTE_POOL)
            .fetch_one(&fixture.env.pool)
            .await?;
    assert_eq!(local_rows, 0);
    let definition = registration::latest_accepted(&fixture.env.pool, &pending_binding)
        .await?
        .expect("accepted definition");
    let error = fixture
        .remote(&pending_binding.pool_name)
        .provider()
        .stats(v1::StatsRequest {
            pool: definition.pool,
            eligibility_revision: definition.eligibility_revision,
        })
        .await
        .expect_err("fixture statistics are unavailable");
    assert!(
        matches!(error, GrpcResourcePoolError::Rpc(status) if status.code() == Code::Unavailable)
    );

    // A saved acknowledgement must not let startup adopt a replacement pool.
    // Reject the changed identity without changing or resending the definition.
    let defines = fixture.provider.defines.load(Ordering::SeqCst);
    let description = fixture
        .provider
        .local
        .describe(Request::new(v1::DescribeRequest {
            pool_alias: pending_binding.remote_pool.clone(),
        }))
        .await?
        .into_inner();
    let replacements = [
        // Another authority cannot take over an already accepted binding.
        (
            "authority",
            v1::DescribeResponse {
                authority_id: "replacement-authority".into(),
                ..description.clone()
            },
        ),
        // The same authority must still resolve the original provider pool.
        (
            "pool",
            v1::DescribeResponse {
                pool_id: "replacement-integers".into(),
                ..description.clone()
            },
        ),
        // A valid but different domain is still incompatible with saved values.
        (
            "domain",
            v1::DescribeResponse {
                value_domain: v1::ValueDomain::IpAddress as i32,
                ..description
            },
        ),
    ];
    for (changed, replacement) in replacements {
        *fixture
            .provider
            .describe_response
            .lock()
            .expect("Describe response") = Some(replacement);
        let error = fixture
            .initialize(PoolDefinitionSource::ListenOnly)
            .await
            .expect_err("Describe identifies a different pool");
        assert!(
            matches!(
                error.downcast_ref::<registration::RegistrationError>(),
                Some(registration::RegistrationError::Invalid(
                    "provider identity or value domain differs from the binding"
                        | "resolved provider pool differs from the saved definition"
                ))
            ),
            "{changed}: {error:#}"
        );
        assert_eq!(
            fixture.provider.defines.load(Ordering::SeqCst),
            defines,
            "{changed}"
        );
        assert_eq!(
            stored_registration::latest(&fixture.env.pool, pending.binding_id).await?,
            Some(accepted.clone()),
            "{changed}"
        );
        assert_eq!(
            binding::load(&fixture.env.pool, REMOTE_POOL).await?,
            Some(pending_binding.clone()),
            "{changed}"
        );
    }
    *fixture
        .provider
        .describe_response
        .lock()
        .expect("Describe response") = None;

    // Pending growth must leave the accepted revision usable by listen-only
    // startup, without sending Define or acknowledging the newer request.
    let mut growth = v1::DefineRequest::decode(accepted.request.as_slice())?;
    growth.previous_revision = Some(growth.eligibility_revision.clone());
    growth.eligibility_revision = "2".into();
    growth.eligibility.push(v1::Eligibility {
        assignment_mode: v1::AssignmentMode::Automatic as i32,
        entries: Some(v1::eligibility::Entries::Value(20_003_i64.into())),
    });
    let pending_growth = ResourcePoolRegistration {
        binding_id: pending_binding.binding_id,
        revision: 2,
        request: growth.encode_to_vec(),
        accepted: false,
    };
    let mut txn = fixture.env.pool.txn_begin().await?;
    stored_registration::lock_binding(&mut txn, pending_binding.binding_id).await?;
    stored_registration::insert(&mut txn, &pending_growth).await?;
    txn.commit().await?;

    fixture.initialize(PoolDefinitionSource::ListenOnly).await?;
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), defines);
    assert_eq!(
        stored_registration::latest(&fixture.env.pool, pending.binding_id).await?,
        Some(pending_growth)
    );
    assert_eq!(
        stored_registration::latest_accepted(&fixture.env.pool, pending.binding_id).await?,
        Some(accepted)
    );

    // Renaming a connection leaves its saved binding intact. Inspection must
    // use the same resolved client as allocations, rather than the old alias.
    let mut config = fixture.env.config.as_ref().clone();
    let backend = config
        .resource_pool_backends
        .remove("fabric")
        .expect("original backend");
    config
        .resource_pool_backends
        .insert("renamed-fabric".into(), backend.clone());
    config
        .resource_pool_backends
        .insert("second-fabric".into(), backend);
    fixture.env.config = Arc::new(config);
    for selection in fixture.selections.values_mut() {
        selection.backend_name = Some("renamed-fabric".into());
    }
    fixture
        .provider
        .stats_unavailable
        .store(false, Ordering::SeqCst);
    // Identical aliases share one authority, but a conflicting connection must
    // fail before provider calls. This extra selection is never persisted.
    let mut alias_selections = fixture.selections.clone();
    let mut second_selection = alias_selections[REMOTE_POOL].clone();
    second_selection.pool_name = SECOND_REMOTE_POOL.into();
    second_selection.backend_name = Some("second-fabric".into());
    alias_selections.insert(SECOND_REMOTE_POOL.into(), second_selection);
    let describes = fixture.provider.describes.load(Ordering::SeqCst);
    let defines = fixture.provider.defines.load(Ordering::SeqCst);
    let bindings = binding::all(&fixture.env.pool).await?;
    let mut monitor = ResourcePoolMonitor::prepare(
        fixture.env.pool.clone(),
        &fixture.env.config.resource_pool_backends,
        &alias_selections,
        PoolDefinitionSource::SeedConfiguration,
        &bindings,
        configured_providers(&fixture.env.config.resource_pool_backends)?,
    )
    .await?;
    let mut conflicting_backends = fixture.env.config.resource_pool_backends.clone();
    let ResourcePoolBackendConfig::Grpc { endpoint, .. } = conflicting_backends
        .get_mut("second-fabric")
        .expect("second alias")
    else {
        panic!("fixture uses a gRPC backend");
    };
    *endpoint = "https://other-provider.example".parse()?;
    let error = ResourcePoolMonitor::prepare(
        fixture.env.pool.clone(),
        &conflicting_backends,
        &alias_selections,
        PoolDefinitionSource::SeedConfiguration,
        &bindings,
        configured_providers(&conflicting_backends)?,
    )
    .await
    .err()
    .expect("conflicting aliases must be rejected");
    assert!(
        error
            .to_string()
            .contains("conflicting backend configurations"),
        "{error:#}"
    );
    assert_eq!(fixture.provider.describes.load(Ordering::SeqCst), describes);
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), defines);
    let mut txn = fixture.env.pool.txn_begin().await?;
    let registry = monitor
        .resolve_registry(
            PoolDefinitionSource::ListenOnly,
            &mut txn,
            &fixture.selections,
            &fixture.env.api.work_lock_manager_handle,
            &fixture.env.api.instrumentation,
        )
        .await?;
    txn.commit().await?;
    // Production keeps this resolving monitor, so it must retain the client
    // even though the binding's original alias is no longer configured.
    let observed = monitor
        .observe(&[])
        .await?
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .find(|pool| pool.name == pending_binding.pool_name)
        .expect("renamed backend pool in the resolving monitor");
    assert_eq!(
        observed.stats_status(),
        forge::ResourcePoolStatsStatus::Known
    );
    // Rebuilding the API must copy the registry's resolved authority client.
    // Its saved alias no longer exists in the current configuration.
    fixture.env.api = Arc::new(
        TestApiBuilder::new(
            fixture.env.pool.clone(),
            fixture.env.common_pools.clone(),
            fixture.env.api.work_lock_manager_handle.clone(),
        )
        .with_resource_pool_registry(registry)
        .with_runtime_config(fixture.env.config.clone())
        .build(),
    );
    let inspected = fixture
        .env
        .api
        .admin_inspect_resource_pools(Request::new(forge::InspectResourcePoolsRequest {}))
        .await?
        .into_inner()
        .pools
        .into_iter()
        .find(|pool| pool.name == pending_binding.pool_name)
        .expect("renamed backend pool");
    assert_eq!(
        inspected.stats_status(),
        forge::ResourcePoolStatsStatus::Known
    );
    assert_eq!(inspected.backend_name.as_deref(), Some("fabric"));
    assert_eq!(inspected.binding_id, Some(pending.binding_id.to_string()));
    assert_eq!(
        binding::load(&fixture.env.pool, &pending_binding.pool_name).await?,
        Some(pending_binding),
    );
    fixture.stop().await
}

/// Registration needs a usable saved seed before it can contact the provider.
/// Missing or empty seeds leave the committed binding and inventory unchanged.
#[crate::sqlx_test]
async fn registration_rejects_missing_or_empty_saved_seed(database: PgPool) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start(database).await?;
    fixture.selections.remove(SECOND_REMOTE_POOL);
    let bindings = binding::all(&fixture.env.pool).await?;
    let mut monitor = ResourcePoolMonitor::prepare(
        fixture.env.pool.clone(),
        &fixture.env.config.resource_pool_backends,
        &fixture.selections,
        PoolDefinitionSource::SeedConfiguration,
        &bindings,
        configured_providers(&fixture.env.config.resource_pool_backends)?,
    )
    .await?;
    // Save only the binding, as a partially restored database could contain.
    let mut txn = fixture.env.pool.txn_begin().await?;
    let registry = monitor
        .resolve_registry(
            PoolDefinitionSource::SeedConfiguration,
            &mut txn,
            &fixture.selections,
            &fixture.env.api.work_lock_manager_handle,
            &fixture.env.api.instrumentation,
        )
        .await?;
    txn.commit().await?;
    let saved_binding = binding::load(&fixture.env.pool, REMOTE_POOL)
        .await?
        .expect("saved binding");
    let cases = [
        // A missing seed cannot be reconstructed from edited startup config.
        (None, "no seed definition"),
        // This is valid stored JSON, but does not describe any allowed values.
        (
            Some(ResourcePoolDef {
                pool_type: ResourcePoolType::Integer,
                ranges: Vec::new(),
                prefix: None,
                delegate_prefix_len: None,
            }),
            "provide exactly one prefix or nonempty ranges",
        ),
    ];
    for (seed, expected_error) in cases {
        if let Some(seed) = &seed {
            let mut txn = fixture.env.pool.txn_begin().await?;
            db::resource_pool::insert_pool_def(&mut txn, REMOTE_POOL, seed).await?;
            txn.commit().await?;
        }
        let before = pool_database_snapshot(&fixture.env.pool).await?;
        let error = monitor
            .register_pools(
                &registry,
                PoolDefinitionSource::SeedConfiguration,
                &HashMap::new(),
                &fixture.cancel,
            )
            .await
            .expect_err("saved seed is required");
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.contains(expected_error), "{diagnostic}");
        assert!(diagnostic.contains(REMOTE_POOL), "{diagnostic}");
        assert!(
            diagnostic.contains(&saved_binding.binding_id.to_string()),
            "{diagnostic}"
        );
        assert_eq!(pool_database_snapshot(&fixture.env.pool).await?, before);
        assert_eq!(
            db::resource_pool::stored_def(&fixture.env.pool, REMOTE_POOL).await?,
            seed
        );
        assert!(
            stored_registration::latest(&fixture.env.pool, saved_binding.binding_id)
                .await?
                .is_none()
        );
        assert_eq!(fixture.provider.describes.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 0);
    }
    fixture.stop().await
}

/// A current alias takes precedence over a retained connection on restart.
/// Removing a seed declaration keeps its saved provider connection usable.
/// Removing that connection too must fail instead of selecting another authority.
#[crate::sqlx_test]
async fn registration_retains_removed_pool_until_its_connection_is_missing(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start(database).await?;
    let mut config = fixture.env.config.as_ref().clone();
    config.resource_pool_backends.insert(
        "renamed-fabric".into(),
        config.resource_pool_backends["fabric"].clone(),
    );
    fixture.env.config = Arc::new(config);
    fixture
        .selections
        .get_mut(SECOND_REMOTE_POOL)
        .expect("second pool")
        .backend_name = Some("renamed-fabric".into());

    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let mut listener_config = fixture.env.config.as_ref().clone();
    let ResourcePoolBackendConfig::Grpc { endpoint, .. } = listener_config
        .resource_pool_backends
        .get_mut("fabric")
        .expect("retained alias")
    else {
        panic!("fixture uses a gRPC backend");
    };
    *endpoint = "http://127.0.0.1:0".parse()?;

    // Restart must prefer the remaining current alias. Successful
    // Describe calls prove it did not keep the unusable retained connection.
    fixture.env.config = Arc::new(listener_config);
    fixture.selections.remove(REMOTE_POOL);
    let committed = pool_database_snapshot(&fixture.env.pool).await?;
    let defines = fixture.provider.defines.load(Ordering::SeqCst);
    let describes = fixture.provider.describes.load(Ordering::SeqCst);
    fixture.initialize(PoolDefinitionSource::ListenOnly).await?;
    assert!(fixture.provider.describes.load(Ordering::SeqCst) > describes);
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), defines);
    assert_eq!(pool_database_snapshot(&fixture.env.pool).await?, committed);

    // One pool retains the removed alias; its sibling supplies the
    // current connection for their shared authority when both selectors disappear.
    let mut config = fixture.env.config.as_ref().clone();
    config.resource_pool_backends.remove("fabric");
    fixture.env.config = Arc::new(config);
    let saved_binding = binding::load(&fixture.env.pool, REMOTE_POOL)
        .await?
        .expect("saved binding");
    let registration = stored_registration::latest(&fixture.env.pool, saved_binding.binding_id)
        .await?
        .expect("accepted definition");
    let before = pool_database_snapshot(&fixture.env.pool).await?;
    let defines = fixture.provider.defines.load(Ordering::SeqCst);
    let describes = fixture.provider.describes.load(Ordering::SeqCst);

    // The saved binding supplies the alias after its declaration disappears.
    // Reconciliation should report the omission, without deleting its seed.
    fixture.selections.clear();
    fixture.definitions.remove(REMOTE_POOL);
    let logs = fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    assert!(
        fixture.provider.describes.load(Ordering::SeqCst) > describes,
        "startup must still check the providers for retained bindings"
    );
    assert!(logs.iter().any(|log| {
        log.metadata_name == "config_definition_drifted"
            && log.field("name") == Some(REMOTE_POOL)
            && log.field("resource_kind") == Some("resource_pool")
            && log.field("drift_kind") == Some("dropped")
    }));
    let inspected = fixture
        .env
        .api
        .admin_inspect_resource_pools(Request::new(forge::InspectResourcePoolsRequest {}))
        .await?
        .into_inner()
        .pools
        .into_iter()
        .find(|pool| pool.name == REMOTE_POOL)
        .expect("retained pool");
    assert_eq!(
        inspected.stats_status(),
        forge::ResourcePoolStatsStatus::Known
    );
    let sibling = binding::load(&fixture.env.pool, SECOND_REMOTE_POOL)
        .await?
        .expect("sibling retained binding");
    assert_eq!(sibling.backend_name.as_deref(), Some("renamed-fabric"));
    let sibling_inspected = fixture
        .env
        .api
        .admin_inspect_resource_pools(Request::new(forge::InspectResourcePoolsRequest {}))
        .await?
        .into_inner()
        .pools
        .into_iter()
        .find(|pool| pool.name == SECOND_REMOTE_POOL)
        .expect("retained sibling pool");
    assert_eq!(
        sibling_inspected.stats_status(),
        forge::ResourcePoolStatsStatus::Known
    );
    assert_eq!(
        sibling_inspected.binding_id,
        Some(sibling.binding_id.to_string())
    );
    assert_eq!(inspected.backend_name, saved_binding.backend_name);
    assert_eq!(
        inspected.binding_id,
        Some(saved_binding.binding_id.to_string())
    );
    assert_eq!(inspected.authority_id, saved_binding.authority_id);
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), defines);
    assert_eq!(pool_database_snapshot(&fixture.env.pool).await?, before);
    assert_eq!(
        stored_registration::latest(&fixture.env.pool, saved_binding.binding_id).await?,
        Some(registration.clone())
    );
    let inventory_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM resource_pool WHERE name = $1")
            .bind(REMOTE_POOL)
            .fetch_one(&fixture.env.pool)
            .await?;
    assert_eq!(inventory_rows, 0);

    // Leave an unrelated configured alias behind. It must not silently replace
    // the removed authority's connection, even if it has a usable endpoint.
    let mut config = fixture.env.config.as_ref().clone();
    let backend = config
        .resource_pool_backends
        .remove("renamed-fabric")
        .expect("retained alias");
    config
        .resource_pool_backends
        .insert("unrelated".into(), backend);
    fixture.env.config = Arc::new(config);
    let describes = fixture.provider.describes.load(Ordering::SeqCst);
    let error = fixture
        .initialize(PoolDefinitionSource::ListenOnly)
        .await
        .expect_err("retained alias is required");
    let diagnostic = format!("{error:#}");
    assert!(diagnostic.contains("requires backend"), "{diagnostic}");
    assert!(diagnostic.contains(REMOTE_POOL), "{diagnostic}");
    assert!(
        diagnostic.contains(&saved_binding.authority_id),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("fabric"), "{diagnostic}");
    assert_eq!(fixture.provider.describes.load(Ordering::SeqCst), describes);
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), defines);
    assert_eq!(pool_database_snapshot(&fixture.env.pool).await?, before);
    assert_eq!(
        stored_registration::latest(&fixture.env.pool, saved_binding.binding_id).await?,
        Some(registration)
    );
    fixture.stop().await
}

/// A reused retained alias must not hide a later alias for the saved authority.
#[crate::sqlx_test]
async fn preparation_skips_incompatible_retained_postgres_aliases(
    database: PgPool,
) -> eyre::Result<()> {
    const AUTHORITY: &str = "retained-authority";
    let mut txn = database.txn_begin().await?;
    for (pool_name, backend_name) in [("a-retained-pool", "old"), ("z-retained-pool", "keep")] {
        binding::bind_or_verify(
            &mut txn,
            &ResourcePoolSelection {
                pool_name: pool_name.into(),
                value_domain: ResourcePoolValueDomain::Integer,
                backend_name: Some(backend_name.into()),
                backend_kind: ResourcePoolBackendKind::Postgres,
                authority_id: AUTHORITY.into(),
                remote_pool: pool_name.into(),
            },
        )
        .await?;
    }
    txn.commit().await?;
    let before = pool_database_snapshot(&database).await?;
    let credentials = tempfile::tempdir()?;
    let compatible = ResourcePoolBackendConfig::Postgres {
        authority_id: AUTHORITY.into(),
        database_url_file: credentials.path().join("keep-url"),
    };
    let conflicting = ResourcePoolBackendConfig::Postgres {
        authority_id: AUTHORITY.into(),
        database_url_file: credentials.path().join("other-url"),
    };
    let backends = HashMap::from([
        ("old".into(), conflicting),
        ("keep".into(), compatible.clone()),
    ]);
    let error = ResourcePoolMonitor::prepare(
        database.clone(),
        &backends,
        &HashMap::new(),
        PoolDefinitionSource::ListenOnly,
        &binding::all(&database).await?,
        configured_providers(&backends)?,
    )
    .await
    .err()
    .expect("conflicting retained aliases must fail before opening either URL");
    assert!(
        error
            .to_string()
            .contains("conflicting retained backend configurations"),
        "{error:#}"
    );
    assert_eq!(pool_database_snapshot(&database).await?, before);
    for (scenario, incompatible) in [
        ("different kind", ResourcePoolBackendConfig::Integrated),
        (
            "different PostgreSQL authority",
            ResourcePoolBackendConfig::Postgres {
                authority_id: "replacement-authority".into(),
                database_url_file: credentials.path().join("old-url"),
            },
        ),
    ] {
        let backends = HashMap::from([
            ("old".into(), incompatible),
            ("keep".into(), compatible.clone()),
        ]);
        // The missing credential file identifies which retained alias startup
        // selected without introducing another provider database fixture.
        let bindings = binding::all(&database).await?;
        let error = ResourcePoolMonitor::prepare(
            database.clone(),
            &backends,
            &HashMap::new(),
            PoolDefinitionSource::ListenOnly,
            &bindings,
            configured_providers(&backends)?,
        )
        .await
        .err()
        .expect("compatible alias reaches its missing credential file");
        assert!(
            error
                .to_string()
                .contains("opening resource-pool backend \"keep\""),
            "{scenario}: {error:#}"
        );
        assert_eq!(
            pool_database_snapshot(&database).await?,
            before,
            "{scenario}"
        );
    }
    Ok(())
}

/// A later pool's rejected definition must not undo earlier registrations.
/// Restart resumes the rejected request exactly, even if its configured seed changes.
/// A supplied in-process provider uses the same registration and inspection path.
#[crate::sqlx_test]
async fn registration_retries_only_the_rejected_pool_after_partial_startup(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start(database).await?;
    // Registry iteration is unordered, so fail the second observed call instead
    // of assuming one of the two pool names will be visited first.
    fixture
        .provider
        .reject_define_call
        .store(2, Ordering::SeqCst);
    let error = fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await
        .expect_err("second Define rejected");
    assert!(
        matches!(
            error.downcast_ref::<registration::RegistrationError>(),
            Some(registration::RegistrationError::Provider(GrpcResourcePoolError::Rpc(status)))
                if status.code() == Code::PermissionDenied
        ),
        "{error:#}"
    );
    let mut saved = Vec::new();
    for name in [REMOTE_POOL, SECOND_REMOTE_POOL] {
        let binding = binding::load(&fixture.env.pool, name)
            .await?
            .expect("committed binding");
        let registration = stored_registration::latest(&fixture.env.pool, binding.binding_id)
            .await?
            .expect("saved request");
        saved.push((binding, registration));
    }
    assert_eq!(saved.iter().filter(|(_, row)| row.accepted).count(), 1);
    let (rejected_binding, rejected) = saved
        .iter()
        .find(|(_, row)| !row.accepted)
        .expect("pending rejected request");
    assert!(
        error.to_string().contains(&rejected_binding.pool_name),
        "{error:#}"
    );
    assert!(
        error
            .to_string()
            .contains(&rejected_binding.binding_id.to_string()),
        "{error:#}"
    );
    assert_eq!(rejected.revision, 1);
    let before = pool_database_snapshot(&fixture.env.pool).await?;
    fixture
        .definitions
        .get_mut(&rejected_binding.pool_name)
        .expect("configured seed")
        .ranges[0]
        .end = "90000".into();

    // The provider rejected the request before accepting it. Retry must use
    // those saved bytes, while the already accepted pool needs no new Define.
    let monitor = ResourcePoolMonitor::new(
        fixture.env.pool.clone(),
        HashMap::new(),
        HashMap::from([(
            rejected_binding.authority_id.clone(),
            ResourcePoolProvider::in_process(
                rejected_binding.backend_kind,
                fixture.provider.clone(),
            )?,
        )]),
    );
    // Inspection must reuse the resolved in-process client without a configured
    // gRPC connection to fall back to when the API is rebuilt.
    let mut config = fixture.env.config.as_ref().clone();
    config.resource_pool_backends.clear();
    fixture.env.config = Arc::new(config);
    fixture
        .initialize_with_monitor(
            monitor,
            PoolDefinitionSource::SeedConfiguration,
            &HashMap::new(),
        )
        .await?;
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 3);
    assert_eq!(pool_database_snapshot(&fixture.env.pool).await?, before);
    let requests = fixture
        .provider
        .define_requests
        .lock()
        .expect("Define requests")
        .clone();
    assert_eq!(
        requests[1],
        v1::DefineRequest::decode(rejected.request.as_slice())?
    );
    assert_eq!(requests[2], requests[1]);
    let inspected = fixture
        .env
        .api
        .admin_inspect_resource_pools(Request::new(forge::InspectResourcePoolsRequest {}))
        .await?
        .into_inner()
        .pools;
    for (binding, mut original) in saved {
        original.accepted = true;
        assert_eq!(
            stored_registration::latest(&fixture.env.pool, binding.binding_id).await?,
            Some(original.clone())
        );
        let request = v1::DefineRequest::decode(original.request.as_slice())?;
        let pool = inspected
            .iter()
            .find(|pool| pool.name == binding.pool_name)
            .expect("registered pool in public inspection");
        assert_eq!(pool.backend_kind(), forge::ResourcePoolBackendKind::Grpc);
        assert_eq!(pool.binding_id, Some(binding.binding_id.to_string()));
        assert_eq!(pool.accepted_revision, Some(request.eligibility_revision));
        assert_eq!(pool.stats_status(), forge::ResourcePoolStatsStatus::Known);
        let stats = pool.stats.as_ref().expect("registered provider statistics");
        assert_eq!((stats.used, stats.free), (0, 2));
    }
    fixture.stop().await
}

/// Cancelling startup after Define has taken effect leaves its request replayable.
/// A new monitor must acknowledge the same request without changing the seed.
#[crate::sqlx_test]
async fn registration_cancellation_preserves_provider_acceptance(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start(database).await?;
    fixture.selections.remove(SECOND_REMOTE_POOL);
    fixture.definitions.remove(SECOND_REMOTE_POOL);
    let bindings = binding::all(&fixture.env.pool).await?;
    let mut monitor = ResourcePoolMonitor::prepare(
        fixture.env.pool.clone(),
        &fixture.env.config.resource_pool_backends,
        &fixture.selections,
        PoolDefinitionSource::SeedConfiguration,
        &bindings,
        configured_providers(&fixture.env.config.resource_pool_backends)?,
    )
    .await?;
    let mut txn = fixture.env.pool.txn_begin().await?;
    let registry = monitor
        .resolve_registry(
            PoolDefinitionSource::SeedConfiguration,
            &mut txn,
            &fixture.selections,
            &fixture.env.api.work_lock_manager_handle,
            &fixture.env.api.instrumentation,
        )
        .await?;
    db::resource_pool::reconcile_pool_defs(
        &mut txn,
        &fixture.definitions,
        &carbide_instrument::Instrumentation::noop(),
    )
    .await?;
    txn.commit().await?;
    let before = pool_database_snapshot(&fixture.env.pool).await?;
    let binding = binding::load(&fixture.env.pool, REMOTE_POOL)
        .await?
        .expect("committed binding");

    // Cancel only the registration waiter. The provider stays running after it
    // accepts Define, so dropping the RPC cannot be mistaken for undoing it.
    fixture
        .provider
        .define_pause
        .pause_next
        .store(true, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    let initial_definitions = HashMap::new();
    let mut registration = Box::pin(monitor.register_pools(
        &registry,
        PoolDefinitionSource::SeedConfiguration,
        &initial_definitions,
        &cancel,
    ));
    tokio::select! {
        result = &mut registration => panic!("Define passed its pause: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), fixture.provider.define_pause.entered.notified()) => { result?; }
    }
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(5), registration)
        .await?
        .expect_err("registration cancelled");
    let diagnostic = format!("{error:#}");
    assert!(
        diagnostic.contains("resource pool registration cancelled"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains(&binding.binding_id.to_string()),
        "{diagnostic}"
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture.provider.define_pause.dropped.cancelled(),
    )
    .await?;
    let pending = stored_registration::latest(&fixture.env.pool, binding.binding_id)
        .await?
        .expect("pending accepted request");
    assert!(!pending.accepted);
    assert_eq!(pending.revision, 1);
    let request = v1::DefineRequest::decode(pending.request.as_slice())?;
    fixture
        .provider
        .local
        .stats(Request::new(v1::StatsRequest {
            pool: request.pool,
            eligibility_revision: request.eligibility_revision,
        }))
        .await?;
    assert_eq!(pool_database_snapshot(&fixture.env.pool).await?, before);

    // Reconstruct the monitor and replay before marking the stored request
    // accepted. The existing provider definition must remain usable.
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let mut accepted = pending;
    accepted.accepted = true;
    assert_eq!(
        stored_registration::latest(&fixture.env.pool, binding.binding_id).await?,
        Some(accepted.clone())
    );
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 2);
    let requests = fixture
        .provider
        .define_requests
        .lock()
        .expect("Define requests")
        .clone();
    assert_eq!(
        requests[0],
        v1::DefineRequest::decode(accepted.request.as_slice())?
    );
    assert_eq!(requests[1], requests[0]);
    assert_eq!(pool_database_snapshot(&fixture.env.pool).await?, before);
    fixture.stop().await
}

/// Startup validates PKey ranges before provider discovery, even with an ordinary
/// seed. Fabric-only ranges register without a seed snapshot, and restart
/// recovers a cancelled growth request without reporting fabric edits as drift.
#[crate::sqlx_test]
async fn fabric_pkey_registration_and_cancelled_growth_survive_restart(
    database: PgPool,
) -> eyre::Result<()> {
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
    let mut config = pool_startup_config(&fixture.env);
    config.listen_only = false;
    config.resource_pool_backends = fixture.env.config.resource_pool_backends.clone();
    config.pools = Some(HashMap::new());
    config.ib_config = Some(carbide_ib_fabric::config::IBFabricConfig {
        enabled: true,
        ..Default::default()
    });
    let mut fabrics = fixture.env.config.ib_fabrics.clone();
    let fabric = fabrics
        .get_mut(DEFAULT_IB_FABRIC_NAME)
        .expect("default fabric");
    fabric.backend = Some("fabric".into());
    fabric.pkeys = vec![Range {
        start: "2000".into(),
        end: "2002".into(),
        auto_assign: true,
    }];
    config.ib_fabrics = fabrics.clone();
    let initial_definitions = ib_fabric_pool_definitions(&fabrics);
    let before = pool_database_snapshot(&fixture.env.pool).await?;
    let mut invalid = config.clone();
    invalid
        .ib_fabrics
        .get_mut(DEFAULT_IB_FABRIC_NAME)
        .expect("default fabric")
        .pkeys[0]
        .end = "invalid".into();
    let ordinary = model::resource_pool::ResourcePoolConfig {
        definition: fixture
            .definitions
            .remove(PKEY_POOL)
            .expect("ordinary pool"),
        backend: Some("fabric".into()),
        remote_pool: None,
    };
    for (scenario, pools) in [
        ("fabric-only", HashMap::new()),
        (
            "ordinary and fabric",
            HashMap::from([(PKEY_POOL.into(), ordinary)]),
        ),
    ] {
        invalid.pools = Some(pools);
        let error = start_and_stop_runtime(&fixture.env, invalid.clone())
            .await
            .expect_err("invalid fabric ranges must not freeze their binding");
        assert!(
            format!("{error:#}").contains("invalid resource pool integer"),
            "{scenario}: {error:#}"
        );
        assert_eq!(
            pool_database_snapshot(&fixture.env.pool).await?,
            before,
            "{scenario}"
        );
        assert!(binding::load(&fixture.env.pool, PKEY_POOL).await?.is_none());
        assert_eq!(fixture.provider.describes.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 0);
    }
    // Fabric selection alone supplies both the gRPC binding and its first Define.
    start_and_stop_runtime(&fixture.env, config).await?;
    assert_eq!(
        db::resource_pool::stored_def(&fixture.env.pool, PKEY_POOL).await?,
        None
    );
    let binding = binding::load(&fixture.env.pool, PKEY_POOL)
        .await?
        .expect("fabric binding");
    assert_eq!(binding.backend_kind, ResourcePoolBackendKind::Grpc);
    let initial = registration::latest_accepted(&fixture.env.pool, &binding)
        .await?
        .expect("fabric registration");
    assert_eq!(
        initial.eligibility,
        ResourcePoolEligibility::try_from(initial_definitions[PKEY_POOL].clone())?.entries
    );
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 1);

    // Rebuilding startup with edited fabric ranges must retain the first
    // registration. Growth supplies the next revision after startup resumes it.
    fabrics
        .get_mut(DEFAULT_IB_FABRIC_NAME)
        .expect("default fabric")
        .pkeys[0]
        .end = "2004".into();
    let expanded_definitions = ib_fabric_pool_definitions(&fabrics);
    let logs = fixture
        .initialize_with_registration_definitions(
            PoolDefinitionSource::SeedConfiguration,
            &expanded_definitions,
        )
        .await?;
    assert!(!logs.iter().any(|log| {
        log.metadata_name == "config_definition_drifted" && log.field("name") == Some(PKEY_POOL)
    }));
    assert_eq!(
        registration::latest_accepted(&fixture.env.pool, &binding).await?,
        Some(initial.clone())
    );
    assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 1);

    fixture
        .provider
        .define_pause
        .pause_next
        .store(true, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    let mut growth = Box::pin(
        fixture
            .env
            .api
            .resource_pool_monitor
            .initialize_ib_pkey_pools(&fixture.env.api.resource_pool_registry, &fabrics, &cancel),
    );
    tokio::select! {
        result = &mut growth => panic!("Define passed its pause: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), fixture.provider.define_pause.entered.notified()) => { result?; }
    }
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(5), growth)
        .await?
        .expect_err("fabric growth cancelled");
    assert!(
        error
            .to_string()
            .contains("PKey pool initialization cancelled"),
        "{error:#}"
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture.provider.define_pause.dropped.cancelled(),
    )
    .await?;
    let pending = stored_registration::latest(&fixture.env.pool, binding.binding_id)
        .await?
        .expect("saved fabric growth request");
    assert!(!pending.accepted);
    assert_eq!(pending.revision, 2);
    let mut expected = initial.eligibility;
    expected.extend(
        ResourcePoolEligibility::try_from(expanded_definitions[PKEY_POOL].clone())?.entries,
    );
    assert_eq!(
        v1::DefineRequest::decode(pending.request.as_slice())?.eligibility,
        expected
    );

    // Registration must accept the exact saved request without fallback input.
    // Check it before growth, which can also retry the pending Define.
    let mut accepted = pending;
    accepted.accepted = true;
    for _ in 0..2 {
        let logs = fixture
            .initialize_with_registration_definitions(
                PoolDefinitionSource::SeedConfiguration,
                &HashMap::new(),
            )
            .await?;
        assert!(!logs.iter().any(|log| {
            log.metadata_name == "config_definition_drifted" && log.field("name") == Some(PKEY_POOL)
        }));
        assert_eq!(
            stored_registration::latest(&fixture.env.pool, binding.binding_id).await?,
            Some(accepted.clone())
        );
        assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 3);
        fixture
            .env
            .api
            .resource_pool_monitor
            .initialize_ib_pkey_pools(
                &fixture.env.api.resource_pool_registry,
                &fabrics,
                &fixture.cancel,
            )
            .await?;
        assert_eq!(
            db::resource_pool::stored_def(&fixture.env.pool, PKEY_POOL).await?,
            None
        );
        assert_eq!(
            stored_registration::latest(&fixture.env.pool, binding.binding_id).await?,
            Some(accepted.clone())
        );
        assert_eq!(fixture.provider.defines.load(Ordering::SeqCst), 3);
    }
    fixture.stop().await
}

/// `start_recovery` shares one worker between two pools using the same provider
/// and starts one cleanup sampler. Only those tasks finish the queued release.
/// Cancellation stops an active release; restarting finishes that same request.
#[crate::sqlx_test]
async fn startup_joins_shared_recovery_and_cleanup_sampler(database: PgPool) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::new(database).await?;
    // This owner exercises shared pool operations without a consumer handler.
    let owner_id = Uuid::new_v4().to_string();
    let pool = ResourcePool::<i32>::new(REMOTE_POOL.to_owned(), ValueType::Integer);
    let registry = &fixture.env.api.resource_pool_registry;
    let selected = registry
        .select(&mut fixture.env.db_reader(), &pool)
        .await?
        .expect("registered test pool");
    let allocation = selected
        .prepare_allocation(
            &fixture.env.pool,
            OwnerType::Machine,
            &owner_id,
            "test-value",
            None,
            &fixture.cancel,
        )
        .await?;
    let mut txn = fixture.env.pool.txn_begin().await?;
    assert_eq!(allocation.allocate(&mut txn).await?, 20_001);
    txn.commit().await?;
    let attached = remote::latest_for_owner_slot(
        &fixture.env.pool,
        OwnerType::Machine,
        &owner_id,
        "test-value",
    )
    .await?
    .expect("attached allocation");
    assert_eq!(attached.state, AllocationState::Attached);
    let AllocationSource::Remote {
        result: Some(AllocationResult::Allocated(assignment)),
        ..
    } = &attached.source
    else {
        panic!("test pool must save a remote allocation: {attached:?}");
    };

    // Commit the release while recovery is stopped. The test calls only the
    // shared pool interface; the worker below must finish the provider cleanup.
    let mut txn = fixture.env.pool.txn_begin().await?;
    let owned = registry
        .find_owned(&pool, &mut txn, OwnerType::Machine, &owner_id, "test-value")
        .await?
        .expect("owner's attached allocation");
    assert!(matches!(
        owned
            .release(&fixture.env.api.instrumentation, &mut txn)
            .await?,
        ConditionalWrite::Applied(())
    ));
    txn.commit().await?;
    let releasing = remote::load(&fixture.env.pool, attached.allocation_id)
        .await?
        .expect("queued release");
    assert_eq!(releasing.state, AllocationState::ReleaseRequested);
    assert_eq!(releasing.source, attached.source);
    assert_eq!(fixture.provider.releases.load(Ordering::SeqCst), 0);
    assert!(
        fixture
            .provider
            .local
            .is_provisioned(&assignment.allocation_id)
    );

    // Start after committing the release, then interrupt the actual RPC before
    // the provider removes anything. Both API-owned tasks must join promptly.
    fixture
        .provider
        .release_pause
        .pause_next
        .store(true, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    let mut tasks = JoinSet::new();
    fixture.env.api.resource_pool_monitor.start_recovery(
        registry,
        fixture.env.test_meter.meter(),
        &mut tasks,
        cancel.clone(),
    )?;
    assert_eq!(tasks.len(), 2);
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture.provider.release_pause.entered.notified(),
    )
    .await?;
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), tasks.join_all()).await?;
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture.provider.release_pause.dropped.cancelled(),
    )
    .await?;
    assert_eq!(
        remote::load(&fixture.env.pool, attached.allocation_id).await?,
        Some(releasing)
    );
    assert!(
        fixture
            .provider
            .local
            .is_provisioned(&assignment.allocation_id)
    );
    assert_eq!(fixture.provider.releases.load(Ordering::SeqCst), 1);

    // Rebuild the registry and monitor as a new API process would. A fresh
    // meter avoids retaining the stopped process's observable callback.
    fixture.initialize(PoolDefinitionSource::ListenOnly).await?;
    fixture.env.test_meter = TestMeter::default();
    let cancel = CancellationToken::new();
    let mut tasks = JoinSet::new();
    let restart_started = tokio::time::Instant::now();
    fixture.env.api.resource_pool_monitor.start_recovery(
        &fixture.env.api.resource_pool_registry,
        fixture.env.test_meter.meter(),
        &mut tasks,
        cancel.clone(),
    )?;
    assert_eq!(tasks.len(), 2);
    let released = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let receipt = remote::load(&fixture.env.pool, attached.allocation_id)
                .await?
                .expect("saved allocation");
            if receipt.state == AllocationState::Released {
                return Ok::<_, eyre::Report>(receipt);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    // Cleanup is complete only after both the receipt and provider agree.
    assert_eq!(released.allocation_id, attached.allocation_id);
    assert_eq!(released.source, attached.source);
    assert_eq!(fixture.provider.releases.load(Ordering::SeqCst), 2);
    assert!(
        !fixture
            .provider
            .local
            .is_provisioned(&assignment.allocation_id)
    );
    let cleanup_metric = "carbide_resource_pool_cleanup_pending";
    // Before `start_cleanup_metrics`' five-second interval, a published count
    // proves its initial query finished and no periodic query has started.
    // Late runs keep running time so we cannot expire an in-flight query.
    if fixture
        .env
        .test_meter
        .formatted_metric(cleanup_metric)
        .as_deref()
        == Some("{fresh=\"true\"} 1")
        && restart_started.elapsed() < Duration::from_secs(5)
    {
        tokio::time::pause();
        // Resume immediately after crossing the timer boundary.
        tokio::time::advance(Duration::from_secs(5) + Duration::from_millis(1)).await;
        tokio::time::resume();
    }
    // The spawned sampler must publish the completed database state itself.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if fixture
                .env
                .test_meter
                .formatted_metric(cleanup_metric)
                .as_deref()
                == Some("{fresh=\"true\"} 0")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    // Joining the restarted tasks also checks shutdown after a completed pass.
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), tasks.join_all()).await?;
    fixture.stop().await
}
