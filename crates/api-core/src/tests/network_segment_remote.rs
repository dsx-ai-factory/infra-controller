// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Segment allocation and controller cleanup against a real local provider.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use carbide_instrument::testing::capture_logs_async;
use carbide_network_segment_controller::context::NetworkSegmentStateHandlerServices;
use carbide_network_segment_controller::handler::NetworkSegmentStateHandler;
use carbide_network_segment_controller::io::NetworkSegmentStateControllerIO;
use carbide_resource_pool::PoolDefinitionSource;
use carbide_resource_pool_api::v1;
use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::vpc::VpcId;
use db::TransactionVending as _;
use db::resource_pool::remote;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::network_segment::{
    NetworkDefinition, NetworkDefinitionSegmentType, NetworkSegmentControllerState,
    NetworkSegmentDeletionState,
};
use model::resource_pool::allocation::{AllocationSource, AllocationState, ResourcePoolAllocation};
use model::resource_pool::common::{VLANID, VNI};
use model::resource_pool::remote::AllocationResult;
use model::resource_pool::{OwnerType, ResourcePoolEntryState};
use rpc::forge;
use rpc::forge::forge_server::Forge;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use state_controller::controller::StateController;
use tonic::{Code, Request};
use tracing::instrument::WithSubscriber;
use tracing_subscriber::prelude::*;

use crate::cfg::file::AdminFnnConfig;
use crate::logging::stream::{LogStream, LogStreamLayer};
use crate::test_support::builder::TestApiBuilder;
use crate::test_support::network_segment::FIXTURE_TENANT_ORG_ID;
use crate::tests::common::api_fixtures::tenant::create_fixture_tenant;
use crate::tests::common::api_fixtures::{TestEnvOverrides, create_test_env_with_overrides};
use crate::tests::common::resource_pool::{RemotePool, RemotePoolFixture, with_sql_stall_pool};
use crate::tests::common::rpc_builder::VpcCreationRequest;
use crate::tests::{wait_for_blocked_queries, wait_for_blocked_query};

mod timing;

const SEGMENT_POOLS: [RemotePool; 2] = [
    RemotePool {
        name: VLANID,
        start: 101,
        auto_assign: true,
    },
    RemotePool {
        name: VNI,
        start: 20_001,
        auto_assign: true,
    },
];

/// Start the selected external pools with two VLANs and two VNIs available to the provider.
async fn segment_fixture(
    database: PgPool,
    pools: &[RemotePool],
) -> eyre::Result<RemotePoolFixture> {
    let mut fixture = if pools.is_empty() {
        // The fixture's unrelated test pool leaves both segment pools on Integrated.
        RemotePoolFixture::start(database).await?
    } else {
        RemotePoolFixture::start_with_values(database, pools, &[101, 102, 20_001, 20_002], None)
            .await?
    };
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    Ok(fixture)
}

/// Build an Admin create request with a usable prefix, gateway, and caller-supplied ID.
fn creation_request(id: NetworkSegmentId, name: &str) -> forge::NetworkSegmentCreationRequest {
    forge::NetworkSegmentCreationRequest {
        id: Some(id),
        name: name.into(),
        mtu: Some(1500),
        prefixes: vec![forge::NetworkPrefix {
            prefix: "198.51.100.0/24".into(),
            gateway: Some("198.51.100.1".into()),
            reserve_first: 1,
            ..Default::default()
        }],
        segment_type: forge::NetworkSegmentType::Admin as i32,
        ..Default::default()
    }
}

/// The public boundary attributes definite provider exhaustion without losing
/// its status classification, original diagnostic, or typed in-process source.
#[crate::sqlx_test]
async fn network_segment_vlan_exhaustion_identifies_the_pool(database: PgPool) -> eyre::Result<()> {
    check_public_exhaustion_pool(database, &SEGMENT_POOLS[0]).await
}

/// A provider VNI shortage is reported before the transaction can reserve its Integrated VLAN.
#[crate::sqlx_test]
async fn network_segment_vni_exhaustion_identifies_the_pool(database: PgPool) -> eyre::Result<()> {
    check_public_exhaustion_pool(database, &SEGMENT_POOLS[1]).await
}

/// Hold the provider’s only value and check which pool the public RPC reports.
async fn check_public_exhaustion_pool(database: PgPool, pool: &RemotePool) -> eyre::Result<()> {
    use std::error::Error;

    let mut fixture = RemotePoolFixture::start_with_values(
        database,
        std::slice::from_ref(pool),
        &[pool.start],
        None,
    )
    .await?;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    fixture
        .env
        .api
        .create_network_segment(Request::new(creation_request(
            NetworkSegmentId::new(),
            "exhaustion-holder",
        )))
        .await?;
    if pool.name == VNI {
        // Leave the holder's Integrated VLAN in place but remove all remaining
        // free tags. External VNI preparation must report its shortage first.
        let removed =
            sqlx::query("DELETE FROM resource_pool WHERE name = $1 AND allocated IS NULL")
                .bind(VLANID)
                .execute(&fixture.env.pool)
                .await?;
        assert!(removed.rows_affected() > 0);
    }
    let id = NetworkSegmentId::new();
    let mut request = creation_request(id, "exhaustion-caller");
    request.prefixes[0].prefix = "192.0.2.0/24".into();
    request.prefixes[0].gateway = Some("192.0.2.1".into());
    let error = fixture
        .env
        .api
        .create_network_segment(Request::new(request))
        .await
        .expect_err("the provider's only value is held");
    assert_eq!(error.code(), Code::ResourceExhausted);
    let source = error
        .source()
        .and_then(|source| source.downcast_ref::<crate::errors::CarbideErrorWithLocation>())
        .expect("original typed source at RPC boundary");
    assert!(source.error.is_pool_exhausted(), "{source:?}");
    let crate::CarbideError::RemoteResourcePool(original) = &source.error else {
        panic!("expected provider exhaustion: {source:?}");
    };
    assert_eq!(error.message(), original.to_string());
    let diagnostic = error
        .metadata()
        .get("nico-error-text")
        .expect("operator diagnostic")
        .to_str()?;
    assert!(
        diagnostic.starts_with(&format!("resource pool `{}`: ", pool.name)),
        "{diagnostic}"
    );
    assert!(diagnostic.contains(&original.to_string()), "{diagnostic}");
    assert_eq!(segment_rows(&fixture, id).await?, 0);
    fixture.stop().await
}

/// Reload the latest allocation for one segment and purpose, including pending cleanup.
async fn receipt(
    fixture: &RemotePoolFixture,
    id: NetworkSegmentId,
    slot: &str,
) -> eyre::Result<ResourcePoolAllocation> {
    Ok(remote::latest_for_owner_slot(
        &fixture.env.pool,
        OwnerType::NetworkSegment,
        &id.to_string(),
        slot,
    )
    .await?
    .expect("segment allocation request"))
}

/// Count persisted segments by UUID so same-name rows cannot affect an assertion.
async fn segment_rows(fixture: &RemotePoolFixture, id: NetworkSegmentId) -> eyre::Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM network_segments WHERE id = $1")
            .bind(id)
            .fetch_one(&fixture.env.pool)
            .await?,
    )
}

/// Run the deletion controller with the same registry and database as the fixture API.
pub(super) fn segment_controller(
    fixture: &RemotePoolFixture,
) -> eyre::Result<StateController<NetworkSegmentStateControllerIO>> {
    Ok(StateController::builder()
        .database(
            fixture.env.pool.clone(),
            fixture.env.api.work_lock_manager_handle.clone(),
            &fixture.env.api.instrumentation,
        )
        .meter("carbide_machines", fixture.env.test_meter.meter())
        .processor_id("remote-segment-test".into())
        .services(
            NetworkSegmentStateHandlerServices {
                db_pool: fixture.env.pool.clone(),
                resource_pool_registry: Arc::new(fixture.env.api.resource_pool_registry.clone()),
            }
            .into(),
        )
        .state_handler(Arc::new(NetworkSegmentStateHandler::new(
            chrono::Duration::zero(),
            fixture.env.common_pools.ethernet.pool_vlan_id.clone(),
            fixture.env.common_pools.ethernet.pool_vni.clone(),
        )))
        .build_for_manual_iterations(fixture.cancel.clone())?)
}

/// Create an instance address after public deletion was accepted to exercise the controller's final recheck.
async fn seed_late_address(
    fixture: &RemotePoolFixture,
    segment_id: NetworkSegmentId,
) -> eyre::Result<uuid::Uuid> {
    let machine_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
        .bind(machine_id)
        .execute(&fixture.env.pool)
        .await?;
    let instance_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO instances (id, machine_id) VALUES (gen_random_uuid(), $1) RETURNING id",
    )
    .bind(machine_id)
    .fetch_one(&fixture.env.pool)
    .await?;
    let vpc_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO vpcs (name, version) VALUES ('segment-drain-vpc', 'v1') RETURNING id",
    )
    .fetch_one(&fixture.env.pool)
    .await?;
    sqlx::query("INSERT INTO instance_addresses (instance_id, address, prefix, segment_id, vpc_id) VALUES ($1, '198.51.100.10'::inet, '198.51.100.0/24'::cidr, $2, $3)")
        .bind(instance_id).bind(segment_id).bind(vpc_id).execute(&fixture.env.pool).await?;
    Ok(instance_id)
}

/// Read the native inventory row for one VNI independently of its allocation receipt.
async fn integrated_vni_state(
    fixture: &RemotePoolFixture,
    vni: i32,
) -> eyre::Result<ResourcePoolEntryState> {
    let state: sqlx::types::Json<ResourcePoolEntryState> =
        sqlx::query_scalar("SELECT state FROM resource_pool WHERE name = $1 AND value = $2")
            .bind(VNI)
            .bind(vni.to_string())
            .fetch_one(&fixture.env.pool)
            .await?;
    Ok(state.0)
}

/// Build two disjoint Admin declarations in their startup processing order.
fn configured_networks() -> eyre::Result<HashMap<String, NetworkDefinition>> {
    [
        ("a-completed", "198.51.100.0/24", "198.51.100.1"),
        ("z-retry", "203.0.113.0/24", "203.0.113.1"),
    ]
    .into_iter()
    .map(|(name, prefix, gateway)| {
        Ok((
            name.to_owned(),
            NetworkDefinition {
                segment_type: NetworkDefinitionSegmentType::Admin,
                prefix: prefix.parse()?,
                prefix_v6: None,
                gateway: Some(gateway.parse()?),
                dhcpv6_link_address: None,
                mtu: 1500,
                reserve_first: 1,
                allocation_strategy: Default::default(),
                infer_slaac_eui64_addresses: false,
                vpc_name: None,
            },
        ))
    })
    .collect()
}

/// Drop startup while its VLAN request is in flight and return the saved request ID for recovery.
async fn abandon_configured_vlan(
    fixture: &RemotePoolFixture,
    networks: &HashMap<String, NetworkDefinition>,
) -> eyre::Result<uuid::Uuid> {
    let pause = fixture.provider.allocate_pause.clone();
    pause.pause_next.store(true, Ordering::SeqCst);
    {
        let abandoned =
            crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, networks);
        tokio::pin!(abandoned);
        tokio::select! {
            result = &mut abandoned => panic!("startup ended before its saved grant: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
        }
    }
    tokio::time::timeout(Duration::from_secs(5), pause.dropped.cancelled()).await?;
    Ok(sqlx::query_scalar(
        "SELECT allocation_id FROM resource_pool_allocations WHERE pool_name = $1 AND state = 'pending'",
    ).bind(VLANID).fetch_one(&fixture.env.pool).await?)
}

/// Native startup preserves one transaction for all configured segments,
/// including their inventory ownership, snapshots and reverse zones.
#[crate::sqlx_test]
async fn configured_native_startup_rolls_back_the_complete_batch(
    database: PgPool,
) -> eyre::Result<()> {
    let env =
        create_test_env_with_overrides(database, TestEnvOverrides::no_network_segments()).await;
    let networks = configured_networks()?;
    let snapshot = "SELECT jsonb_build_object(
        'segments', (SELECT jsonb_agg(s ORDER BY id) FROM network_segments s),
        'prefixes', (SELECT jsonb_agg(p ORDER BY id) FROM network_prefixes p),
        'definitions', (SELECT jsonb_agg(n ORDER BY name) FROM network_def n),
        'domains', (SELECT jsonb_agg(d ORDER BY id) FROM domains d),
        'allocations', (SELECT jsonb_agg(a ORDER BY allocation_id) FROM resource_pool_allocations a),
        'inventory', (SELECT jsonb_agg(r ORDER BY name, value) FROM resource_pool r))";
    let before: serde_json::Value = sqlx::query_scalar(snapshot).fetch_one(&env.pool).await?;
    let zone =
        db::dns::cidr_to_reverse_zone(networks["z-retry"].prefix).expect("aligned fixture prefix");
    let constraint = format!(
        "ALTER TABLE domains ADD CONSTRAINT test_native_batch_dns_failure CHECK (name <> '{zone}')"
    );
    sqlx::query(sqlx::AssertSqlSafe(constraint.as_str()))
        .execute(&env.pool)
        .await?;
    let error = crate::db_init::create_initial_networks(&env.api, &env.pool, &networks)
        .await
        .expect_err("late DNS failure must reject the whole native batch");
    assert!(
        format!("{error:?}").contains("test_native_batch_dns_failure"),
        "{error:?}"
    );
    let after: serde_json::Value = sqlx::query_scalar(snapshot).fetch_one(&env.pool).await?;
    assert_eq!(after, before);
    Ok(())
}

/// A sole seeding replica must be able to start the controller that finishes
/// a configured segment's deletion before a later seed recreates that name.
#[crate::sqlx_test]
async fn configured_native_startup_defers_a_draining_segment(database: PgPool) -> eyre::Result<()> {
    let env = create_test_env_with_overrides(
        database,
        TestEnvOverrides {
            network_segments_drain_period: Some(chrono::Duration::zero()),
            ..TestEnvOverrides::no_network_segments()
        },
    )
    .await;
    let mut networks = configured_networks()?;
    let later = networks.remove("z-retry").unwrap();
    crate::db_init::create_initial_networks(&env.api, &env.pool, &networks).await?;
    let snapshot_id = "SELECT segment_id FROM network_def WHERE name = 'a-completed'";
    let original: NetworkSegmentId = sqlx::query_scalar(snapshot_id).fetch_one(&env.pool).await?;
    env.api
        .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
            id: Some(original),
        }))
        .await?;

    // No controller is running yet. Another declaration can still be created.
    networks.insert("z-retry".into(), later);
    crate::db_init::create_initial_networks(&env.api, &env.pool, &networks).await?;
    let retained: NetworkSegmentId = sqlx::query_scalar(snapshot_id).fetch_one(&env.pool).await?;
    assert_eq!(retained, original);
    assert!(
        db::network_segment::find_by_name(&env.pool, "a-completed")
            .await?
            .is_marked_as_deleted()
    );
    assert!(db::network_segment::segment_exists(&env.pool, "z-retry").await?);

    let mut after_drain = networks["a-completed"].clone();
    after_drain.vpc_name = Some("after-drain".to_owned());
    let declared = HashMap::from([("a-completed".to_owned(), after_drain)]);

    // This is the only declaration, and it is draining. DBDelete must wait for
    // startup to finish its save before the replacement can select a VPC.
    let mut startup = env.pool.txn_begin().await?;
    db::tenant_prefix_overlap::lock_checks(&mut startup).await?;
    assert_eq!(
        db::network_segment::configured_admin_vpc(&mut startup, &declared)
            .await?
            .map(|vpc| vpc.name),
        None
    );
    for _ in 0..3 {
        tokio::time::timeout(
            Duration::from_secs(5),
            env.run_network_segment_controller_iteration(),
        )
        .await?;
    }
    let draining = db::network_segment::find_by_name(&env.pool, "a-completed").await?;
    assert!(matches!(
        draining.status.controller_state.value,
        NetworkSegmentControllerState::Deleting {
            deletion_state: NetworkSegmentDeletionState::DBDelete
        }
    ));
    assert!(matches!(
        draining.status.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::Wait { ref reason, .. }) if reason == "Routing configuration is in progress"
    ));
    let saved: NetworkSegmentId = sqlx::query_scalar(snapshot_id)
        .fetch_one(&mut *startup)
        .await?;
    assert_eq!(saved, original);
    startup.commit().await?;
    env.run_network_segment_controller_iteration().await;
    assert_eq!(
        db::network_segment::configured_admin_vpc(&env.pool, &declared)
            .await?
            .map(|vpc| vpc.name)
            .as_deref(),
        Some("after-drain")
    );
    assert!(!db::network_segment::segment_exists(&env.pool, "a-completed").await?);
    assert!(
        db::network_segment::stored_def(&env.pool, "a-completed")
            .await?
            .is_none()
    );
    crate::db_init::create_initial_networks(&env.api, &env.pool, &networks).await?;
    let replacement = db::network_segment::find_by_name(&env.pool, "a-completed").await?;
    let saved: NetworkSegmentId = sqlx::query_scalar(snapshot_id).fetch_one(&env.pool).await?;
    assert_ne!(replacement.id, original);
    assert_eq!(saved, replacement.id);
    Ok(())
}

/// A conflicting Underlay must not commit ahead of the static-assignment anchor
/// and leave restart unable to repair the reserved prefix.
#[crate::sqlx_test]
async fn configured_underlay_preserves_bootstrap_and_deferred_svi(
    database: PgPool,
) -> eyre::Result<()> {
    let fixture = segment_fixture(database, &SEGMENT_POOLS[..1]).await?;
    let mut networks = configured_networks()?;
    // The reserved anchor name must fail before any other declaration commits.
    // Otherwise a later declaration could silently adopt the internal segment.
    let reserved = db::network_segment::STATIC_ASSIGNMENTS_SEGMENT_NAME;
    networks.insert(reserved.into(), networks["a-completed"].clone());
    let error =
        crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks)
            .await
            .expect_err("an external startup cannot seed over the anchor");
    assert!(
        tonic::Status::from(error)
            .message()
            .contains("reserved for static IP assignments")
    );
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await?);
    networks.remove(reserved);

    let mut underlay = networks.remove("a-completed").expect("first definition");
    underlay.segment_type = NetworkDefinitionSegmentType::Underlay;
    underlay.prefix = "100::/64".parse()?;
    underlay.gateway = None;
    networks.insert("a-underlay".into(), underlay);
    // Repeating the same bad declaration must roll back both the segment and
    // any anchor created by this attempt. Only changing the prefix can fix it.
    for _ in 0..2 {
        let error =
            crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks)
                .await
                .expect_err("configured prefix overlaps the reserved static assignment");
        assert!(
            matches!(error, crate::CarbideError::InvalidArgument(ref message) if message.contains("overlap")),
            "{error:?}"
        );
        assert!(!db::network_segment::segment_exists(&fixture.env.pool, "a-underlay").await?);
        assert_eq!(
            db::network_segment::stored_def(&fixture.env.pool, "a-underlay").await?,
            None
        );
        assert!(!db::network_segment::segment_exists(&fixture.env.pool, reserved).await?);
    }
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 0);

    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let target = fixture
        .env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .metadata(forge::Metadata {
                    name: "underlay-fnn".into(),
                    ..Default::default()
                })
                .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
                .tonic_request(),
        )
        .await?
        .into_inner();
    let underlay = networks.get_mut("a-underlay").expect("Underlay definition");
    underlay.prefix = "2001:db8:100::/128".parse()?;
    underlay.vpc_name = Some("underlay-fnn".into());
    crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks).await?;
    let anchor = db::network_segment::static_assignments(&fixture.env.pool).await?;
    assert!(
        anchor
            .prefixes
            .iter()
            .any(|prefix| prefix.prefix.to_string() == "100::/128")
    );
    let underlay = db::network_segment::find_by_name(&fixture.env.pool, "a-underlay").await?;
    assert_eq!(underlay.prefixes[0].prefix, networks["a-underlay"].prefix);
    assert_eq!(
        underlay.config.vpc_id,
        Some(target.id.expect("named Underlay VPC"))
    );
    assert_eq!(underlay.prefixes[0].svi_ip, None);
    crate::db_init::update_network_segments_svi_ip(&fixture.env.pool).await?;
    assert_eq!(
        db::network_segment::find_by_name(&fixture.env.pool, "a-underlay")
            .await?
            .prefixes[0]
            .svi_ip,
        None
    );
    assert_eq!(underlay.status.vlan_id, None);
    assert_eq!(underlay.status.vni, None);
    assert_eq!(
        db::network_segment::all_stored_defs(&fixture.env.pool).await?,
        networks
    );
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 1);
    fixture.stop().await
}

/// Enable the same implicit Admin FNN policy used by configured startup.
fn configure_admin_fnn(fixture: &mut RemotePoolFixture, admin_vni: u32) {
    let mut config = fixture.env.config.as_ref().clone();
    config
        .fnn
        .as_mut()
        .expect("FNN fixture configuration")
        .admin_vpc = Some(AdminFnnConfig {
        enabled: true,
        l3_only: false,
        vpc_vni: Some(admin_vni),
        routing_profile: Default::default(),
    });
    fixture.env.config = Arc::new(config);
    fixture.env.api = Arc::new(
        TestApiBuilder::new(
            fixture.env.pool.clone(),
            fixture.env.common_pools.clone(),
            fixture.env.api.work_lock_manager_handle.clone(),
        )
        .with_resource_pool_registry(fixture.env.api.resource_pool_registry.clone())
        .with_endpoint_explorer(fixture.env.endpoint_explorer.clone())
        .with_runtime_config(fixture.env.config.clone())
        .build(),
    );
}

/// Run seeding through a provider failure and restart, checking which declarations and grants survive.
async fn check_configured_provider_progress(
    database: PgPool,
    external_pool: &'static str,
    slot: &'static str,
    first_value: i64,
    implicit_admin: bool,
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(
        database,
        &[RemotePool {
            name: external_pool,
            start: first_value,
            auto_assign: true,
        }],
    )
    .await?;
    let mut networks = configured_networks()?;
    let admin_vni = 65_000;
    let explicit_vpc_id = if implicit_admin {
        configure_admin_fnn(&mut fixture, admin_vni);
        assert!(networks.values().all(|network| network.vpc_name.is_none()));
        // Configuration validation still precedes the missing-first-Admin read.
        let error = crate::db_init::create_admin_vpc(&fixture.env.api, None)
            .await
            .expect_err("an Admin VNI must be configured before reading segments");
        assert!(
            matches!(error, crate::CarbideError::Internal { ref message }
            if message == "no VNI is configured for admin VPC"),
            "{error:?}"
        );
        None
    } else {
        create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
        let vpc_name = "configured-progress-fnn";
        let vpc = fixture
            .env
            .api
            .create_vpc(
                VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                    .metadata(forge::Metadata {
                        name: vpc_name.into(),
                        ..Default::default()
                    })
                    .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
                    .tonic_request(),
            )
            .await?
            .into_inner();
        networks
            .get_mut("a-completed")
            .expect("first configured segment")
            .vpc_name = Some(vpc_name.into());
        vpc.id
    };
    let expected_svi = Some("198.51.100.2".parse()?);
    let failed_zone =
        db::dns::cidr_to_reverse_zone(networks["z-retry"].prefix).expect("aligned fixture prefix");
    let constraint = format!(
        "ALTER TABLE domains ADD CONSTRAINT test_provider_segment_dns_failure CHECK (name <> '{failed_zone}')"
    );
    sqlx::query(sqlx::AssertSqlSafe(constraint.as_str()))
        .execute(&fixture.env.pool)
        .await?;
    let pause = fixture.provider.allocate_pause.clone();
    pause.pause_next.store(true, Ordering::SeqCst);
    // A fresh site has no anchor or compatibility DNS zones before this pass.
    assert!(
        !db::network_segment::segment_exists(
            &fixture.env.pool,
            db::network_segment::STATIC_ASSIGNMENTS_SEGMENT_NAME
        )
        .await?
    );
    let (first, attached, native_id, native, zone, domains) = {
        let creation =
            crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks);
        tokio::pin!(creation);
        tokio::select! {
            result = &mut creation => panic!("startup ended before its first provider pause: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
        }
        pause.pause_next.store(true, Ordering::SeqCst);
        pause.resume.notify_one();
        tokio::select! {
            result = &mut creation => panic!("startup ended before its second provider pause: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
        }
        // The next segment is waiting on its provider. The prior segment's full
        // transaction must already be visible to independent database readers.
        let first = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
        assert_eq!(
            first.status.controller_state.value,
            NetworkSegmentControllerState::Ready
        );
        let vpc_id = first
            .config
            .vpc_id
            .expect("the committed Admin segment has a VPC");
        let vpc = db::vpc::find_by(
            &fixture.env.pool,
            db::ObjectColumnFilter::One(db::vpc::IdColumn, &vpc_id),
        )
        .await?
        .remove(0);
        assert_eq!(
            vpc.config.network_virtualization_type,
            carbide_network::virtualization::VpcVirtualizationType::Fnn
        );
        if let Some(expected_id) = explicit_vpc_id {
            assert_eq!(vpc_id, expected_id);
        } else {
            assert_eq!(vpc.metadata.name, "admin");
            assert_eq!(vpc.status.vni, Some(admin_vni as i32));
        }
        assert_eq!(first.prefixes.len(), 1);
        assert_eq!(first.prefixes[0].prefix, networks["a-completed"].prefix);
        assert_eq!(first.prefixes[0].svi_ip, expected_svi);
        assert!(!db::network_segment::segment_exists(&fixture.env.pool, "z-retry").await?);
        assert_eq!(
            db::network_segment::stored_def(&fixture.env.pool, "a-completed").await?,
            Some(networks["a-completed"].clone())
        );
        assert_eq!(
            db::network_segment::stored_def(&fixture.env.pool, "z-retry").await?,
            None
        );
        let attached = receipt(&fixture, first.id, slot).await?;
        assert_eq!(attached.state, AllocationState::Attached);
        let native_pool = if external_pool == VLANID { VNI } else { VLANID };
        let native_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT allocation_id FROM resource_pool_allocations WHERE pool_name = $1 AND owner_type = $2 AND owner_id = $3 AND integrated_resource_id IS NOT NULL",
    ).bind(native_pool).bind(OwnerType::NetworkSegment.to_string()).bind("a-completed").fetch_one(&fixture.env.pool).await?;
        let native = db::resource_pool::allocation::load(&fixture.env.pool, native_id)
            .await?
            .expect("first segment's native allocation");
        assert_eq!(native.state, AllocationState::Attached);
        let zone = db::dns::cidr_to_reverse_zone(first.prefixes[0].prefix)
            .expect("aligned fixture prefix");
        let domains =
            db::dns::domain::find_reverse_zone_by_normalized_name(&fixture.env.pool, &zone).await?;
        assert_eq!(domains.len(), 1);
        let anchor = db::network_segment::static_assignments(&fixture.env.pool).await?;
        assert_eq!(anchor.prefixes.len(), 2);
        for prefix in anchor.prefixes {
            let zone = db::dns::cidr_to_reverse_zone(prefix.prefix).expect("aligned anchor prefix");
            assert_eq!(
                db::dns::domain::find_reverse_zone_by_normalized_name(&fixture.env.pool, &zone)
                    .await?
                    .len(),
                1,
                "{zone}"
            );
        }
        assert_eq!(fixture.provider.local.provisioned_count(), 2);
        assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 2);
        pause.resume.notify_one();
        let error = creation
            .await
            .expect_err("the later segment's DNS write fails");
        assert!(
            format!("{error:?}").contains("test_provider_segment_dns_failure"),
            "{error:?}"
        );
        (first, attached, native_id, native, zone, domains)
    };
    assert_eq!(segment_rows(&fixture, first.id).await?, 1);
    let retained = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    assert_eq!(retained.config.vpc_id, first.config.vpc_id);
    assert_eq!(retained.prefixes[0].svi_ip, expected_svi);
    assert_eq!(receipt(&fixture, first.id, slot).await?, attached);
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "z-retry").await?);
    assert_eq!(
        db::network_segment::stored_def(&fixture.env.pool, "z-retry").await?,
        None
    );
    assert!(
        db::dns::domain::find_reverse_zone_by_normalized_name(&fixture.env.pool, &failed_zone)
            .await?
            .is_empty()
    );
    let native_pool = if external_pool == VLANID { VNI } else { VLANID };
    let native_for_retry =
        "SELECT count(*) FROM resource_pool WHERE name = $1 AND state->>'owner' = 'z-retry'";
    let native_leaks: i64 = sqlx::query_scalar(native_for_retry)
        .bind(native_pool)
        .fetch_one(&fixture.env.pool)
        .await?;
    assert_eq!(
        native_leaks, 0,
        "the failed segment's native sibling must roll back"
    );

    let cancellations: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT allocation_id FROM resource_pool_allocations WHERE pool_name = $1 AND state = 'cancel_requested'",
    ).bind(external_pool).fetch_all(&fixture.env.pool).await?;
    assert_eq!(cancellations.len(), 1);
    fixture
        .remote(external_pool)
        .reconcile(cancellations[0], &fixture.cancel)
        .await?;
    assert_eq!(fixture.provider.local.provisioned_count(), 1);
    sqlx::query("ALTER TABLE domains DROP CONSTRAINT test_provider_segment_dns_failure")
        .execute(&fixture.env.pool)
        .await?;
    fixture.initialize(PoolDefinitionSource::ListenOnly).await?;
    crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks).await?;
    let restarted = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    assert_eq!(restarted.id, first.id);
    assert_eq!(restarted.config.vpc_id, first.config.vpc_id);
    assert_eq!(restarted.prefixes[0].id, first.prefixes[0].id);
    assert_eq!(restarted.prefixes[0].svi_ip, expected_svi);
    assert_eq!(restarted.status.vlan_id, first.status.vlan_id);
    assert_eq!(restarted.status.vni, first.status.vni);
    assert_eq!(receipt(&fixture, first.id, slot).await?, attached);
    assert_eq!(
        db::resource_pool::allocation::load(&fixture.env.pool, native_id).await?,
        Some(native)
    );
    let restarted_domains =
        db::dns::domain::find_reverse_zone_by_normalized_name(&fixture.env.pool, &zone).await?;
    assert_eq!(restarted_domains.len(), 1);
    assert_eq!(restarted_domains[0].id, domains[0].id);
    assert_eq!(
        db::network_segment::all_stored_defs(&fixture.env.pool).await?,
        networks
    );
    assert_eq!(fixture.provider.local.provisioned_count(), 2);
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 3);
    let native_retried: i64 = sqlx::query_scalar(native_for_retry)
        .bind(native_pool)
        .fetch_one(&fixture.env.pool)
        .await?;
    assert_eq!(
        native_retried, 1,
        "the successful retry owns one native allocation"
    );
    if implicit_admin {
        let retried = db::network_segment::find_by_name(&fixture.env.pool, "z-retry").await?;
        assert_eq!(retried.config.vpc_id, first.config.vpc_id);
        assert_eq!(retried.prefixes[0].svi_ip, Some("203.0.113.2".parse()?));
        assert_eq!(
            db::vpc::find_by_vni(&fixture.env.pool, admin_vni as i32)
                .await?
                .len(),
            1
        );
    }
    fixture.stop().await
}

/// An external VLAN failure must leave an earlier committed segment and its assignments usable.
#[crate::sqlx_test]
async fn configured_startup_with_external_vlan_retains_completed_segments(
    database: PgPool,
) -> eyre::Result<()> {
    check_configured_provider_progress(database, VLANID, "vlan_id", 101, false).await
}

/// Enabled Admin FNN selects its implicit VPC and SVI before the next segment,
/// even when a later DNS failure prevents setup's global Admin pass.
#[crate::sqlx_test]
async fn configured_startup_with_external_vni_retains_completed_segments(
    database: PgPool,
) -> eyre::Result<()> {
    check_configured_provider_progress(database, VNI, "vni", 20_001, true).await
}

/// Run configured network seeding on the heap so tests use the normal executor stack.
async fn seed_configured_networks(
    fixture: &RemotePoolFixture,
    networks: &HashMap<String, NetworkDefinition>,
) -> Result<(), crate::CarbideError> {
    Box::pin(crate::db_init::create_initial_networks(
        &fixture.env.api,
        &fixture.env.pool,
        networks,
    ))
    .await?;
    Ok(())
}

/// Create a named FNN VPC so the tests can select it by name and use its actual VNI.
async fn create_admin_target(fixture: &RemotePoolFixture, name: &str) -> eyre::Result<forge::Vpc> {
    Ok(fixture
        .env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .metadata(forge::Metadata {
                    name: name.into(),
                    ..Default::default()
                })
                .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
                .tonic_request(),
        )
        .await?
        .into_inner())
}

/// Insert an unattached Admin as it would appear before FNN enablement. A
/// segment created by startup also has a saved network declaration.
async fn insert_unattached_admin(
    fixture: &RemotePoolFixture,
    name: &str,
    def: &NetworkDefinition,
    save_declaration: bool,
) -> eyre::Result<NetworkSegmentId> {
    let id = NetworkSegmentId::new();
    let mut request = creation_request(id, name);
    request.prefixes[0].prefix = def.prefix.to_string();
    request.prefixes[0].gateway = def.gateway.map(|ip| ip.to_string());
    let mut txn = fixture.env.pool.txn_begin().await?;
    db::network_segment::persist(
        request.try_into()?,
        &mut txn,
        NetworkSegmentControllerState::Ready,
    )
    .await?;
    if save_declaration {
        db::network_segment::insert_network_def(&mut txn, name, id, def).await?;
    }
    txn.commit().await?;
    Ok(id)
}

/// Complete the two deletion steps while startup waits on the provider. The
/// final delete removes the saved network declaration through its foreign key.
async fn finish_admin_deletion(
    fixture: &RemotePoolFixture,
    id: NetworkSegmentId,
) -> eyre::Result<()> {
    fixture
        .env
        .api
        .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
            id: Some(id),
        }))
        .await?;
    let mut txn = fixture.env.pool.txn_begin().await?;
    db::network_segment::final_delete(id, &mut txn).await?;
    txn.commit().await?;
    Ok(())
}

/// Skipped names cannot veto a VPC chosen by an eligible declaration. A retained
/// implicit Admin must then inherit that VPC even when its name sorts first.
#[crate::sqlx_test]
async fn configured_admin_uses_only_attachable_declarations(database: PgPool) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &SEGMENT_POOLS[..1]).await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let target = create_admin_target(&fixture, "site-admin").await?;
    configure_admin_fnn(&mut fixture, target.status.as_ref().unwrap().vni.unwrap());
    let mut networks = configured_networks()?;
    networks.get_mut("z-retry").unwrap().vpc_name = Some("site-admin".into());
    let retained =
        insert_unattached_admin(&fixture, "a-completed", &networks["a-completed"], true).await?;
    let expected = networks.clone();

    // These names have no snapshot: one has two live matches and the other
    // has only a draining match. Neither should nominate its TOML VPC.
    for (name, octet, draining) in [
        ("ambiguous", 2, false),
        ("ambiguous", 3, false),
        ("draining", 4, true),
    ] {
        let mut skipped = networks["z-retry"].clone();
        skipped.prefix = format!("192.0.{octet}.0/24").parse()?;
        skipped.gateway = Some(format!("192.0.{octet}.1").parse()?);
        skipped.vpc_name = Some("unused-vpc".into());
        let id = insert_unattached_admin(&fixture, name, &skipped, false).await?;
        if draining {
            fixture
                .env
                .api
                .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
                    id: Some(id),
                }))
                .await?;
        }
        networks.insert(name.into(), skipped);
    }
    seed_configured_networks(&fixture, &networks).await?;
    let existing = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    let created = db::network_segment::find_by_name(&fixture.env.pool, "z-retry").await?;
    assert_eq!(existing.id, retained);
    assert_eq!(existing.config.vpc_id, target.id);
    assert_eq!(created.config.vpc_id, target.id);
    assert_eq!(
        db::network_segment::all_stored_defs(&fixture.env.pool).await?,
        expected
    );
    fixture.stop().await
}

/// An unsaved Admin row can name the site VPC only after its configuration
/// matches. A rejected declaration must leave the earlier implicit sibling uncreated.
#[crate::sqlx_test]
async fn configured_admin_checks_the_named_segment_before_attaching_its_sibling(
    database: PgPool,
) -> eyre::Result<()> {
    check_named_admin_segment(database, false).await
}

/// A live, unsnapshotted attachment also has to agree with the explicit VPC
/// in TOML before startup can use it for an earlier implicit segment.
#[crate::sqlx_test]
async fn configured_admin_checks_the_attached_vpc_before_attaching_its_sibling(
    database: PgPool,
) -> eyre::Result<()> {
    check_named_admin_segment(database, true).await
}

/// A named Admin candidate must match its declaration before a sibling can inherit its VPC.
async fn check_named_admin_segment(database: PgPool, attached: bool) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &SEGMENT_POOLS[..1]).await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let target = create_admin_target(&fixture, "site-admin").await?;
    configure_admin_fnn(&mut fixture, target.status.as_ref().unwrap().vni.unwrap());
    let mut networks = configured_networks()?;
    networks.get_mut("z-retry").unwrap().vpc_name = Some("site-admin".into());
    let named = &networks["z-retry"];
    let mut request = creation_request(NetworkSegmentId::new(), "z-retry");
    request.subdomain_id = Some(fixture.env.domain.into());
    request.prefixes[0].prefix = named.prefix.to_string();
    request.prefixes[0].gateway = named.gateway.map(|ip| ip.to_string());
    request.prefixes[0].reserve_first = named.reserve_first;
    request.mtu = Some(named.mtu);
    if attached {
        request.vpc_id = target.id;
    }
    fixture
        .env
        .api
        .create_network_segment(Request::new(request))
        .await?;
    let calls = fixture.provider.allocations.load(Ordering::SeqCst);

    // Test the part of each declaration that would otherwise be checked only
    // after its earlier sibling had already committed.
    let mut invalid = networks.clone();
    let edited = invalid.get_mut("z-retry").unwrap();
    if attached {
        create_admin_target(&fixture, "other-admin").await?;
        edited.vpc_name = Some("other-admin".into());
    } else {
        edited.prefix = "203.0.114.0/24".parse()?;
        edited.gateway = Some("203.0.114.1".parse()?);
    }
    let error = seed_configured_networks(&fixture, &invalid)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("does not match the startup declaration"),
        "{error}"
    );
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await?);
    assert!(
        db::network_segment::all_stored_defs(&fixture.env.pool)
            .await?
            .is_empty()
    );
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), calls);

    // Restoring the matching declaration lets both segments use its explicit VPC.
    seed_configured_networks(&fixture, &networks).await?;
    for name in ["a-completed", "z-retry"] {
        let segment = db::network_segment::find_by_name(&fixture.env.pool, name).await?;
        assert_eq!(segment.config.vpc_id, target.id, "{name}");
    }
    fixture.stop().await
}

/// A HostInband declaration uses the segment pools without attaching to the
/// Admin VPC. Seeding this segment must succeed with a legacy Admin VNI of zero.
#[crate::sqlx_test]
async fn configured_host_inband_does_not_require_an_admin_vni(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &SEGMENT_POOLS[..1]).await?;
    configure_admin_fnn(&mut fixture, 0);
    let mut networks = configured_networks()?;
    networks.remove("z-retry");
    networks.get_mut("a-completed").unwrap().segment_type =
        NetworkDefinitionSegmentType::HostInband;
    seed_configured_networks(&fixture, &networks).await?;
    let saved = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    assert_eq!(
        saved.config.segment_type,
        model::network_segment::NetworkSegmentType::HostInband
    );
    assert_eq!(saved.config.vpc_id, None);
    assert!(saved.status.vlan_id.is_some());
    fixture.stop().await
}

/// A saved target can disappear during provider preparation. Both the pending
/// implicit segment and the recreated declaration must use the surviving choice.
#[crate::sqlx_test]
async fn configured_admin_refreshes_target_after_deletion(database: PgPool) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &SEGMENT_POOLS[..1]).await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    create_admin_target(&fixture, "old-target").await?;
    let target = create_admin_target(&fixture, "current-target").await?;
    configure_admin_fnn(&mut fixture, target.status.as_ref().unwrap().vni.unwrap());
    let mut networks = configured_networks()?;
    let mut saved = networks["z-retry"].clone();
    saved.vpc_name = Some("old-target".into());
    let original = insert_unattached_admin(&fixture, "z-retry", &saved, true).await?;
    networks.get_mut("z-retry").unwrap().vpc_name = Some("current-target".into());

    let pause = fixture.provider.allocate_pause.clone();
    pause.pause_next.store(true, Ordering::SeqCst);
    let mut startup = Box::pin(seed_configured_networks(&fixture, &networks));
    tokio::select! {
        result = &mut startup => panic!("startup ended before the first reservation: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
    }
    // Finish deleting the old segment and its snapshot while the first grant
    // is in flight. The live TOML now supplies the target for its replacement.
    finish_admin_deletion(&fixture, original).await?;
    pause.resume.notify_one();
    startup.await?;
    let first = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    let replacement = db::network_segment::find_by_name(&fixture.env.pool, "z-retry").await?;
    assert_ne!(replacement.id, original);
    assert_eq!(first.config.vpc_id, target.id);
    assert_eq!(replacement.config.vpc_id, target.id);
    assert_eq!(
        db::network_segment::all_stored_defs(&fixture.env.pool).await?,
        networks
    );
    fixture.stop().await
}

/// An implicit Admin can commit while a named Admin is draining. Use the
/// replacement's declared VPC now so both segments agree after deletion.
#[crate::sqlx_test]
async fn configured_admin_keeps_the_replacement_target_across_a_drain(
    database: PgPool,
) -> eyre::Result<()> {
    check_unattached_admin_replacement(database, &SEGMENT_POOLS[..1]).await
}

/// The native batch must also consider the pending named target when the
/// draining segment itself has no VPC attachment.
#[crate::sqlx_test]
async fn configured_native_admin_keeps_the_replacement_target_across_a_drain(
    database: PgPool,
) -> eyre::Result<()> {
    check_unattached_admin_replacement(database, &[]).await
}

/// Seed an implicit sibling on each side of the named segment's physical deletion.
async fn check_unattached_admin_replacement(
    database: PgPool,
    pools: &[RemotePool],
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, pools).await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let target = create_admin_target(&fixture, "after-drain").await?;
    configure_admin_fnn(&mut fixture, target.status.as_ref().unwrap().vni.unwrap());
    let mut networks = configured_networks()?;
    let mut old = networks["z-retry"].clone();
    old.vpc_name = Some("retired-target".into());
    let draining = insert_unattached_admin(&fixture, "z-retry", &old, true).await?;
    networks.get_mut("z-retry").unwrap().vpc_name = Some("after-drain".into());
    fixture
        .env
        .api
        .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
            id: Some(draining),
        }))
        .await?;

    // A draining declaration can guide its sibling only once its VPC exists.
    networks.get_mut("z-retry").unwrap().vpc_name = Some("missing-admin".into());
    seed_configured_networks(&fixture, &networks).await?;
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await?);
    networks.get_mut("z-retry").unwrap().vpc_name = Some("after-drain".into());
    // The first segment must be usable before the controller finishes the drain.
    seed_configured_networks(&fixture, &networks).await?;
    let first = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    assert_eq!(first.config.vpc_id, target.id);
    let original = db::network_segment::find_by_name(&fixture.env.pool, "z-retry").await?;
    assert_eq!(original.id, draining);
    assert!(original.is_marked_as_deleted());

    let mut controller = segment_controller(&fixture)?;
    for _ in 0..3 {
        controller.run_single_iteration_ext(false).await;
    }
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "z-retry").await?);
    seed_configured_networks(&fixture, &networks).await?;
    let replacement = db::network_segment::find_by_name(&fixture.env.pool, "z-retry").await?;
    assert_ne!(replacement.id, draining);
    assert_eq!(replacement.config.vpc_id, target.id);
    assert_eq!(
        db::network_segment::all_stored_defs(&fixture.env.pool).await?,
        networks
    );
    fixture.stop().await
}

/// A draining Admin keeps its attachment until deletion. Startup must finish
/// without claiming the old VPC for a replacement that belongs on another VPC.
#[crate::sqlx_test]
async fn configured_admin_defers_a_vpc_change_until_the_old_attachment_drains(
    database: PgPool,
) -> eyre::Result<()> {
    check_admin_vpc_change_during_drain(database, true).await
}

/// Integrated startup commits a whole batch. A deferred Admin must stay out of
/// that batch so the global VPC pass cannot publish a conflicting attachment.
#[crate::sqlx_test]
async fn configured_native_admin_defers_a_vpc_change_until_the_old_attachment_drains(
    database: PgPool,
) -> eyre::Result<()> {
    check_admin_vpc_change_during_drain(database, false).await
}

/// A replacement's missing VPC can wait while its old segment drains. If the
/// last Admin disappears between startup phases, the global pass must still finish.
#[crate::sqlx_test]
async fn configured_native_admin_reports_a_missing_replacement_vpc_after_the_drain(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &[]).await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let target = create_admin_target(&fixture, "old-admin").await?;
    let vni = target.status.unwrap().vni.unwrap();
    configure_admin_fnn(&mut fixture, vni);
    let mut networks = configured_networks()?;
    let sibling = networks.remove("a-completed").unwrap();
    networks.get_mut("z-retry").unwrap().vpc_name = Some("old-admin".into());
    seed_configured_networks(&fixture, &networks).await?;
    let old = db::network_segment::find_by_name(&fixture.env.pool, "z-retry").await?;
    fixture
        .env
        .api
        .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
            id: Some(old.id),
        }))
        .await?;

    networks.insert("a-completed".into(), sibling);
    networks.get_mut("z-retry").unwrap().vpc_name = Some("missing-admin".into());
    seed_configured_networks(&fixture, &networks).await?;
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await?);
    let mut controller = segment_controller(&fixture)?;
    for _ in 0..3 {
        controller.run_single_iteration_ext(false).await;
    }
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "z-retry").await?);
    crate::db_init::create_configured_admin_vpc(&fixture.env.api, Some(vni), Some(&networks))
        .await?;

    // A fresh seed can process the replacement now. The missing VPC is an error,
    // and the earlier implicit sibling rolls back with the rest of the native batch.
    let error = seed_configured_networks(&fixture, &networks)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("no VPC with that name exists"),
        "{error}"
    );
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await?);
    assert_eq!(
        db::vpc::find_by_vni(&fixture.env.pool, vni as i32)
            .await?
            .iter()
            .map(|vpc| vpc.id)
            .collect::<Vec<_>>(),
        [target.id.unwrap()]
    );
    fixture.stop().await
}

/// Integrated adopts a matching live segment before global startup attaches it.
/// Its saved VPC name must not make startup wait for a replacement that does not exist.
#[crate::sqlx_test]
async fn configured_native_admin_completes_an_adopted_segments_first_attachment(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &[]).await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let named = create_admin_target(&fixture, "named-admin").await?;
    let site_vni = 65_000;
    configure_admin_fnn(&mut fixture, site_vni);
    let mut networks = configured_networks()?;
    networks.remove("z-retry");
    let def = networks.get_mut("a-completed").unwrap();
    def.vpc_name = Some("named-admin".into());
    let original = insert_unattached_admin(&fixture, "a-completed", def, false).await?;

    seed_configured_networks(&fixture, &networks).await?;
    let snapshot =
        db::network_segment::stored_def_with_segment_id(&fixture.env.pool, "a-completed")
            .await?
            .unwrap();
    assert_eq!(snapshot.0, original);
    crate::db_init::create_configured_admin_vpc(&fixture.env.api, Some(site_vni), Some(&networks))
        .await?;
    crate::db_init::update_network_segments_svi_ip(&fixture.env.pool).await?;
    let saved = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    let site = db::vpc::find_by_vni(&fixture.env.pool, site_vni as i32).await?;
    assert_eq!(site.len(), 1);
    assert_ne!(Some(site[0].id), named.id);
    assert_eq!(
        (saved.id, saved.config.vpc_id),
        (original, Some(site[0].id))
    );
    assert!(saved.prefixes[0].svi_ip.is_some());
    fixture.stop().await
}

/// With no named replacement, the retiring segment is still the site's VPC identity.
#[crate::sqlx_test]
async fn configured_native_admin_keeps_its_vpc_through_a_vni_change_during_drain(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &[]).await?;
    let old_vni = 65_000;
    let new_vni = 65_001;
    configure_admin_fnn(&mut fixture, old_vni);
    let mut networks = configured_networks()?;
    let loose = networks.remove("z-retry").unwrap();
    seed_configured_networks(&fixture, &networks).await?;
    crate::db_init::create_admin_vpc(&fixture.env.api, Some(old_vni)).await?;
    let old = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    let vpc = old.config.vpc_id.unwrap();
    fixture
        .env
        .api
        .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
            id: Some(old.id),
        }))
        .await?;
    insert_unattached_admin(&fixture, "unattached", &loose, false).await?;

    configure_admin_fnn(&mut fixture, new_vni);
    seed_configured_networks(&fixture, &networks).await?;
    crate::db_init::create_configured_admin_vpc(&fixture.env.api, Some(new_vni), Some(&networks))
        .await?;
    crate::db_init::update_network_segments_svi_ip(&fixture.env.pool).await?;
    let saved = db::network_segment::find_by_name(&fixture.env.pool, "unattached").await?;
    assert_eq!(saved.config.vpc_id, Some(vpc));
    assert!(saved.prefixes[0].svi_ip.is_some());
    let updated = db::vpc::find_by_vni(&fixture.env.pool, new_vni as i32).await?;
    assert_eq!(updated.iter().map(|row| row.id).collect::<Vec<_>>(), [vpc]);
    fixture.stop().await
}

/// While an old attachment drains, a later named declaration can confirm that
/// the same VPC is still intended. The earlier implicit name must join this batch.
#[crate::sqlx_test]
async fn configured_native_batch_reuses_the_retiring_vpc_for_implicit_siblings(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start(database).await?;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let target = create_admin_target(&fixture, "same-admin").await?;
    configure_admin_fnn(&mut fixture, target.status.as_ref().unwrap().vni.unwrap());
    let mut networks = configured_networks()?;
    networks.get_mut("z-retry").unwrap().vpc_name = Some("same-admin".into());
    let mut old = networks["z-retry"].clone();
    old.prefix = "192.0.2.0/24".parse()?;
    old.gateway = Some("192.0.2.1".parse()?);
    seed_configured_networks(&fixture, &HashMap::from([("retiring".into(), old)])).await?;
    let retiring = db::network_segment::find_by_name(&fixture.env.pool, "retiring").await?;
    fixture
        .env
        .api
        .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
            id: Some(retiring.id),
        }))
        .await?;

    // Both new names are absent. The implicit name sorts before the named one.
    seed_configured_networks(&fixture, &networks).await?;
    for name in ["a-completed", "z-retry"] {
        let segment = db::network_segment::find_by_name(&fixture.env.pool, name).await?;
        assert_eq!(segment.config.vpc_id, target.id, "{name}");
    }
    assert!(
        db::network_segment::find_by_name(&fixture.env.pool, "retiring")
            .await?
            .is_marked_as_deleted()
    );
    fixture.stop().await
}

/// Global startup historically accepts a fixed VNI outside the pools on a named Admin VPC.
/// Keep both the VPC update and the existing reservation observable across restart.
#[crate::sqlx_test]
async fn configured_native_admin_preserves_fixed_vni_startup(database: PgPool) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &[]).await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let vpc = create_admin_target(&fixture, "named-admin").await?;
    let id = vpc.id.unwrap();
    let pooled = vpc.status.unwrap().vni.unwrap();
    let fixed = 65_000;
    assert_ne!(pooled, fixed);
    configure_admin_fnn(&mut fixture, fixed);
    let mut networks = configured_networks()?;
    networks.remove("z-retry");
    networks.get_mut("a-completed").unwrap().vpc_name = Some("named-admin".into());
    for _ in 0..2 {
        seed_configured_networks(&fixture, &networks).await?;
        crate::db_init::create_admin_vpc(&fixture.env.api, Some(fixed)).await?;
        let saved = db::vpc::find_by(
            &fixture.env.pool,
            db::ObjectColumnFilter::One(db::vpc::IdColumn, &id),
        )
        .await?
        .remove(0);
        assert_eq!(
            (saved.config.vni, saved.status.vni),
            (Some(fixed as i32), Some(fixed as i32))
        );
        let segment = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
        assert_eq!(segment.config.vpc_id, Some(id));
        let mut txn = fixture.env.pool.txn_begin().await?;
        let owned = crate::handlers::vpc::find_owned_vni(
            &fixture.env.api,
            &mut txn,
            &fixture.env.common_pools.ethernet.pool_external_vpc_vni,
            &id.to_string(),
        )
        .await?
        .expect("old reservation stays attached");
        assert_eq!(*owned.value(), i32::try_from(pooled)?);
        txn.rollback().await?;
    }
    fixture.stop().await
}

/// A replacement with a new name needs the old VPC even if its only segment is draining.
#[crate::sqlx_test]
async fn configured_native_admin_keeps_its_implicit_vpc_during_rename(
    database: PgPool,
) -> eyre::Result<()> {
    check_implicit_admin_rename(database, &[], false).await
}

/// Provider-backed startup makes the same VPC choice when saving its replacement.
#[crate::sqlx_test]
async fn configured_remote_admin_keeps_its_implicit_vpc_during_rename(
    database: PgPool,
) -> eyre::Result<()> {
    check_implicit_admin_rename(database, &SEGMENT_POOLS[..1], false).await
}

/// If the API creates the replacement during provider I/O, its attachment
/// can still be verified against the old Admin VPC observed before deletion.
#[crate::sqlx_test]
async fn configured_remote_admin_adopts_a_winner_on_the_verified_retiring_vpc(
    database: PgPool,
) -> eyre::Result<()> {
    check_implicit_admin_rename(database, &SEGMENT_POOLS[..1], true).await
}

/// Drain the last attachment across startup, then restart with only the replacement name.
async fn check_implicit_admin_rename(
    database: PgPool,
    pools: &[RemotePool],
    api_winner: bool,
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, pools).await?;
    let vni = 65_000;
    configure_admin_fnn(&mut fixture, vni);
    let mut old = configured_networks()?;
    let new = HashMap::from([("replacement".into(), old.remove("z-retry").unwrap())]);
    seed_configured_networks(&fixture, &old).await?;
    crate::db_init::create_admin_vpc(&fixture.env.api, Some(vni)).await?;
    let retiring = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    let vpc = retiring.config.vpc_id.expect("original Admin VPC");
    fixture
        .env
        .api
        .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
            id: Some(retiring.id),
        }))
        .await?;

    // The native batch may also update the existing VPC's VNI during the rename.
    let next_vni = if pools.is_empty() { vni + 1 } else { vni };
    configure_admin_fnn(&mut fixture, next_vni);
    let mut controller = segment_controller(&fixture)?;
    let drain = async {
        for _ in 0..3 {
            controller.run_single_iteration_ext(false).await;
        }
        assert_eq!(segment_rows(&fixture, retiring.id).await?, 0);
        eyre::Ok(())
    };
    let winner = api_winner.then(NetworkSegmentId::new);
    if pools.is_empty() {
        // Delete before the next global pass. Integrated must attach in the seed transaction.
        seed_configured_networks(&fixture, &new).await?;
        drain.await?;
    } else {
        // The last attachment can disappear while the provider is reserving the replacement VLAN.
        let pause = &fixture.provider.allocate_pause;
        pause.pause_next.store(true, Ordering::SeqCst);
        let mut startup = Box::pin(seed_configured_networks(&fixture, &new));
        tokio::select! {
            result = &mut startup => panic!("expected replacement to reach the provider: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
        }
        drain.await?;
        if let Some(id) = winner {
            // Give the provider back the retiring VLAN so both competing requests have capacity.
            let old_vlan = receipt(&fixture, retiring.id, "vlan_id").await?;
            fixture
                .remote(VLANID)
                .reconcile(old_vlan.allocation_id, &fixture.cancel)
                .await?;
            let mut request = creation_request(id, "replacement");
            let def = &new["replacement"];
            request.prefixes[0].prefix = def.prefix.to_string();
            request.prefixes[0].gateway = def.gateway.map(|ip| ip.to_string());
            request.subdomain_id = Some(fixture.env.domain.into());
            request.vpc_id = Some(vpc);
            fixture
                .env
                .api
                .create_network_segment(Request::new(request))
                .await?;
        }
        pause.resume.notify_one();
        startup.await?;
    }
    let replacement = db::network_segment::find_by_name(&fixture.env.pool, "replacement").await?;
    assert_eq!(replacement.config.vpc_id, Some(vpc));
    if let Some(winner) = winner {
        assert_eq!(replacement.id, winner);
        assert_eq!(
            db::network_segment::stored_def_with_segment_id(&fixture.env.pool, "replacement")
                .await?
                .unwrap()
                .0,
            winner
        );
    }
    seed_configured_networks(&fixture, &new).await?;
    crate::db_init::create_admin_vpc(&fixture.env.api, Some(next_vni)).await?;
    let aligned = db::vpc::find_by_vni(&fixture.env.pool, next_vni as i32).await?;
    assert_eq!(aligned.iter().map(|vpc| vpc.id).collect::<Vec<_>>(), [vpc]);
    let restarted = db::network_segment::find_by_name(&fixture.env.pool, "replacement").await?;
    assert_eq!(
        (restarted.id, restarted.config.vpc_id),
        (replacement.id, Some(vpc))
    );
    fixture.stop().await
}

/// Run startup on each side of physical deletion using the selected VLAN backend.
async fn check_admin_vpc_change_during_drain(
    database: PgPool,
    external_vlan: bool,
) -> eyre::Result<()> {
    let pools = if external_vlan {
        &SEGMENT_POOLS[..1]
    } else {
        &[]
    };
    let mut fixture = segment_fixture(database, pools).await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let old = create_admin_target(&fixture, "old-admin").await?;
    let new = create_admin_target(&fixture, "new-admin").await?;
    configure_admin_fnn(&mut fixture, old.status.as_ref().unwrap().vni.unwrap());
    let mut networks = configured_networks()?;
    let implicit = networks.remove("a-completed").unwrap();
    networks.get_mut("z-retry").unwrap().vpc_name = Some("old-admin".into());
    seed_configured_networks(&fixture, &networks).await?;
    let retiring = db::network_segment::find_by_name(&fixture.env.pool, "z-retry").await?;
    let calls = fixture.provider.allocations.load(Ordering::SeqCst);
    fixture
        .env
        .api
        .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
            id: Some(retiring.id),
        }))
        .await?;

    // The pending replacement names the new VPC. Check both an implicit sibling
    // and an explicitly named sibling while the last old attachment still exists.
    let old_vni = old.status.as_ref().unwrap().vni.unwrap();
    let new_vni = new.status.as_ref().unwrap().vni.unwrap();
    let mut loose = implicit.clone();
    loose.prefix = "192.0.2.0/24".parse()?;
    loose.gateway = Some("192.0.2.1".parse()?);
    insert_unattached_admin(&fixture, "unattached", &loose, false).await?;
    networks.get_mut("z-retry").unwrap().vpc_name = Some("new-admin".into());
    // First the draining declaration stands alone. Then a configured sibling can
    // name the target implicitly or explicitly. The existing unconfigured segment
    // must wait in all three cases.
    for sibling in [None, Some(None), Some(Some("new-admin".into()))] {
        if let Some(target) = sibling {
            let mut sibling = implicit.clone();
            sibling.vpc_name = target;
            networks.insert("a-completed".into(), sibling);
        }
        seed_configured_networks(&fixture, &networks).await?;
        // The retiring VPC still owns the configured VNI. Its surviving row
        // cannot appoint itself as the target for the unassigned segment.
        crate::db_init::create_configured_admin_vpc(
            &fixture.env.api,
            Some(old_vni),
            Some(&networks),
        )
        .await?;
        let loose = db::network_segment::find_by_name(&fixture.env.pool, "unattached").await?;
        assert_eq!(loose.config.vpc_id, None);
        assert!(!db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await?);
        let draining = db::network_segment::find_by_name(&fixture.env.pool, "z-retry").await?;
        assert!(draining.is_marked_as_deleted());
        assert_eq!(draining.config.vpc_id, old.id);
        assert_eq!(draining.status.vlan_id, retiring.status.vlan_id);
        assert_eq!(draining.status.vni, retiring.status.vni);
        assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), calls);
    }

    // Complete real deletion and release the old VLAN. The next startup can
    // create both declarations on the new VPC, using the configured pool.
    let mut controller = segment_controller(&fixture)?;
    for _ in 0..3 {
        controller.run_single_iteration_ext(false).await;
    }
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "z-retry").await?);
    if external_vlan {
        let releasing = receipt(&fixture, retiring.id, "vlan_id").await?;
        assert_eq!(releasing.state, AllocationState::ReleaseRequested);
        fixture
            .remote(VLANID)
            .reconcile(releasing.allocation_id, &fixture.cancel)
            .await?;
    }
    configure_admin_fnn(&mut fixture, new_vni);
    // Physical deletion can finish between the two startup phases. Even without
    // the old attachment, the pending named declaration still owns the choice.
    crate::db_init::create_configured_admin_vpc(&fixture.env.api, Some(new_vni), Some(&networks))
        .await?;
    let loose = db::network_segment::find_by_name(&fixture.env.pool, "unattached").await?;
    assert_eq!(loose.config.vpc_id, None);
    networks.get_mut("a-completed").unwrap().vpc_name = None;
    seed_configured_networks(&fixture, &networks).await?;
    crate::db_init::create_configured_admin_vpc(&fixture.env.api, Some(new_vni), Some(&networks))
        .await?;
    let loose = db::network_segment::find_by_name(&fixture.env.pool, "unattached").await?;
    assert_eq!(loose.config.vpc_id, new.id);
    for name in networks.keys() {
        let saved = db::network_segment::find_by_name(&fixture.env.pool, name).await?;
        assert_eq!(saved.config.vpc_id, new.id);
        assert_ne!(saved.id, retiring.id);
    }
    assert_eq!(
        db::network_segment::all_stored_defs(&fixture.env.pool).await?,
        networks
    );
    fixture.stop().await
}

/// A different live Admin segment can establish the site VPC while startup
/// waits. The configured segment can join that VPC when its pooled VNI agrees.
#[crate::sqlx_test]
async fn configured_admin_uses_another_attachment_committed_during_preparation(
    database: PgPool,
) -> eyre::Result<()> {
    check_admin_attachment_during_preparation(database, false).await
}

/// A conflicting attachment can start draining after a VLAN has been issued.
/// Startup must cancel that exact VLAN when it defers the segment at commit.
#[crate::sqlx_test]
async fn configured_admin_cancels_its_prepared_vlan_when_an_attachment_is_draining(
    database: PgPool,
) -> eyre::Result<()> {
    check_admin_attachment_during_preparation(database, true).await
}

/// Change the site's attachments while the provider holds the startup call.
async fn check_admin_attachment_during_preparation(
    database: PgPool,
    drain_other: bool,
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &SEGMENT_POOLS[..1]).await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let target = create_admin_target(&fixture, "site-target").await?;
    configure_admin_fnn(&mut fixture, target.status.as_ref().unwrap().vni.unwrap());
    let mut networks = configured_networks()?;
    networks.remove("z-retry");
    let other_vpc = if drain_other {
        networks.get_mut("a-completed").unwrap().vpc_name = Some("site-target".into());
        create_admin_target(&fixture, "retiring-target").await?
    } else {
        target.clone()
    };
    let other_id = NetworkSegmentId::new();
    let pause = fixture.provider.allocate_pause.clone();
    pause.pause_next.store(true, Ordering::SeqCst);
    let startup_vlan;
    {
        let startup = seed_configured_networks(&fixture, &networks);
        tokio::pin!(startup);
        tokio::select! {
            result = &mut startup => panic!("startup finished before its reservation: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
        }
        startup_vlan = sqlx::query_scalar::<_, uuid::Uuid>(
            "SELECT allocation_id FROM resource_pool_allocations WHERE pool_name = $1 AND state = 'pending'",
        ).bind(VLANID).fetch_one(&fixture.env.pool).await?;
        let mut other = creation_request(other_id, "existing-admin-attachment");
        other.vpc_id = other_vpc.id;
        other.prefixes[0].prefix = "192.0.2.0/24".into();
        other.prefixes[0].gateway = Some("192.0.2.1".into());
        fixture
            .env
            .api
            .create_network_segment(Request::new(other))
            .await?;
        if drain_other {
            fixture
                .env
                .api
                .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
                    id: Some(other_id),
                }))
                .await?;
        }
        pause.resume.notify_one();
        startup.await?;
    }
    let other =
        db::network_segment::find_by_name(&fixture.env.pool, "existing-admin-attachment").await?;
    assert_eq!(other.config.vpc_id, other_vpc.id);
    if drain_other {
        assert!(other.is_marked_as_deleted());
        assert!(!db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await?);
        assert_eq!(
            remote::load(&fixture.env.pool, startup_vlan)
                .await?
                .unwrap()
                .state,
            AllocationState::CancelRequested
        );
        assert_eq!(
            receipt(&fixture, other_id, "vlan_id").await?.state,
            AllocationState::Attached
        );
    } else {
        let saved = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
        assert_eq!(saved.config.vpc_id, target.id);
    }
    fixture.stop().await
}

/// An explicit Admin VPC must be shared even when an implicit declaration's
/// name sorts first. Reject incompatible names before either attachment commits.
#[crate::sqlx_test]
async fn configured_admin_networks_share_the_explicit_vpc(database: PgPool) -> eyre::Result<()> {
    let mut fixture =
        RemotePoolFixture::start_with_values(database, &SEGMENT_POOLS[..1], &[101, 102, 103], None)
            .await?;
    fixture
        .definitions
        .get_mut(VLANID)
        .expect("VLAN definition")
        .ranges[0]
        .end = "104".into();
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let mut admin_vni = 65_000;
    configure_admin_fnn(&mut fixture, admin_vni);
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let target_name = "configured-admin-target";
    let other_name = "other-admin-target";
    let mut target_id = None;
    for name in [target_name, other_name] {
        let vpc = fixture
            .env
            .api
            .create_vpc(
                VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                    .metadata(forge::Metadata {
                        name: name.into(),
                        ..Default::default()
                    })
                    .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
                    .tonic_request(),
            )
            .await?
            .into_inner();
        if name == target_name {
            target_id = vpc.id;
            let selected = db::vpc::find_by(
                &fixture.env.pool,
                db::ObjectColumnFilter::One(db::vpc::IdColumn, &vpc.id.expect("VPC identity")),
            )
            .await?
            .remove(0);
            admin_vni = u32::try_from(selected.status.vni.expect("active VNI"))?;
        }
    }
    let target_id = target_id.expect("configured Admin VPC");
    let mut txn = fixture.env.pool.txn_begin().await?;
    let active = Box::pin(crate::handlers::vpc::find_owned_vni(
        &fixture.env.api,
        &mut txn,
        &fixture.env.common_pools.ethernet.pool_external_vpc_vni,
        &target_id.to_string(),
    ))
    .await?
    .expect("FNN fixture VPC owns its active VNI in the external pool");
    assert_eq!(*active.value(), i32::try_from(admin_vni)?);
    txn.rollback().await?;
    configure_admin_fnn(&mut fixture, admin_vni);
    // A VPC can retain an inactive assignment in the other pool. Pinning its
    // already-aligned active VNI must not reject or rewrite that assignment.
    let pool = &fixture.env.common_pools.ethernet.pool_vpc_vni;
    let selected = fixture
        .env
        .api
        .resource_pool_registry
        .select(&mut fixture.env.api.db_reader(), pool)
        .await?
        .expect("internal VPC pool");
    let inactive = selected
        .prepare_allocation(
            &fixture.env.pool,
            OwnerType::Vpc,
            &target_id.to_string(),
            "vni",
            None,
            &fixture.cancel,
        )
        .await?;
    let mut txn = fixture.env.pool.txn_begin().await?;
    let inactive_vni = inactive.allocate(&mut txn).await?;
    assert_ne!(inactive_vni, i32::try_from(admin_vni)?);
    txn.commit().await?;
    let mut networks = configured_networks()?;
    networks.get_mut("a-completed").unwrap().vpc_name = Some(other_name.into());
    networks.get_mut("z-retry").unwrap().vpc_name = Some(target_name.into());

    // An invalid declaration set must leave neither a segment nor provider work.
    let error = seed_configured_networks(&fixture, &networks)
        .await
        .expect_err("Admin declarations cannot select different VPCs");
    assert!(
        matches!(&error, crate::CarbideError::InvalidArgument(message)
        if message.contains("configured admin segments reference multiple VPCs")),
        "{error:?}"
    );
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 0);
    assert!(
        db::network_segment::all_stored_defs(&fixture.env.pool)
            .await?
            .is_empty()
    );
    for name in networks.keys() {
        assert!(!db::network_segment::segment_exists(&fixture.env.pool, name).await?);
    }

    // Correct the configuration. The earlier name is implicit, while the later
    // name selects the pre-existing VPC instead of a new implicit Admin VPC.
    networks.get_mut("a-completed").unwrap().vpc_name = None;
    let vpc_snapshot = "SELECT jsonb_build_object('vpc', (SELECT to_jsonb(v) FROM vpcs v WHERE id = $1),
        'allocations', (SELECT jsonb_agg(a ORDER BY allocation_id) FROM resource_pool_allocations a WHERE owner_id = $2))";
    let original_vpc: serde_json::Value = sqlx::query_scalar(vpc_snapshot)
        .bind(target_id)
        .bind(target_id.to_string())
        .fetch_one(&fixture.env.pool)
        .await?;
    configure_admin_fnn(&mut fixture, u32::MAX);
    let error = seed_configured_networks(&fixture, &networks)
        .await
        .expect_err("configured VNI must fit the device domain");
    assert!(matches!(error, crate::CarbideError::InvalidArgument(_)));
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 0);
    configure_admin_fnn(&mut fixture, admin_vni);
    let implicit = [("a-completed".to_string(), networks["a-completed"].clone())]
        .into_iter()
        .collect();
    let error = seed_configured_networks(&fixture, &implicit)
        .await
        .expect_err("an unrelated VNI occupant is not an implicit Admin target");
    assert!(
        format!("{error:?}").contains("no admin VPC is attached"),
        "{error:?}"
    );
    assert!(
        db::network_segment::all_stored_defs(&fixture.env.pool)
            .await?
            .is_empty()
    );
    configure_admin_fnn(&mut fixture, 60_002);
    let error = seed_configured_networks(&fixture, &networks)
        .await
        .expect_err("pooled active VNI cannot be silently replaced");
    assert!(
        matches!(error, crate::CarbideError::FailedPrecondition(ref message) if message.contains("owns pooled VNI")),
        "{error:?}"
    );
    let unchanged: serde_json::Value = sqlx::query_scalar(vpc_snapshot)
        .bind(target_id)
        .bind(target_id.to_string())
        .fetch_one(&fixture.env.pool)
        .await?;
    assert_eq!(unchanged, original_vpc);
    assert!(
        db::network_segment::all_stored_defs(&fixture.env.pool)
            .await?
            .is_empty()
    );
    let cancelled: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT allocation_id FROM resource_pool_allocations WHERE state = 'cancel_requested'",
    )
    .fetch_all(&fixture.env.pool)
    .await?;
    for id in cancelled {
        fixture
            .remote(VLANID)
            .reconcile(id, &fixture.cancel)
            .await?;
    }
    configure_admin_fnn(&mut fixture, admin_vni);
    // Model a VPC whose config lost the VNI while its status and pool ownership survived.
    sqlx::query("UPDATE vpcs SET vni=NULL WHERE id=$1")
        .bind(target_id)
        .execute(&fixture.env.pool)
        .await?;
    // Seed the later declaration as an existing Admin segment that still needs
    // attachment. Its saved target must guide the earlier implicit declaration.
    let retained_id = NetworkSegmentId::new();
    let mut request = creation_request(retained_id, "z-retry");
    request.prefixes[0].prefix = "203.0.113.0/24".into();
    request.prefixes[0].gateway = Some("203.0.113.1".into());
    fixture
        .env
        .api
        .create_network_segment(Request::new(request))
        .await?;
    let mut txn = fixture.env.pool.txn_begin().await?;
    db::network_segment::insert_network_def(&mut txn, "z-retry", retained_id, &networks["z-retry"])
        .await?;
    txn.commit().await?;
    seed_configured_networks(&fixture, &networks).await?;
    let mut saved = Vec::new();
    for (name, svi) in [("a-completed", "198.51.100.2"), ("z-retry", "203.0.113.2")] {
        let segment = db::network_segment::find_by_name(&fixture.env.pool, name).await?;
        assert_eq!(segment.config.vpc_id, Some(target_id));
        assert_eq!(segment.prefixes[0].svi_ip, Some(svi.parse()?));
        let receipt = receipt(&fixture, segment.id, "vlan_id").await?;
        assert_eq!(receipt.state, AllocationState::Attached);
        saved.push((name, segment, receipt));
    }
    let admin_vpcs = db::vpc::find_by_vni(&fixture.env.pool, admin_vni as i32).await?;
    assert_eq!(admin_vpcs.len(), 1);
    assert_eq!(admin_vpcs[0].id, target_id);
    assert_eq!(admin_vpcs[0].config.vni, Some(admin_vni as i32));
    assert_eq!(admin_vpcs[0].status.vni, Some(admin_vni as i32));
    crate::db_init::create_admin_vpc(&fixture.env.api, Some(admin_vni)).await?;
    crate::db_init::update_network_segments_svi_ip(&fixture.env.pool).await?;

    fixture.initialize(PoolDefinitionSource::ListenOnly).await?;
    seed_configured_networks(&fixture, &networks).await?;
    crate::db_init::create_admin_vpc(&fixture.env.api, Some(admin_vni)).await?;
    crate::db_init::update_network_segments_svi_ip(&fixture.env.pool).await?;
    for (name, segment, attached) in saved {
        let retained = db::network_segment::find_by_name(&fixture.env.pool, name).await?;
        assert_eq!(retained.id, segment.id);
        assert_eq!(retained.config.vpc_id, segment.config.vpc_id);
        assert_eq!(retained.prefixes[0].svi_ip, segment.prefixes[0].svi_ip);
        assert_eq!(receipt(&fixture, segment.id, "vlan_id").await?, attached);
    }
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 4);
    assert_eq!(
        db::network_segment::all_stored_defs(&fixture.env.pool).await?,
        networks
    );
    let aligned_vpc: serde_json::Value = sqlx::query_scalar(vpc_snapshot)
        .bind(target_id)
        .bind(target_id.to_string())
        .fetch_one(&fixture.env.pool)
        .await?;
    assert_eq!(aligned_vpc["allocations"], original_vpc["allocations"]);
    let mut txn = fixture.env.pool.txn_begin().await?;
    let retained_inactive = Box::pin(crate::handlers::vpc::find_owned_vni(
        &fixture.env.api,
        &mut txn,
        &fixture.env.common_pools.ethernet.pool_vpc_vni,
        &target_id.to_string(),
    ))
    .await?
    .expect("original inactive VNI remains owned");
    assert_eq!(*retained_inactive.value(), inactive_vni);
    txn.rollback().await?;

    // Retained edits cannot choose a new target for a genuinely new implicit
    // declaration. Their saved attachments and definitions remain authoritative.
    let stored = db::network_segment::all_stored_defs(&fixture.env.pool).await?;
    networks.get_mut("z-retry").unwrap().vpc_name = Some(other_name.into());
    let mut next = networks["z-retry"].clone();
    next.prefix = "192.0.2.0/24".parse()?;
    next.gateway = Some("192.0.2.1".parse()?);
    next.vpc_name = None;
    networks.insert("zz-new".into(), next.clone());
    let calls = fixture.provider.allocations.load(Ordering::SeqCst);
    seed_configured_networks(&fixture, &networks).await?;
    let added = db::network_segment::find_by_name(&fixture.env.pool, "zz-new").await?;
    assert_eq!(added.config.vpc_id, Some(target_id));
    assert_eq!(added.prefixes[0].svi_ip, Some("192.0.2.2".parse()?));
    let mut expected_stored = stored;
    expected_stored.insert("zz-new".into(), next.clone());
    assert_eq!(
        db::network_segment::all_stored_defs(&fixture.env.pool).await?,
        expected_stored
    );
    assert_eq!(
        fixture.provider.allocations.load(Ordering::SeqCst),
        calls + 1
    );

    // An explicit target on another new declaration is a real conflict. Reject
    // it before dispatch while preserving the already completed implicit one.
    next.prefix = "192.0.3.0/24".parse()?;
    next.gateway = Some("192.0.3.1".parse()?);
    next.vpc_name = Some(other_name.into());
    networks.insert("zzz-conflict".into(), next);
    let added_receipt = receipt(&fixture, added.id, "vlan_id").await?;
    let error = seed_configured_networks(&fixture, &networks)
        .await
        .expect_err("new attachment must agree with the retained Admin target");
    assert!(
        matches!(error, crate::CarbideError::InvalidArgument(ref message) if message.contains("conflicts with an attached admin VPC")),
        "{error:?}"
    );
    assert_eq!(
        db::network_segment::all_stored_defs(&fixture.env.pool).await?,
        expected_stored
    );
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "zzz-conflict").await?);
    assert_eq!(
        fixture.provider.allocations.load(Ordering::SeqCst),
        calls + 1
    );
    assert_eq!(receipt(&fixture, added.id, "vlan_id").await?, added_receipt);
    let retained: serde_json::Value = sqlx::query_scalar(vpc_snapshot)
        .bind(target_id)
        .bind(target_id.to_string())
        .fetch_one(&fixture.env.pool)
        .await?;
    assert_eq!(retained, aligned_vpc);
    fixture.stop().await
}

/// A matching unsaved HostInband segment still needs a VPC that supports that segment type.
#[crate::sqlx_test]
async fn configured_adoption_rechecks_the_named_vpc_capabilities(
    database: PgPool,
) -> eyre::Result<()> {
    let fixture = segment_fixture(database, &SEGMENT_POOLS[..1]).await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let vpc = fixture
        .env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .metadata(forge::Metadata {
                    name: "host-net".into(),
                    ..Default::default()
                })
                .network_virtualization_type(forge::VpcVirtualizationType::Flat as i32)
                .tonic_request(),
        )
        .await?
        .into_inner();
    let mut networks = configured_networks()?;
    networks.remove("z-retry");
    let name = "a-completed";
    let def = networks.get_mut(name).unwrap();
    def.segment_type = NetworkDefinitionSegmentType::HostInband;
    def.vpc_name = Some("host-net".into());
    let id = NetworkSegmentId::new();
    let mut request = creation_request(id, name);
    request.segment_type = forge::NetworkSegmentType::HostInband as i32;
    request.vpc_id = vpc.id;
    request.subdomain_id = Some(fixture.env.domain.into());
    fixture
        .env
        .api
        .create_network_segment(Request::new(request))
        .await?;
    let vlan = receipt(&fixture, id, "vlan_id").await?;

    // The segment's fields still match TOML after the VPC changes type.
    fixture
        .env
        .api
        .update_vpc_virtualization(Request::new(forge::VpcUpdateVirtualizationRequest {
            id: vpc.id,
            network_virtualization_type: Some(
                forge::VpcVirtualizationType::EthernetVirtualizer as i32,
            ),
            ..Default::default()
        }))
        .await?;
    let error = tonic::Status::from(
        seed_configured_networks(&fixture, &networks)
            .await
            .expect_err("unsupported HostInband adoption"),
    );
    assert_eq!(error.code(), Code::InvalidArgument, "{error}");
    assert!(error.message().contains("do not support"), "{error}");
    assert!(
        db::network_segment::stored_def(&fixture.env.pool, name)
            .await?
            .is_none()
    );
    assert_eq!(receipt(&fixture, id, "vlan_id").await?, vlan);
    fixture.stop().await
}

/// A site's first independently committed segment must pass the same retained
/// routing check as a full startup. Same-VPC parent and child prefixes are valid.
#[crate::sqlx_test]
async fn configured_segment_rejects_a_cross_vpc_parent_before_commit(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture =
        RemotePoolFixture::start_with_values(database, &SEGMENT_POOLS[..1], &[101, 102], None)
            .await?;
    std::sync::Arc::make_mut(&mut fixture.env.config).tenant_prefix_overlap_enabled = true;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let mut networks = configured_networks()?;
    for (name, vpc_name, prefix, gateway) in [
        ("a-completed", "parent", "192.0.4.0/26", "192.0.4.1"),
        ("z-retry", "other", "192.0.4.64/26", "192.0.4.65"),
    ] {
        let vpc = fixture
            .env
            .api
            .create_vpc(
                VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                    .metadata(forge::Metadata {
                        name: vpc_name.into(),
                        ..Default::default()
                    })
                    .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
                    .tonic_request(),
            )
            .await?
            .into_inner();
        let network = networks.get_mut(name).expect("configured segment");
        network.vpc_name = Some(vpc_name.into());
        network.prefix = prefix.parse()?;
        network.gateway = Some(gateway.parse()?);
        if name == "a-completed" {
            // The saved global parent belongs to the first VPC. Both configured
            // prefixes fit inside it, but only that VPC may use its addresses.
            fixture
                .env
                .api
                .create_vpc_prefix(Request::new(forge::VpcPrefixCreationRequest {
                    vpc_id: vpc.id,
                    config: Some(forge::VpcPrefixConfig {
                        prefix: "192.0.4.0/24".into(),
                    }),
                    metadata: Some(forge::Metadata {
                        name: "parent-prefix".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))
                .await?;
        }
    }
    let error =
        crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks)
            .await
            .expect_err("the second VPC cannot use the first VPC's parent");
    let status = tonic::Status::from(error);
    assert_eq!(status.code(), Code::InvalidArgument, "{status}");
    assert!(status.message().contains("overlap"), "{status}");
    assert!(db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await?);
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "z-retry").await?);
    assert!(
        db::network_segment::stored_def(&fixture.env.pool, "z-retry")
            .await?
            .is_none()
    );
    let earlier = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    let retained = receipt(&fixture, earlier.id, "vlan_id").await?;
    let failed: uuid::Uuid = sqlx::query_scalar("SELECT allocation_id FROM resource_pool_allocations WHERE pool_name = $1 AND state = 'cancel_requested'")
        .bind(VLANID).fetch_one(&fixture.env.pool).await?;
    fixture
        .remote(VLANID)
        .reconcile(failed, &fixture.cancel)
        .await?;
    assert_eq!(
        remote::load(&fixture.env.pool, failed)
            .await?
            .unwrap()
            .state,
        AllocationState::Cancelled
    );
    assert_eq!(fixture.provider.local.provisioned_count(), 1);

    // A disabled overlap check accepts this legacy global parent with either backend.
    // The next startup must keep the first segment's assignment and acquire a new one for the second.
    Arc::make_mut(&mut fixture.env.config).tenant_prefix_overlap_enabled = false;
    fixture.initialize(PoolDefinitionSource::ListenOnly).await?;
    seed_configured_networks(&fixture, &networks).await?;
    let later = db::network_segment::find_by_name(&fixture.env.pool, "z-retry").await?;
    let retry = receipt(&fixture, later.id, "vlan_id").await?;
    assert_eq!(retry.state, AllocationState::Attached);
    assert_ne!(retry.allocation_id, failed);
    assert_eq!(receipt(&fixture, earlier.id, "vlan_id").await?, retained);
    fixture.stop().await
}

/// Overlapping startups share one configured-name lease, so capacity for one
/// segment is enough and the second caller observes the first caller's commit.
#[crate::sqlx_test]
async fn configured_startups_share_one_provider_reservation(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, check_overlapping_startups).await
}

/// Pause one startup while the second acquires the same configured-name lease.
async fn check_overlapping_startups(database: PgPool) -> eyre::Result<()> {
    let mut fixture =
        RemotePoolFixture::start_with_values(database, &SEGMENT_POOLS[..1], &[101], None).await?;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let mut networks = configured_networks()?;
    networks.remove("z-retry");
    let pause = fixture.provider.allocate_pause.clone();
    pause.pause_next.store(true, Ordering::SeqCst);
    {
        let mut first = Box::pin(crate::db_init::create_initial_networks(
            &fixture.env.api,
            &fixture.env.pool,
            &networks,
        ));
        tokio::select! {
            result = &mut first => panic!("first startup ended before provider pause: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
        }
        // Hold the lease row briefly so PostgreSQL can show the second caller
        // attempting acquisition while the first still owns the provider grant.
        let mut blocker = fixture.env.pool.txn_begin().await?;
        let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await?;
        let held_key: String = sqlx::query_scalar(
            "SELECT work_key FROM work_locks WHERE work_key = 'initial-network-segment:a-completed' FOR UPDATE",
        ).fetch_one(&mut *blocker).await?;
        assert_eq!(held_key, "initial-network-segment:a-completed");
        let mut second = Box::pin(crate::db_init::create_initial_networks(
            &fixture.env.api,
            &fixture.env.pool,
            &networks,
        ));
        tokio::select! {
            result = &mut first => panic!("first startup escaped its provider pause: {result:?}"),
            result = &mut second => panic!("second startup did not wait for the configured name: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), wait_for_blocked_queries(&fixture.env.pool, blocker_pid, "INSERT INTO work_locks", 1)) => { result?; },
        }
        assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.provider.local.provisioned_count(), 1);
        assert!(!db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await?);
        blocker.commit().await?;
        pause.resume.notify_one();
        let (first, second) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(first, second)
        })
        .await?;
        first?;
        second?;
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM network_segments WHERE name = 'a-completed'")
            .fetch_one(&fixture.env.pool)
            .await?;
    assert_eq!(count, 1);
    let saved = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    assert_eq!(
        receipt(&fixture, saved.id, "vlan_id").await?.state,
        AllocationState::Attached
    );
    assert_eq!(
        db::network_segment::all_stored_defs(&fixture.env.pool).await?,
        networks
    );
    let zone =
        db::dns::cidr_to_reverse_zone(saved.prefixes[0].prefix).expect("aligned fixture prefix");
    assert_eq!(
        db::dns::domain::find_reverse_zone_by_normalized_name(&fixture.env.pool, &zone)
            .await?
            .len(),
        1
    );
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.provider.local.provisioned_count(), 1);
    fixture.stop().await
}

/// A replica that lost the configured-name lease must cancel its grant even if the provider call succeeded.
#[crate::sqlx_test]
async fn configured_segment_rechecks_the_name_lease_before_saving(
    database: PgPool,
) -> eyre::Result<()> {
    let fixture = segment_fixture(database, &SEGMENT_POOLS[..1]).await?;
    let api = fixture.env.api.clone();
    let pool = &api.database_connection;
    let mut networks = configured_networks()?;
    networks.remove("z-retry");
    let pause = fixture.provider.allocate_pause.clone();
    pause.pause_next.store(true, Ordering::SeqCst);
    let seeding = crate::db_init::create_initial_networks(&api, pool, &networks);
    tokio::pin!(seeding);
    tokio::select! {
        result = &mut seeding => panic!("startup ended before provider pause: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
    }
    let request_id: uuid::Uuid = sqlx::query_scalar("SELECT allocation_id FROM resource_pool_allocations WHERE pool_name = $1 AND state = 'pending'")
        .bind(VLANID).fetch_one(pool).await?;
    // Change the worker ID and expire the row together so the original heartbeat
    // cannot refresh it before the replacement acquires the key.
    let key = "initial-network-segment:a-completed";
    let expired = sqlx::query(
        "UPDATE work_locks SET worker_id = DEFAULT, last_keepalive = now() - interval '1 hour' WHERE work_key = $1",
    )
    .bind(key)
    .execute(pool)
    .await?;
    assert_eq!(expired.rows_affected(), 1);
    let replacement = api
        .work_lock_manager_handle
        .try_acquire_lock(key.to_owned())
        .await?;
    pause.resume.notify_one();
    let error = tonic::Status::from(seeding.await.expect_err("the old lease cannot commit"));
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(
        error.message().contains("work lock is no longer held"),
        "{error}"
    );
    assert!(!db::network_segment::segment_exists(pool, "a-completed").await?);
    assert!(
        db::network_segment::stored_def(pool, "a-completed")
            .await?
            .is_none()
    );
    assert_eq!(
        remote::load(pool, request_id).await?.unwrap().state,
        AllocationState::CancelRequested
    );
    drop(replacement);
    fixture
        .remote(VLANID)
        .reconcile(request_id, &fixture.cancel)
        .await?;
    crate::db_init::create_initial_networks(&api, pool, &networks).await?;
    let segment = db::network_segment::find_by_name(pool, "a-completed").await?;
    assert_eq!(db::network_segment::all_stored_defs(pool).await?, networks);
    let winner = receipt(&fixture, segment.id, "vlan_id").await?;
    assert_ne!(winner.allocation_id, request_id);
    assert_eq!(winner.state, AllocationState::Attached);
    assert_eq!(
        remote::load(pool, request_id).await?.unwrap().state,
        AllocationState::Cancelled
    );
    assert_eq!(fixture.provider.local.provisioned_count(), 1);
    fixture.stop().await
}

/// An API writer does not take the configured-name lease. If it wins during
/// provider preparation, the seeder must cancel only its unused reservation.
#[crate::sqlx_test]
async fn configured_startup_cancels_its_grant_after_api_writer_wins(
    database: PgPool,
) -> eyre::Result<()> {
    check_configured_startup_api_winner(database, ApiWinner::Matching).await
}

/// A same-name API winner with another prefix cannot become the configured
/// declaration or gain its snapshot during the provider preparation gap.
#[crate::sqlx_test]
async fn configured_startup_rejects_a_different_api_winner(database: PgPool) -> eyre::Result<()> {
    check_configured_startup_api_winner(database, ApiWinner::DifferentPrefix).await
}

/// A segment without the selected forward domain cannot supply DNS for the declaration.
#[crate::sqlx_test]
async fn configured_startup_rejects_an_api_winner_without_a_domain(
    database: PgPool,
) -> eyre::Result<()> {
    check_configured_startup_api_winner(database, ApiWinner::MissingDomain).await
}

/// A segment assigned to a different forward domain keeps its original assignment.
#[crate::sqlx_test]
async fn configured_startup_rejects_an_api_winner_in_another_domain(
    database: PgPool,
) -> eyre::Result<()> {
    check_configured_startup_api_winner(database, ApiWinner::DifferentDomain).await
}

/// A racing segment cannot select a tenant VPC on behalf of an implicit Admin declaration.
#[crate::sqlx_test]
async fn configured_startup_rejects_a_tenant_vpc_selected_by_its_api_winner(
    database: PgPool,
) -> eyre::Result<()> {
    check_configured_startup_api_winner(database, ApiWinner::ForeignAdminVpc).await
}

/// A racing segment cannot vouch for its own tenant VPC after the only
/// declaration that named that VPC was deleted during preparation.
#[crate::sqlx_test]
async fn configured_startup_rejects_winner_after_its_target_disappears(
    database: PgPool,
) -> eyre::Result<()> {
    check_configured_startup_api_winner(database, ApiWinner::DeletedAdminTarget).await
}

/// A draining winner keeps its declaration unsaved and leaves the seeder's unused grant recoverable.
#[crate::sqlx_test]
async fn configured_startup_defers_a_deleted_seed_after_cancelling_its_grant(
    database: PgPool,
) -> eyre::Result<()> {
    check_configured_startup_api_winner(database, ApiWinner::Deleted).await
}

/// Two live segments with the same name cannot identify the owner of a configured declaration.
#[crate::sqlx_test]
async fn configured_startup_rejects_ambiguous_api_winners(database: PgPool) -> eyre::Result<()> {
    check_configured_startup_api_winner(database, ApiWinner::Ambiguous).await
}

/// Resolve the VPC name again after provider work so adoption uses the current attachment.
#[crate::sqlx_test]
async fn configured_startup_resolves_a_renamed_vpc_for_its_winner(
    database: PgPool,
) -> eyre::Result<()> {
    check_configured_startup_api_winner(database, ApiWinner::CurrentVpc).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApiWinner {
    Matching,
    DifferentPrefix,
    DifferentDomain,
    MissingDomain,
    // Only the competing segment points at the tenant VPC.
    ForeignAdminVpc,
    // A saved declaration selected that VPC at preflight but disappears before attachment.
    DeletedAdminTarget,
    Deleted,
    Ambiguous,
    CurrentVpc,
}

/// Commit an API segment while startup is waiting, then inspect both the winner and the unused grant.
async fn check_configured_startup_api_winner(
    database: PgPool,
    case: ApiWinner,
) -> eyre::Result<()> {
    let mut fixture =
        RemotePoolFixture::start_with_values(database, &SEGMENT_POOLS[..1], &[101, 102, 103], None)
            .await?;
    fixture
        .definitions
        .get_mut(VLANID)
        .expect("VLAN definition")
        .ranges[0]
        .end = "104".into();
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    if case == ApiWinner::Matching {
        configure_admin_fnn(&mut fixture, 65_000);
    }
    let foreign_vpc_snapshot = if matches!(
        case,
        ApiWinner::ForeignAdminVpc | ApiWinner::DeletedAdminTarget
    ) {
        create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
        let vpc = fixture
            .env
            .api
            .create_vpc(
                VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                    .metadata(forge::Metadata {
                        name: "api-winner-tenant-vpc".into(),
                        ..Default::default()
                    })
                    .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
                    .tonic_request(),
            )
            .await?
            .into_inner();
        let id = vpc.id.expect("tenant VPC identity");
        let tenant_vpc = db::vpc::find_by(
            &fixture.env.pool,
            db::ObjectColumnFilter::One(db::vpc::IdColumn, &id),
        )
        .await?
        .remove(0);
        // Use the VNI the allocator selected. The racing Admin segment will attach
        // to this VPC after preflight has found no existing Admin attachment.
        configure_admin_fnn(
            &mut fixture,
            u32::try_from(tenant_vpc.status.vni.expect("active VNI"))?,
        );
        assert_eq!(
            tenant_vpc.config.tenant_organization_id,
            FIXTURE_TENANT_ORG_ID
        );
        let snapshot: serde_json::Value = sqlx::query_scalar(
            "SELECT jsonb_build_object(
                'vpc', (SELECT to_jsonb(v) FROM vpcs v WHERE id = $1),
                'allocations', (SELECT jsonb_agg(a ORDER BY allocation_id)
                    FROM resource_pool_allocations a WHERE owner_id = $2))",
        )
        .bind(id)
        .bind(id.to_string())
        .fetch_one(&fixture.env.pool)
        .await?;
        Some((id, snapshot))
    } else {
        None
    };
    let mut networks = configured_networks()?;
    if case == ApiWinner::Matching {
        // PostgreSQL stores the canonical CIDR even if TOML includes host bits.
        networks.get_mut("a-completed").unwrap().prefix = "198.51.100.7/24".parse()?;
        let later = networks.get_mut("z-retry").unwrap();
        later.prefix = "198.51.100.128/25".parse()?;
        later.gateway = Some("198.51.100.129".parse()?);
    } else if case != ApiWinner::DeletedAdminTarget {
        networks.remove("z-retry");
    }
    let saved_target = if case == ApiWinner::DeletedAdminTarget {
        let mut saved = networks["z-retry"].clone();
        saved.vpc_name = Some("api-winner-tenant-vpc".into());
        Some(insert_unattached_admin(&fixture, "z-retry", &saved, true).await?)
    } else {
        None
    };
    let mut vpc_ids = Vec::new();
    if case == ApiWinner::CurrentVpc {
        create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
        for name in ["winner-current", "winner-next"] {
            let vpc = fixture
                .env
                .api
                .create_vpc(
                    VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                        .metadata(forge::Metadata {
                            name: name.into(),
                            ..Default::default()
                        })
                        .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
                        .tonic_request(),
                )
                .await?
                .into_inner();
            vpc_ids.push(vpc.id.expect("VPC identity"));
        }
        networks.get_mut("a-completed").unwrap().vpc_name = Some("winner-current".into());
    }
    let pause = fixture.provider.allocate_pause.clone();
    pause.pause_next.store(true, Ordering::SeqCst);
    let winner_id = NetworkSegmentId::new();
    let mut peer = None;
    let mut winner_domain = None;
    let (losing_id, winner_vlan) = {
        // Keep the startup future on the heap while this test also drives a second API request.
        let mut startup = Box::pin(crate::db_init::create_initial_networks(
            &fixture.env.api,
            &fixture.env.pool,
            &networks,
        ));
        tokio::select! {
            result = &mut startup => panic!("seeder ended before its grant: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
        }
        let losing_owner: String = sqlx::query_scalar(
            "SELECT owner_id FROM resource_pool_allocations WHERE pool_name = $1 AND state = 'pending'",
        )
        .bind(VLANID)
        .fetch_one(&fixture.env.pool)
        .await?;
        let losing_id: NetworkSegmentId = losing_owner.parse()?;

        // The public create can commit while startup waits for its provider.
        let mut request = creation_request(winner_id, "a-completed");
        if case != ApiWinner::MissingDomain {
            request.subdomain_id = Some(fixture.env.domain.into());
        }
        if case == ApiWinner::DifferentPrefix {
            request.prefixes[0].prefix = "192.0.2.0/24".into();
            request.prefixes[0].gateway = Some("192.0.2.1".into());
        }
        if case == ApiWinner::DifferentDomain {
            // Startup already selected the fixture forward domain. Creating
            // this one earlier would merely make initial selection ambiguous.
            let domain = fixture
                .env
                .api
                .create_domain(Request::new(rpc::protos::dns::CreateDomainRequest {
                    name: "api-winner.example".into(),
                    default_ttl: None,
                }))
                .await?
                .into_inner()
                .id
                .map(carbide_uuid::domain::DomainId::try_from)
                .transpose()?
                .expect("second forward domain");
            request.subdomain_id = Some(domain);
            winner_domain = Some(domain);
        }
        if let Some((id, _)) = &foreign_vpc_snapshot {
            request.vpc_id = Some(*id);
        }
        if case == ApiWinner::CurrentVpc {
            let mut txn = fixture.env.pool.txn_begin().await?;
            sqlx::query("UPDATE vpcs SET name = CASE WHEN id=$1 THEN 'winner-old' ELSE 'winner-current' END WHERE id=ANY($2)")
                .bind(vpc_ids[0]).bind(&vpc_ids).execute(&mut *txn).await?;
            txn.commit().await?;
            request.vpc_id = Some(vpc_ids[1]);
        }
        let api_creation = fixture
            .env
            .api
            .create_network_segment(Request::new(request));
        let winner = tokio::time::timeout(Duration::from_secs(5), api_creation)
            .await??
            .into_inner();
        assert_eq!(winner.id, Some(winner_id));
        let winner_vlan = receipt(&fixture, winner_id, "vlan_id").await?;
        assert_eq!(winner_vlan.state, AllocationState::Attached);
        if case == ApiWinner::Matching {
            // Remove the API-created zone so adoption has to restore it itself.
            let zone = db::dns::cidr_to_reverse_zone("198.51.100.0/24".parse()?).unwrap();
            assert_eq!(
                sqlx::query("DELETE FROM domains WHERE name = $1")
                    .bind(zone)
                    .execute(&fixture.env.pool)
                    .await?
                    .rows_affected(),
                1
            );
        }
        if case == ApiWinner::Deleted {
            fixture
                .env
                .api
                .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
                    id: Some(winner_id),
                }))
                .await?;
        }
        if case == ApiWinner::Ambiguous {
            let id = NetworkSegmentId::new();
            let mut request = creation_request(id, "a-completed");
            request.prefixes[0].prefix = "192.0.2.0/24".into();
            request.prefixes[0].gateway = Some("192.0.2.1".into());
            fixture
                .env
                .api
                .create_network_segment(Request::new(request))
                .await?;
            peer = Some((id, receipt(&fixture, id, "vlan_id").await?));
        }
        if let Some(id) = saved_target {
            finish_admin_deletion(&fixture, id).await?;
        }
        pause.resume.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(5), startup).await?;
        match case {
            ApiWinner::CurrentVpc | ApiWinner::Deleted => assert!(result?),
            ApiWinner::Matching => assert!(
                matches!(result, Err(crate::CarbideError::InvalidArgument(ref message)) if message.contains("overlap")),
                "{result:?}"
            ),
            _ => assert!(
                matches!(result, Err(crate::CarbideError::FailedPrecondition(_))),
                "{result:?}"
            ),
        }
        (losing_id, winner_vlan)
    };

    let losing_vlan = receipt(&fixture, losing_id, "vlan_id").await?;
    assert_eq!(losing_vlan.state, AllocationState::CancelRequested);
    let AllocationSource::Remote {
        result: Some(AllocationResult::Allocated(grant)),
        ..
    } = &losing_vlan.source
    else {
        panic!("expected the losing seeder's provider grant: {losing_vlan:?}");
    };
    assert!(fixture.provider.local.is_provisioned(&grant.allocation_id));
    fixture
        .remote(VLANID)
        .reconcile(losing_vlan.allocation_id, &fixture.cancel)
        .await?;
    assert_eq!(
        receipt(&fixture, losing_id, "vlan_id").await?.state,
        AllocationState::Cancelled
    );
    assert!(!fixture.provider.local.is_provisioned(&grant.allocation_id));

    // Recovery must leave the winning segment and its reservation intact.
    let configured_id: Option<NetworkSegmentId> =
        sqlx::query_scalar("SELECT segment_id FROM network_def WHERE name = 'a-completed'")
            .fetch_optional(&fixture.env.pool)
            .await?;
    assert_eq!(
        configured_id,
        matches!(case, ApiWinner::Matching | ApiWinner::CurrentVpc).then_some(winner_id)
    );
    let winner = db::network_segment::find_by(
        &mut fixture.env.api.db_reader(),
        db::ObjectColumnFilter::One(db::network_segment::IdColumn, &winner_id),
        Default::default(),
    )
    .await?
    .remove(0);
    assert_eq!(winner.id, winner_id);
    if let Some(domain) = winner_domain {
        assert_eq!(winner.config.subdomain_id, Some(domain));
    }
    if let Some((id, snapshot)) = foreign_vpc_snapshot {
        assert_eq!(winner.config.vpc_id, Some(id));
        let retained: serde_json::Value = sqlx::query_scalar(
            "SELECT jsonb_build_object(
                'vpc', (SELECT to_jsonb(v) FROM vpcs v WHERE id = $1),
                'allocations', (SELECT jsonb_agg(a ORDER BY allocation_id)
                    FROM resource_pool_allocations a WHERE owner_id = $2))",
        )
        .bind(id)
        .bind(id.to_string())
        .fetch_one(&fixture.env.pool)
        .await?;
        assert_eq!(retained, snapshot);
    }
    assert_eq!(
        winner.prefixes[0].prefix.to_string(),
        if case == ApiWinner::DifferentPrefix {
            "192.0.2.0/24"
        } else {
            "198.51.100.0/24"
        }
    );
    assert_eq!(segment_rows(&fixture, losing_id).await?, 0);
    assert_eq!(receipt(&fixture, winner_id, "vlan_id").await?, winner_vlan);
    if let Some((id, allocation)) = peer {
        assert_eq!(receipt(&fixture, id, "vlan_id").await?, allocation);
    }
    if case == ApiWinner::Deleted {
        assert!(winner.is_marked_as_deleted());
        let snapshot = "SELECT jsonb_build_object(
            'segment', (SELECT to_jsonb(s) FROM network_segments s WHERE id = $1),
            'prefixes', (SELECT jsonb_agg(p ORDER BY id) FROM network_prefixes p WHERE segment_id = $1))";
        let draining: serde_json::Value = sqlx::query_scalar(snapshot)
            .bind(winner_id)
            .fetch_one(&fixture.env.pool)
            .await?;
        let calls = fixture.provider.allocations.load(Ordering::SeqCst);
        crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks)
            .await?;
        let after_restart: serde_json::Value = sqlx::query_scalar(snapshot)
            .bind(winner_id)
            .fetch_one(&fixture.env.pool)
            .await?;
        assert_eq!(after_restart, draining);
        assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), calls);
        assert_eq!(receipt(&fixture, winner_id, "vlan_id").await?, winner_vlan);
        assert!(
            db::network_segment::stored_def(&fixture.env.pool, "a-completed")
                .await?
                .is_none()
        );
    }
    if case == ApiWinner::CurrentVpc {
        assert_eq!(winner.config.vpc_id, Some(vpc_ids[1]));
    }
    if matches!(
        case,
        ApiWinner::DifferentPrefix
            | ApiWinner::MissingDomain
            | ApiWinner::ForeignAdminVpc
            | ApiWinner::DeletedAdminTarget
    ) {
        // The provider call and the first invocation are over. A fresh startup
        // must reject the same row based solely on the declaration and database.
        let error = seed_configured_networks(&fixture, &networks)
            .await
            .unwrap_err();
        assert!(
            matches!(error, crate::CarbideError::FailedPrecondition(ref reason)
            if reason.contains("does not match the startup declaration")),
            "{error}"
        );
        assert!(
            db::network_segment::stored_def(&fixture.env.pool, "a-completed")
                .await?
                .is_none()
        );
        assert_eq!(receipt(&fixture, winner_id, "vlan_id").await?, winner_vlan);
    }
    if case == ApiWinner::Matching {
        let anchor = db::network_segment::static_assignments(&fixture.env.pool).await?;
        assert_eq!(anchor.prefixes.len(), 2);
        for prefix in winner.prefixes.iter().chain(&anchor.prefixes) {
            let zone = db::dns::cidr_to_reverse_zone(prefix.prefix).unwrap();
            assert_eq!(
                db::dns::domain::find_reverse_zone_by_normalized_name(&fixture.env.pool, &zone)
                    .await?
                    .len(),
                1,
                "{zone}"
            );
        }
        assert!(winner.config.vpc_id.is_some());
        assert_eq!(winner.prefixes[0].svi_ip, Some("198.51.100.2".parse()?));
        assert!(!db::network_segment::segment_exists(&fixture.env.pool, "z-retry").await?);
        assert!(
            db::network_segment::stored_def(&fixture.env.pool, "z-retry")
                .await?
                .is_none()
        );
        assert_eq!(winner.config.subdomain_id, Some(fixture.env.domain.into()));
        networks.remove("z-retry");
        fixture.initialize(PoolDefinitionSource::ListenOnly).await?;
        crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks)
            .await?;
        crate::db_init::create_admin_vpc(&fixture.env.api, Some(65_000)).await?;
        crate::db_init::update_network_segments_svi_ip(&fixture.env.pool).await?;
        let retained = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
        assert_eq!(retained.id, winner.id);
        assert_eq!(retained.config.vpc_id, winner.config.vpc_id);
        assert_eq!(retained.prefixes[0].svi_ip, winner.prefixes[0].svi_ip);
        assert_eq!(receipt(&fixture, winner_id, "vlan_id").await?, winner_vlan);
    }
    assert_eq!(
        fixture.provider.allocations.load(Ordering::SeqCst),
        if case == ApiWinner::Ambiguous { 3 } else { 2 }
    );
    assert_eq!(
        fixture.provider.local.provisioned_count(),
        if case == ApiWinner::Ambiguous { 2 } else { 1 }
    );
    fixture.stop().await
}

/// A retained Underlay segment keeps its identity when startup backfills its snapshot and reverse DNS.
#[crate::sqlx_test]
async fn configured_underlay_backfills_a_legacy_segment_and_repairs_dns(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &SEGMENT_POOLS[..1]).await?;
    configure_admin_fnn(&mut fixture, 65_000);
    let anchor_name = db::network_segment::STATIC_ASSIGNMENTS_SEGMENT_NAME;
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, anchor_name).await?);
    let id = NetworkSegmentId::new();
    let mut request = creation_request(id, "a-completed");
    request.segment_type = forge::NetworkSegmentType::Underlay as i32;
    fixture
        .env
        .api
        .create_network_segment(Request::new(request))
        .await?;
    // Model an older segment with no reverse zone, then let the next declaration
    // fail admission. The adopted snapshot and its repaired DNS must commit together.
    let mut networks = configured_networks()?;
    networks.get_mut("a-completed").unwrap().segment_type = NetworkDefinitionSegmentType::Underlay;
    let zone = db::dns::cidr_to_reverse_zone(networks["a-completed"].prefix).unwrap();
    let removed = sqlx::query("DELETE FROM domains WHERE name = $1")
        .bind(&zone)
        .execute(&fixture.env.pool)
        .await?;
    assert_eq!(removed.rows_affected(), 1);
    let mut overlap = networks["a-completed"].clone();
    overlap.segment_type = NetworkDefinitionSegmentType::Admin;
    networks.insert("z-retry".into(), overlap);
    let error = seed_configured_networks(&fixture, &networks)
        .await
        .expect_err("later name overlaps the adopted segment");
    assert!(
        matches!(error, crate::CarbideError::InvalidArgument(_)),
        "{error}"
    );
    assert_eq!(
        db::dns::domain::find_reverse_zone_by_normalized_name(&fixture.env.pool, &zone)
            .await?
            .len(),
        1
    );
    // Adoption committed before the later failure. Other replicas need both
    // the fallback segment and its reverse zones as soon as they see that snapshot.
    let anchor = db::network_segment::static_assignments(&fixture.env.pool).await?;
    assert_eq!(anchor.config.subdomain_id, Some(fixture.env.domain.into()));
    assert_eq!(anchor.prefixes.len(), 2);
    for prefix in anchor.prefixes {
        let zone = db::dns::cidr_to_reverse_zone(prefix.prefix).unwrap();
        assert_eq!(
            db::dns::domain::find_reverse_zone_by_normalized_name(&fixture.env.pool, &zone)
                .await?
                .len(),
            1
        );
    }
    networks.remove("z-retry");
    let retained = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    assert_eq!(retained.id, id);
    assert_eq!(
        retained.config.segment_type,
        model::network_segment::NetworkSegmentType::Underlay
    );
    assert_eq!(retained.config.vpc_id, None);
    assert_eq!(retained.prefixes[0].svi_ip, None);
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 0);
    assert_eq!(
        db::network_segment::all_stored_defs(&fixture.env.pool).await?,
        networks
    );
    fixture.stop().await
}

/// When an API writer has reserved the last VLAN, a seeder can receive a real
/// shortage even though that writer has just finished creating the desired segment.
#[crate::sqlx_test]
async fn configured_startup_adopts_api_winner_after_exhaustion(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture =
        RemotePoolFixture::start_with_values(database, &SEGMENT_POOLS[..1], &[101], None).await?;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let winner = NetworkSegmentId::new();
    let mut networks = configured_networks()?;
    networks.remove("z-retry");
    {
        let pause = &fixture.provider.allocate_pause;
        pause.pause_next.store(true, Ordering::SeqCst);
        let mut request = creation_request(winner, "a-completed");
        request.subdomain_id = Some(fixture.env.domain.into());
        let create = fixture
            .env
            .api
            .create_network_segment(Request::new(request));
        tokio::pin!(create);
        tokio::select! {
            result = &mut create => panic!("API create ended before its grant: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
        }

        // The seeder already found the name missing. Hold its Allocate until
        // the API commits the only grant and the segment that owns it.
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        *fixture
            .provider
            .allocate_barrier
            .lock()
            .expect("Allocate barrier") = Some(barrier.clone());
        let startup =
            crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks);
        tokio::pin!(startup);
        tokio::select! {
            result = &mut startup => panic!("startup ended before allocation: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), async {
                while fixture.provider.allocations.load(Ordering::SeqCst) < 2 {
                    tokio::task::yield_now().await;
                }
            }) => result?,
        }
        pause.resume.notify_one();
        tokio::time::timeout(Duration::from_secs(5), create).await??;
        tokio::time::timeout(Duration::from_secs(5), barrier.wait()).await?;
        tokio::time::timeout(Duration::from_secs(5), startup).await??;
    }
    let configured_id: NetworkSegmentId =
        sqlx::query_scalar("SELECT segment_id FROM network_def WHERE name = 'a-completed'")
            .fetch_one(&fixture.env.pool)
            .await?;
    assert_eq!(configured_id, winner);
    let saved = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    assert_eq!(saved.status.vlan_id, Some(101));
    assert_eq!(
        receipt(&fixture, winner, "vlan_id").await?.state,
        AllocationState::Attached
    );
    assert_eq!(
        integrated_vni_state(&fixture, saved.status.vni.expect("Integrated VNI")).await?,
        ResourcePoolEntryState::Allocated {
            owner: saved.config.name,
            owner_type: OwnerType::NetworkSegment.to_string()
        }
    );
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.provider.local.provisioned_count(), 1);
    fixture.stop().await
}

/// A stopped caller can leave the last provider value in an unattached request.
/// Startup must stay alive while shared recovery expires and cancels that grant.
#[crate::sqlx_test]
async fn configured_startup_waits_for_abandoned_foreground_capacity(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture =
        RemotePoolFixture::start_with_values(database, &SEGMENT_POOLS[..1], &[101], None).await?;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let mut networks = configured_networks()?;
    networks.remove("z-retry");
    let abandoned_id = abandon_configured_vlan(&fixture, &networks).await?;
    assert_eq!(fixture.provider.local.provisioned_count(), 1);
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await?);
    // Only the persisted attachment deadline moves. The next startup and shared
    // recovery still run against real provider calls and PostgreSQL state.
    sqlx::query(
        "UPDATE resource_pool_allocations SET remote_request = jsonb_set(
            remote_request, '{completion_authority,attach_before}',
            to_jsonb(clock_timestamp() - interval '1 second')) WHERE allocation_id = $1",
    )
    .bind(abandoned_id)
    .execute(&fixture.env.pool)
    .await?;
    fixture.initialize(PoolDefinitionSource::ListenOnly).await?;
    {
        let stream = LogStream::new(256, 64 * 1024);
        let mut lines = stream.subscribe();
        let subscriber = tracing_subscriber::registry().with(LogStreamLayer::new(stream));
        let startup =
            crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks)
                .with_subscriber(subscriber);
        tokio::pin!(startup);
        let waiting_for_cleanup = async {
            loop {
                let line = lines.recv().await?;
                if line.message
                    == "Waiting for earlier network allocation cleanup before retrying startup"
                {
                    return Ok::<_, eyre::Report>(());
                }
            }
        };
        tokio::select! {
            biased;
            result = &mut startup => panic!("startup exited before abandoned capacity could recover: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), waiting_for_cleanup) => result??,
        }
        assert!(fixture.provider.allocations.load(Ordering::SeqCst) >= 2);
        let failed_id: uuid::Uuid = sqlx::query_scalar(
            "SELECT allocation_id FROM resource_pool_allocations
             WHERE pool_name = $1 AND allocation_id <> $2
               AND state = 'cancel_requested' AND result->>'status' = 'failed'",
        )
        .bind(VLANID)
        .bind(abandoned_id)
        .fetch_one(&fixture.env.pool)
        .await?;
        let recovery = async {
            fixture
                .remote(VLANID)
                .reconcile(abandoned_id, &fixture.cancel)
                .await?;
            fixture
                .remote(VLANID)
                .reconcile(failed_id, &fixture.cancel)
                .await?;
            Ok::<_, eyre::Report>(())
        };
        let (recovered, created) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(recovery, startup)
        })
        .await?;
        recovered?;
        created?;
    }
    let abandoned = remote::load(&fixture.env.pool, abandoned_id)
        .await?
        .expect("abandoned request remains identifiable");
    assert_eq!(abandoned.state, AllocationState::Cancelled);
    let saved = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
    assert_ne!(saved.id.to_string(), abandoned.owner_id);
    let attached = receipt(&fixture, saved.id, "vlan_id").await?;
    assert_eq!(attached.state, AllocationState::Attached);
    assert_ne!(attached.allocation_id, abandoned_id);
    assert_eq!(saved.status.vlan_id, Some(101));
    assert_eq!(
        db::network_segment::all_stored_defs(&fixture.env.pool).await?,
        networks
    );
    assert!(fixture.provider.allocations.load(Ordering::SeqCst) >= 3);
    assert_eq!(fixture.provider.local.provisioned_count(), 1);
    fixture.stop().await
}

/// Cleaning an unused VLAN cannot restore capacity in a full VNI pool. Startup
/// must return that shortage without repeatedly reserving sibling VLANs.
#[crate::sqlx_test]
async fn configured_startup_ignores_cleanup_in_another_pool(database: PgPool) -> eyre::Result<()> {
    let mut fixture =
        RemotePoolFixture::start_with_values(database, &SEGMENT_POOLS, &[101, 102, 20_001], None)
            .await?;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let holder_id = NetworkSegmentId::new();
    let holder = {
        let selected_vni = fixture
            .env
            .api
            .resource_pool_registry
            .select(
                &mut fixture.env.api.db_reader(),
                &fixture.env.common_pools.ethernet.pool_vni,
            )
            .await?
            .expect("selected VNI pool");
        let held_vni = selected_vni
            .prepare_allocation(
                &fixture.env.pool,
                OwnerType::NetworkSegment,
                &holder_id.to_string(),
                "vni",
                None,
                &fixture.cancel,
            )
            .await?;
        let mut txn = fixture.env.pool.txn_begin().await?;
        held_vni.allocate(&mut txn).await?;
        txn.commit().await?;
        receipt(&fixture, holder_id, "vni").await?
    };
    {
        let unused_id = NetworkSegmentId::new();
        let selected_vlan = fixture
            .env
            .api
            .resource_pool_registry
            .select(
                &mut fixture.env.api.db_reader(),
                &fixture.env.common_pools.ethernet.pool_vlan_id,
            )
            .await?
            .expect("selected VLAN pool");
        let unused_vlan = selected_vlan
            .prepare_allocation(
                &fixture.env.pool,
                OwnerType::NetworkSegment,
                &unused_id.to_string(),
                "vlan_id",
                None,
                &fixture.cancel,
            )
            .await?;
        unused_vlan.cancel(&fixture.env.pool).await?;
    }

    let mut networks = configured_networks()?;
    networks.remove("z-retry");
    let error = {
        let stream = LogStream::new(256, 64 * 1024);
        let mut lines = stream.subscribe();
        let subscriber = tracing_subscriber::registry().with(LogStreamLayer::new(stream));
        let startup =
            crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks)
                .with_subscriber(subscriber);
        tokio::pin!(startup);
        let unrelated_retry = async {
            loop {
                let line = lines.recv().await?;
                if line.message
                    == "Waiting for earlier network allocation cleanup before retrying startup"
                {
                    return Ok::<_, eyre::Report>(());
                }
            }
        };
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(5), &mut startup) => result?.expect_err("VNI pool has no recoverable capacity"),
            result = unrelated_retry => { result?; panic!("VLAN cleanup must not cause VNI retries"); },
        }
    };
    assert!(error.is_pool_exhausted(), "{error:?}");
    assert_eq!(tonic::Status::from(error).code(), Code::ResourceExhausted);
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 4);
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await?);
    let cleanup: Vec<(uuid::Uuid, String)> = sqlx::query_as(
        "SELECT allocation_id, pool_name FROM resource_pool_allocations WHERE state = 'cancel_requested'",
    ).fetch_all(&fixture.env.pool).await?;
    for (id, pool) in cleanup {
        fixture.remote(&pool).reconcile(id, &fixture.cancel).await?;
    }
    assert_eq!(receipt(&fixture, holder_id, "vni").await?, holder);
    assert_eq!(fixture.provider.local.provisioned_count(), 1);
    fixture.stop().await
}

/// PostgreSQL cannot store these gateways. Reject the public create before it
/// leaves any allocation request or asks the provider for a VLAN or VNI.
#[crate::sqlx_test]
async fn remote_segment_rejects_invalid_gateways_before_reserving(
    database: PgPool,
) -> eyre::Result<()> {
    let fixture = segment_fixture(database, &SEGMENT_POOLS).await?;
    for (prefix, gateway) in [
        ("192.0.2.7/32", "192.0.2.7"), // A host prefix equals its gateway.
        ("192.0.2.0/24", "192.0.3.1"), // The gateway belongs to another subnet.
    ] {
        let id = NetworkSegmentId::new();
        let mut request = creation_request(id, "invalid-gateway");
        request.prefixes[0].prefix = prefix.into();
        request.prefixes[0].gateway = Some(gateway.into());
        let error = fixture
            .env
            .api
            .create_network_segment(Request::new(request))
            .await
            .unwrap_err();
        assert_eq!(error.code(), Code::InvalidArgument, "{error}");
        assert!(error.message().contains("gateway"), "{error}");
        assert_eq!(segment_rows(&fixture, id).await?, 0);
        for slot in ["vlan_id", "vni"] {
            assert!(
                remote::latest_for_owner_slot(
                    &fixture.env.pool,
                    OwnerType::NetworkSegment,
                    &id.to_string(),
                    slot
                )
                .await?
                .is_none()
            );
        }
    }
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 0);
    fixture.stop().await
}

/// Admission failures take precedence over provider failures, including replay
/// of an ID whose remote owner slots are already attached.
#[crate::sqlx_test]
async fn remote_segment_preflight_rejects_overlap_before_provider_work(
    database: PgPool,
) -> eyre::Result<()> {
    let fixture = segment_fixture(database, &SEGMENT_POOLS).await?;
    let original_id = NetworkSegmentId::new();
    fixture
        .env
        .api
        .create_network_segment(Request::new(creation_request(
            original_id,
            "existing-segment",
        )))
        .await?;
    let vlan = receipt(&fixture, original_id, "vlan_id").await?;
    let vni = receipt(&fixture, original_id, "vni").await?;
    let before = (
        fixture.provider.allocations.load(Ordering::SeqCst),
        fixture.provider.recoveries.load(Ordering::SeqCst),
    );
    fixture
        .provider
        .allocation_unavailable
        .store(true, Ordering::SeqCst);
    for (scenario, id) in [
        ("attached ID replay", original_id),
        ("new ID with existing prefix", NetworkSegmentId::new()),
    ] {
        let error = fixture
            .env
            .api
            .create_network_segment(Request::new(creation_request(id, "overlapping-segment")))
            .await
            .expect_err("preflight must reject overlap before contacting the provider");
        assert_eq!(error.code(), Code::InvalidArgument, "{scenario}: {error}");
        assert_eq!(
            error.message(),
            "prefix overlaps with an existing one",
            "{scenario}"
        );
        assert_eq!(
            (
                fixture.provider.allocations.load(Ordering::SeqCst),
                fixture.provider.recoveries.load(Ordering::SeqCst),
            ),
            before,
            "{scenario}"
        );
        assert_eq!(receipt(&fixture, original_id, "vlan_id").await?, vlan);
        assert_eq!(receipt(&fixture, original_id, "vni").await?, vni);
    }
    // An existing Underlay has no allocation receipts. Its ID alone must keep
    // this disjoint overlay request from reserving either provider value.
    let underlay_id = NetworkSegmentId::new();
    let mut underlay = creation_request(underlay_id, "underlay-owner");
    underlay.segment_type = forge::NetworkSegmentType::Underlay as i32;
    underlay.prefixes[0].prefix = "203.0.113.0/24".into();
    underlay.prefixes[0].gateway = Some("203.0.113.1".into());
    fixture
        .env
        .api
        .create_network_segment(Request::new(underlay))
        .await?;
    let mut replay = creation_request(underlay_id, "duplicate-id");
    replay.prefixes[0].prefix = "192.0.2.0/24".into();
    replay.prefixes[0].gateway = Some("192.0.2.1".into());
    let error = fixture
        .env
        .api
        .create_network_segment(Request::new(replay))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::AlreadyExists);
    assert!(error.message().contains(&underlay_id.to_string()));
    assert_eq!(
        (
            fixture.provider.allocations.load(Ordering::SeqCst),
            fixture.provider.recoveries.load(Ordering::SeqCst)
        ),
        before
    );
    fixture.stop().await
}

/// A disjoint Underlay can commit a caller-supplied ID while an overlay waits
/// on its provider. Keep that segment and cancel both unused overlay grants.
#[crate::sqlx_test]
async fn remote_segment_id_taken_during_preparation_returns_already_exists(
    database: PgPool,
) -> eyre::Result<()> {
    check_segment_id_taken_during_preparation(database, false).await
}

/// A newly committed segment can conflict on both ID and prefix. Check overlap
/// first during the final save, as we do when the same row exists at admission.
#[crate::sqlx_test]
async fn remote_segment_id_and_prefix_taken_during_preparation_reports_overlap(
    database: PgPool,
) -> eyre::Result<()> {
    check_segment_id_taken_during_preparation(database, true).await
}

/// Commit a competing Underlay while the overlay's VLAN is still at the provider.
async fn check_segment_id_taken_during_preparation(
    database: PgPool,
    same_prefix: bool,
) -> eyre::Result<()> {
    let fixture = segment_fixture(database, &SEGMENT_POOLS).await?;
    let id = NetworkSegmentId::new();
    let pause = fixture.provider.allocate_pause.clone();
    pause.pause_next.store(true, Ordering::SeqCst);
    let mut overlay = Box::pin(
        fixture
            .env
            .api
            .create_network_segment(Request::new(creation_request(id, "waiting-overlay"))),
    );
    tokio::select! {
        result = &mut overlay => panic!("overlay finished before its reservation: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
    }
    let mut winner = creation_request(id, "winning-underlay");
    winner.segment_type = forge::NetworkSegmentType::Underlay as i32;
    if !same_prefix {
        winner.prefixes[0].prefix = "203.0.113.0/24".into();
        winner.prefixes[0].gateway = Some("203.0.113.1".into());
    }
    fixture
        .env
        .api
        .create_network_segment(Request::new(winner))
        .await?;
    pause.resume.notify_one();
    let error = overlay.await.unwrap_err();
    if same_prefix {
        assert_eq!(error.code(), Code::InvalidArgument);
        assert_eq!(error.message(), "prefix overlaps with an existing one");
    } else {
        assert_eq!(error.code(), Code::AlreadyExists);
        assert!(error.message().contains(&id.to_string()));
    }
    assert_eq!(
        db::network_segment::find_by_name(&fixture.env.pool, "winning-underlay")
            .await?
            .id,
        id
    );
    for slot in ["vlan_id", "vni"] {
        assert_eq!(
            receipt(&fixture, id, slot).await?.state,
            AllocationState::CancelRequested
        );
    }
    fixture.stop().await
}

/// A VPC prefix can be created while the segment is waiting for a provider.
/// The final admission check must see it and release both unused reservations.
#[crate::sqlx_test]
async fn remote_segment_rechecks_vpc_prefix_after_provider_work(
    database: PgPool,
) -> eyre::Result<()> {
    check_remote_segment_admission_change(database, SegmentAdmissionChange::PrefixOverlap).await
}

/// A VPC that loses IPv6 support during preparation cannot accept the segment.
#[crate::sqlx_test]
async fn remote_segment_rechecks_virtualization_after_provider_work(
    database: PgPool,
) -> eyre::Result<()> {
    check_remote_segment_admission_change(database, SegmentAdmissionChange::Virtualization).await
}

/// A replica can still list a root that another replica retired while the provider was working.
#[crate::sqlx_test]
async fn remote_segment_rechecks_site_prefix_after_provider_work(
    database: PgPool,
) -> eyre::Result<()> {
    check_remote_segment_admission_change(database, SegmentAdmissionChange::RetiredSitePrefix).await
}

/// A domain can be deleted during the provider call, before the segment references it.
#[crate::sqlx_test]
async fn remote_segment_rechecks_domain_after_provider_work(database: PgPool) -> eyre::Result<()> {
    check_remote_segment_admission_change(database, SegmentAdmissionChange::DeletedDomain).await
}

/// A cancelled subnet cannot commit its prefix when an in-flight provider call returns.
#[crate::sqlx_test]
async fn remote_segment_cancellation_during_preparation(database: PgPool) -> eyre::Result<()> {
    use_repeatable_read(&database).await?;
    check_remote_segment_admission_change(database, SegmentAdmissionChange::CreationCancelled).await
}

/// Test fixtures open a separate API pool. Set the isolation default on this
/// test's private database before opening any of its application connections.
async fn use_repeatable_read(database: &PgPool) -> eyre::Result<()> {
    let statement: String = sqlx::query_scalar(
        "SELECT format('ALTER DATABASE %I SET default_transaction_isolation = %L',
                       current_database(), 'repeatable read')",
    )
    .fetch_one(database)
    .await?;
    // PostgreSQL quoted its own database name as an identifier above.
    sqlx::query(sqlx::AssertSqlSafe(statement))
        .execute(database)
        .await?;
    Ok(())
}

/// Queue two writers in order behind the real routing lock so each transaction
/// has issued its first query before either writer commits.
async fn release_routing_writers<F: Future, G: Future>(
    pool: &PgPool,
    first: F,
    second: G,
) -> eyre::Result<(F::Output, G::Output)> {
    let mut gate = pool.txn_begin().await?;
    db::tenant_prefix_overlap::lock_checks(&mut gate).await?;
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    tokio::pin!(first, second);
    tokio::select! {
        _ = &mut first => panic!("first writer returned before acquiring the routing lock"),
        _ = wait_for_blocked_query(pool, pid, "tenant_prefix_overlap:checks") => {},
    }
    tokio::select! {
        _ = &mut second => panic!("second writer returned before acquiring the routing lock"),
        _ = wait_for_blocked_queries(pool, pid, "tenant_prefix_overlap:checks", 2) => {},
    }
    gate.commit().await?;
    Ok(tokio::join!(first, second))
}

/// Whichever explicit-ID writer wins, the waiter must observe its committed
/// segment or cancellation even when sessions default to repeatable read.
#[crate::sqlx_test]
async fn segment_creation_and_settlement_observe_committed_winners(
    database: PgPool,
) -> eyre::Result<()> {
    use forge::cancel_network_segment_creation_response::Result as Settlement;

    use_repeatable_read(&database).await?;
    let env = create_test_env_with_overrides(
        database,
        TestEnvOverrides {
            site_prefixes: Some(vec!["198.51.100.0/24".parse()?]),
            ..TestEnvOverrides::no_network_segments()
        }
        .with_fnn_config(None),
    )
    .await;
    let isolation: String = sqlx::query_scalar("SHOW transaction_isolation")
        .fetch_one(&env.api.database_connection)
        .await?;
    assert_eq!(isolation, "repeatable read");
    create_fixture_tenant(&env, FIXTURE_TENANT_ORG_ID).await?;
    let vpc = env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
                .tonic_request(),
        )
        .await?
        .into_inner();
    for (create_first, name, prefix, gateway) in [
        // Core committed the subnet while REST settlement waited for its turn.
        (true, "committed", "198.51.100.0/25", "198.51.100.1"),
        // A delayed create must see the cancellation written while it waited.
        (false, "cancelled", "198.51.100.128/25", "198.51.100.129"),
    ] {
        let id = NetworkSegmentId::new();
        let mut request = creation_request(id, name);
        request.segment_type = forge::NetworkSegmentType::Tenant as i32;
        request.vpc_id = vpc.id;
        request.prefixes[0].prefix = prefix.into();
        request.prefixes[0].gateway = Some(gateway.into());
        let create = env.api.create_network_segment(Request::new(request));
        let settle = env.api.cancel_network_segment_creation(Request::new(
            forge::CancelNetworkSegmentCreationRequest {
                id: Some(id),
                vpc_id: vpc.id,
                prefix: prefix.into(),
            },
        ));
        if create_first {
            let (created, settled) = release_routing_writers(&env.pool, create, settle).await?;
            let created = created?.into_inner();
            let Some(Settlement::CreatedSegment(saved)) = settled?.into_inner().result else {
                panic!("settlement returned the IPAM claim for live segment {id}");
            };
            assert_eq!(saved.id, Some(id));
            assert_eq!(saved.config, created.config);
        } else {
            let (settled, created) = release_routing_writers(&env.pool, settle, create).await?;
            assert!(matches!(
                settled?.into_inner().result,
                Some(Settlement::Cancelled(()))
            ));
            let err = created.unwrap_err();
            assert_eq!(err.code(), Code::FailedPrecondition, "{err}");
            assert!(err.message().contains("is permanently reserved"), "{err}");
            assert!(!db::network_segment::segment_exists(&env.pool, name).await?);
        }
    }
    Ok(())
}

/// A committed subnet keeps its prefix through draining. Settlement also prevents
/// a later create from taking its ID between physical deletion and IPAM cleanup.
#[crate::sqlx_test]
async fn segment_cancellation_after_commit_and_deletion(database: PgPool) -> eyre::Result<()> {
    let env = create_test_env_with_overrides(
        database,
        TestEnvOverrides {
            network_segments_drain_period: Some(chrono::Duration::zero()),
            site_prefixes: Some(vec!["198.51.100.0/24".parse()?]),
            ..TestEnvOverrides::no_network_segments()
        }
        .with_fnn_config(None),
    )
    .await;
    create_fixture_tenant(&env, FIXTURE_TENANT_ORG_ID).await?;
    let vpc = env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
                .tonic_request(),
        )
        .await?
        .into_inner();
    let id = NetworkSegmentId::new();
    let mut request = creation_request(id, "rest-subnet");
    request.segment_type = forge::NetworkSegmentType::Tenant as i32;
    request.vpc_id = vpc.id;
    let created = env
        .api
        .create_network_segment(Request::new(request))
        .await?
        .into_inner();
    let prefix = "198.51.100.0/24";
    let settle = |id, vpc_id, prefix: &str| {
        env.api.cancel_network_segment_creation(Request::new(
            forge::CancelNetworkSegmentCreationRequest {
                id: Some(id),
                vpc_id,
                prefix: prefix.into(),
            },
        ))
    };

    // A Core Admin segment can share the REST VPC. Its ID must stay unreserved.
    let admin_id = NetworkSegmentId::new();
    let admin_prefix = "198.51.101.0/24";
    let mut admin = creation_request(admin_id, "unrelated-admin");
    admin.vpc_id = vpc.id;
    admin.prefixes[0].prefix = admin_prefix.into();
    admin.prefixes[0].gateway = Some("198.51.101.1".into());
    env.api.create_network_segment(Request::new(admin)).await?;

    // A conflicting request must not write a cancellation for either segment.
    let other_vpc = Some(VpcId::new());
    for (id, vpc, cidr) in [
        (id, other_vpc, prefix),
        (id, vpc.id, admin_prefix),
        (admin_id, vpc.id, admin_prefix),
    ] {
        assert_eq!(
            settle(id, vpc, cidr).await.unwrap_err().code(),
            Code::FailedPrecondition
        );
    }
    // An incomplete identity, host address, or IPv6 prefix cannot settle this IPv4 claim.
    for (segment_id, vpc_id, cidr) in [
        (None, vpc.id, prefix),
        (Some(id), None, prefix),
        (Some(id), vpc.id, "198.51.100.1/24"),
        (Some(id), vpc.id, "2001:db8::/64"),
    ] {
        let error = env
            .api
            .cancel_network_segment_creation(Request::new(
                forge::CancelNetworkSegmentCreationRequest {
                    id: segment_id,
                    vpc_id,
                    prefix: cidr.into(),
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(error.code(), Code::InvalidArgument, "{error}");
    }

    let fences: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM cancelled_network_segment_creations WHERE segment_id IN ($1, $2)",
    )
    .bind(id)
    .bind(admin_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(fences, 0);

    for draining in [false, true] {
        if draining {
            env.api
                .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
                    id: Some(id),
                }))
                .await?;
        }
        let Some(forge::cancel_network_segment_creation_response::Result::CreatedSegment(saved)) =
            settle(id, vpc.id, prefix).await?.into_inner().result
        else {
            panic!("cannot return the claim while its segment still exists");
        };
        assert_eq!(saved.id, created.id);
        assert_eq!(saved.config, created.config);
        assert_eq!(saved.deleted.is_some(), draining);
        if !draining {
            // The first live reply must already reserve this exact claim.
            let reservations: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM cancelled_network_segment_creations
                 WHERE segment_id = $1 AND vpc_id = $2 AND prefix = $3::cidr",
            )
            .bind(id)
            .bind(vpc.id)
            .bind(prefix)
            .fetch_one(&env.pool)
            .await?;
            assert_eq!(reservations, 1);
        }
    }

    // A live, settled ID still reports AlreadyExists to a non-overlapping create.
    let mut replacement = creation_request(id, "replacement");
    replacement.prefixes[0].prefix = "203.0.113.0/24".into();
    replacement.prefixes[0].gateway = Some("203.0.113.1".into());
    let duplicate = env
        .api
        .create_network_segment(Request::new(replacement.clone()))
        .await
        .unwrap_err();
    assert_eq!(duplicate.code(), Code::AlreadyExists, "{duplicate}");

    // Lock the prefix before the first controller iteration. Requeued transitions
    // can reach DBDelete in the same iteration and remove it immediately.
    let mut gate = env.pool.txn_begin().await?;
    sqlx::query("SELECT id FROM network_prefixes WHERE segment_id = $1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut *gate)
        .await?;
    let gate_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    let mut delete = Box::pin(async {
        while db::network_segment::segment_exists(&env.pool, "rest-subnet").await? {
            env.run_network_segment_controller_iteration().await;
        }
        Ok::<(), eyre::Report>(())
    });
    // DBDelete now holds the routing lock. Settlement must wait for its commit.
    let deleting_pid = tokio::select! {
        result = &mut delete => panic!("DBDelete bypassed the locked prefix: {result:?}"),
        pid = wait_for_blocked_query(&env.pool, gate_pid, "DELETE FROM network_prefixes") => pid,
    };
    let mut cancellation = Box::pin(settle(id, vpc.id, prefix));
    tokio::select! {
        result = &mut cancellation => panic!("settlement bypassed DBDelete: {result:?}"),
        _ = wait_for_blocked_query(&env.pool, deleting_pid, "tenant_prefix_overlap:checks") => {},
    }
    gate.commit().await?;
    let (deleted, result) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(10), delete),
        cancellation
    );
    deleted.map_err(|_| {
        eyre::eyre!("controller did not remove segment {id} after the prefix lock was released")
    })??;
    assert!(matches!(
        result?.into_inner().result,
        Some(forge::cancel_network_segment_creation_response::Result::Cancelled(()))
    ));

    // The same create now sees the permanent reservation after physical deletion.
    let duplicate = env
        .api
        .create_network_segment(Request::new(replacement))
        .await
        .unwrap_err();
    assert_eq!(duplicate.code(), Code::FailedPrecondition, "{duplicate}");
    assert!(
        duplicate.message().contains("is permanently reserved"),
        "{duplicate}"
    );
    // Once the segment is gone the original claim is still required on retry.
    for (vpc_id, cidr) in [(other_vpc, prefix), (vpc.id, admin_prefix)] {
        assert_eq!(
            settle(id, vpc_id, cidr).await.unwrap_err().code(),
            Code::FailedPrecondition
        );
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum SegmentAdmissionChange {
    PrefixOverlap,
    Virtualization,
    RetiredSitePrefix,
    DeletedDomain,
    CreationCancelled,
}

/// Pause the first grant, change admission, and check both unused reservations
/// after the create returns.
async fn check_remote_segment_admission_change(
    database: PgPool,
    change: SegmentAdmissionChange,
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &SEGMENT_POOLS).await?;
    if matches!(
        change,
        SegmentAdmissionChange::RetiredSitePrefix | SegmentAdmissionChange::CreationCancelled
    ) {
        let root = "192.0.4.0/24".parse()?;
        Arc::make_mut(&mut fixture.env.config).site_fabric_prefixes = vec![root];
        fixture.initialize(PoolDefinitionSource::ListenOnly).await?;
        let mut txn = fixture.env.pool.txn_begin().await?;
        db::site_prefix::reconcile_configured(&mut txn, &[root]).await?;
        txn.commit().await?;
    }
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let api = &fixture.env.api;
    let vpc = api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
                .tonic_request(),
        )
        .await?
        .into_inner();
    let id = NetworkSegmentId::new();
    let mut request = creation_request(id, "segment-in-flight");
    request.vpc_id = vpc.id;
    let domain = if matches!(change, SegmentAdmissionChange::DeletedDomain) {
        let domain = api
            .create_domain(Request::new(rpc::protos::dns::CreateDomainRequest {
                name: "segment-in-flight.example".into(),
                default_ttl: None,
            }))
            .await?
            .into_inner()
            .id
            .expect("created domain");
        request.subdomain_id = Some(domain);
        Some(domain)
    } else {
        None
    };
    let (prefix, gateway, diagnostic) = match change {
        SegmentAdmissionChange::CreationCancelled => {
            request.segment_type = forge::NetworkSegmentType::Tenant as i32;
            ("192.0.4.0/26", Some("192.0.4.1"), "is permanently reserved")
        }
        SegmentAdmissionChange::DeletedDomain => {
            ("192.0.4.0/26", Some("192.0.4.1"), "domain not found")
        }
        SegmentAdmissionChange::PrefixOverlap => ("192.0.4.0/26", Some("192.0.4.1"), "overlap"),
        SegmentAdmissionChange::Virtualization => ("2001:db8:10::/64", None, "IPv6"),
        SegmentAdmissionChange::RetiredSitePrefix => {
            request.segment_type = forge::NetworkSegmentType::Tenant as i32;
            (
                "192.0.4.0/26",
                Some("192.0.4.1"),
                "no ready containing operator-managed SitePrefix",
            )
        }
    };
    request.prefixes[0].prefix = prefix.into();
    request.prefixes[0].gateway = gateway.map(str::to_owned);
    let mut allocations_before_delayed_create = None;
    let error = {
        let pause = &fixture.provider.allocate_pause;
        pause.pause_next.store(true, Ordering::SeqCst);
        let creation = api.create_network_segment(Request::new(request.clone()));
        tokio::pin!(creation);
        tokio::select! {
            result = &mut creation => panic!("segment creation ended before reservation: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
        }
        match change {
            SegmentAdmissionChange::CreationCancelled => {
                // The original request still holds the provider slot. Park a duplicate
                // after admission so cancellation commits before its slot-conflict recheck.
                let mut gate = fixture.env.pool.txn_begin().await?;
                sqlx::query("LOCK TABLE resource_pool_binding IN ACCESS EXCLUSIVE MODE")
                    .execute(&mut *gate)
                    .await?;
                let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut *gate)
                    .await?;
                let mut duplicate =
                    Box::pin(api.create_network_segment(Request::new(request.clone())));
                tokio::select! {
                    result = &mut duplicate => panic!("duplicate bypassed pool selection: {result:?}"),
                    _ = wait_for_blocked_query(&fixture.env.pool, pid, "resource_pool_binding") => {},
                }
                // Hold the fence insertion after settlement takes the routing lock.
                // Both final attachment and the duplicate's recheck must see it commit.
                let mut fence_gate = fixture.env.pool.txn_begin().await?;
                sqlx::query("LOCK TABLE cancelled_network_segment_creations IN SHARE MODE")
                    .execute(&mut *fence_gate)
                    .await?;
                let gate_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut *fence_gate)
                    .await?;
                let settlement = api.cancel_network_segment_creation(Request::new(
                    forge::CancelNetworkSegmentCreationRequest {
                        id: Some(id),
                        vpc_id: vpc.id,
                        prefix: prefix.into(),
                    },
                ));
                tokio::pin!(settlement);
                let fence_pid = tokio::select! {
                    result = &mut settlement => panic!("settlement bypassed the locked fence table: {result:?}"),
                    pid = wait_for_blocked_query(&fixture.env.pool, gate_pid, "INSERT INTO cancelled_network_segment_creations") => pid,
                };
                gate.commit().await?;
                // Read the held slot before the original provider reply updates its receipt.
                tokio::select! {
                    result = &mut duplicate => panic!("slot recheck bypassed settlement: {result:?}"),
                    _ = wait_for_blocked_query(&fixture.env.pool, fence_pid, "tenant_prefix_overlap:checks") => {},
                }
                pause.resume.notify_one();
                tokio::select! {
                    result = &mut creation => panic!("attachment bypassed settlement: {result:?}"),
                    _ = wait_for_blocked_queries(&fixture.env.pool, fence_pid, "tenant_prefix_overlap:checks", 2) => {},
                }
                let calls = fixture.provider.allocations.load(Ordering::SeqCst);
                fence_gate.commit().await?;
                let (result, conflict) = tokio::join!(settlement, duplicate);
                assert!(matches!(
                    result?.into_inner().result,
                    Some(forge::cancel_network_segment_creation_response::Result::Cancelled(()))
                ));
                let conflict = conflict.unwrap_err();
                assert_eq!(conflict.code(), Code::FailedPrecondition, "{conflict}");
                assert!(
                    conflict.message().contains("is permanently reserved"),
                    "{conflict}"
                );

                allocations_before_delayed_create = Some(calls);
            }
            SegmentAdmissionChange::DeletedDomain => {
                api.delete_domain(Request::new(rpc::protos::dns::DomainDeletionRequest {
                    id: domain,
                }))
                .await?;
            }
            SegmentAdmissionChange::PrefixOverlap => {
                // The parent shares this VPC, so persistence alone would allow the child.
                // The public create API requires the caller to use the VPC prefix instead.
                api.create_vpc_prefix(Request::new(forge::VpcPrefixCreationRequest {
                    vpc_id: vpc.id,
                    config: Some(forge::VpcPrefixConfig {
                        prefix: "192.0.4.0/24".into(),
                    }),
                    metadata: Some(forge::Metadata {
                        name: "new-parent".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))
                .await?;
            }
            SegmentAdmissionChange::RetiredSitePrefix => {
                // Reconcile the new site config while the creating replica still has the old one.
                let mut txn = fixture.env.pool.txn_begin().await?;
                db::site_prefix::reconcile_configured(&mut txn, &[]).await?;
                txn.commit().await?;
            }
            SegmentAdmissionChange::Virtualization => {
                api.update_vpc_virtualization(Request::new(
                    forge::VpcUpdateVirtualizationRequest {
                        id: vpc.id,
                        network_virtualization_type: Some(
                            forge::VpcVirtualizationType::EthernetVirtualizer as i32,
                        ),
                        ..Default::default()
                    },
                ))
                .await?;
            }
        }
        if !matches!(change, SegmentAdmissionChange::CreationCancelled) {
            pause.resume.notify_one();
        }
        creation
            .await
            .expect_err("final admission must see the concurrent change")
    };
    let code = match change {
        SegmentAdmissionChange::DeletedDomain => Code::NotFound,
        SegmentAdmissionChange::RetiredSitePrefix | SegmentAdmissionChange::CreationCancelled => {
            Code::FailedPrecondition
        }
        _ => Code::InvalidArgument,
    };
    assert_eq!(error.code(), code, "{error}");
    assert!(error.message().contains(diagnostic), "{error}");
    assert_eq!(segment_rows(&fixture, id).await?, 0);
    for (pool, slot) in [(VLANID, "vlan_id"), (VNI, "vni")] {
        let allocation = receipt(&fixture, id, slot).await?;
        assert_eq!(allocation.state, AllocationState::CancelRequested);
        if allocations_before_delayed_create.is_some() {
            // Clear the old reservation so only the cancelled segment ID can stop a new one.
            fixture
                .remote(pool)
                .reconcile(allocation.allocation_id, &fixture.cancel)
                .await?;
            assert_eq!(
                receipt(&fixture, id, slot).await?.state,
                AllocationState::Cancelled
            );
        }
    }
    if let Some(calls) = allocations_before_delayed_create {
        // Even with both provider slots free, the same request must fail before allocation.
        let delayed = api
            .create_network_segment(Request::new(request))
            .await
            .unwrap_err();
        assert_eq!(delayed.code(), Code::FailedPrecondition, "{delayed}");
        assert!(
            delayed.message().contains("is permanently reserved"),
            "{delayed}"
        );
        assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), calls);
    }
    fixture.stop().await
}

/// An out-of-range VNI invalidates the pair, including the VLAN already prepared.
#[crate::sqlx_test]
async fn remote_segment_invalid_vni_cancels_both_provider_grants(
    database: PgPool,
) -> eyre::Result<()> {
    let pools = [
        RemotePool {
            name: VLANID,
            start: 101,
            auto_assign: true,
        },
        RemotePool {
            name: VNI,
            start: 0x0100_0000,
            auto_assign: true,
        },
    ];
    let mut fixture =
        RemotePoolFixture::start_with_values(database, &pools, &[101, 0x0100_0000], None).await?;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let id = NetworkSegmentId::new();
    let error = fixture
        .env
        .api
        .create_network_segment(Request::new(creation_request(id, "invalid-provider-vni")))
        .await
        .expect_err("a successful provider reply still needs domain validation");
    assert_eq!(error.code(), Code::Internal);
    assert_eq!(segment_rows(&fixture, id).await?, 0);
    for (pool, slot) in [(VLANID, "vlan_id"), (VNI, "vni")] {
        let allocation = receipt(&fixture, id, slot).await?;
        assert_eq!(allocation.state, AllocationState::CancelRequested);
        fixture
            .remote(pool)
            .reconcile(allocation.allocation_id, &fixture.cancel)
            .await?;
        assert_eq!(
            receipt(&fixture, id, slot).await?.state,
            AllocationState::Cancelled
        );
    }
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    fixture.stop().await
}

/// A valid segment VLAN carrying VPC route policy cannot attach. Recovery
/// must release the original grant without ever preparing a VNI.
#[crate::sqlx_test]
async fn remote_segment_rejects_route_policy_on_a_valid_vlan(database: PgPool) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start_with_values(
        database,
        &SEGMENT_POOLS,
        &[101, 20_001],
        Some(v1::RouteTargetPolicy {
            mode: v1::RouteTargetMode::PreserveGenerated as i32,
            ..Default::default()
        }),
    )
    .await?;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let id = NetworkSegmentId::new();
    let error = fixture
        .env
        .api
        .create_network_segment(Request::new(creation_request(id, "policy-vlan")))
        .await
        .unwrap_err();
    // The gRPC client rejects policy on a non-VPC owner before the segment
    // handler receives a usable assignment.
    assert_eq!(error.code(), Code::Internal, "{error}");
    assert!(
        error
            .message()
            .contains("route target policy requires a VPC owner"),
        "{error}"
    );
    assert_eq!(segment_rows(&fixture, id).await?, 0);
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 1);
    let pending = receipt(&fixture, id, "vlan_id").await?;
    assert_eq!(pending.state, AllocationState::CancelRequested);
    let api = &fixture.env.api;
    let retry = creation_request(id, "policy-vlan");
    let error = api
        .create_network_segment(Request::new(retry.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(
        error.message().contains("cleanup is still pending"),
        "{error}"
    );

    // Hold the retry after admission. A disjoint Underlay can commit this ID
    // even though the first overlay's VLAN is still awaiting cancellation.
    let mut gate = fixture.env.pool.txn_begin().await?;
    sqlx::query("LOCK TABLE resource_pool_binding IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await?;
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    let mut retry = Box::pin(api.create_network_segment(Request::new(retry)));
    tokio::select! {
        result = &mut retry => panic!("retry bypassed its pool lookup: {result:?}"),
        _ = wait_for_blocked_queries(&fixture.env.pool, pid, "resource_pool_binding", 1) => {},
    }
    let mut winner = creation_request(id, "winning-underlay");
    winner.segment_type = forge::NetworkSegmentType::Underlay as i32;
    winner.prefixes[0].prefix = "203.0.113.0/24".into();
    winner.prefixes[0].gateway = Some("203.0.113.1".into());
    api.create_network_segment(Request::new(winner)).await?;
    gate.commit().await?;
    let error = retry.await.unwrap_err();
    assert_eq!(error.code(), Code::AlreadyExists, "{error}");
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 1);
    fixture
        .remote(VLANID)
        .reconcile(pending.allocation_id, &fixture.cancel)
        .await?;
    assert_eq!(
        receipt(&fixture, id, "vlan_id").await?.state,
        AllocationState::Cancelled
    );
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    fixture.stop().await
}

/// A provider can satisfy its integer pool while returning a reserved VLAN tag.
#[crate::sqlx_test]
async fn remote_segment_invalid_vlan_cancels_before_preparing_vni(
    database: PgPool,
) -> eyre::Result<()> {
    let pools = [
        RemotePool {
            name: VLANID,
            start: 4095,
            auto_assign: true,
        },
        RemotePool {
            name: VNI,
            start: 20_001,
            auto_assign: true,
        },
    ];
    let mut fixture =
        RemotePoolFixture::start_with_values(database, &pools, &[4095, 20_001], None).await?;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let id = NetworkSegmentId::new();
    let error = fixture
        .env
        .api
        .create_network_segment(Request::new(creation_request(id, "invalid-provider-vlan")))
        .await
        .expect_err("reserved VLAN tag must not attach");
    assert_eq!(error.code(), Code::Internal);
    assert!(
        error.message().contains("VLAN provider returned `4095`"),
        "{error}"
    );
    assert_eq!(segment_rows(&fixture, id).await?, 0);
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.provider.local.provisioned_count(), 1);
    assert_eq!(
        remote::latest_for_owner_slot(
            &fixture.env.pool,
            OwnerType::NetworkSegment,
            &id.to_string(),
            "vni"
        )
        .await?,
        None
    );
    let cancelling = receipt(&fixture, id, "vlan_id").await?;
    assert_eq!(cancelling.state, AllocationState::CancelRequested);
    let AllocationSource::Remote {
        result: Some(AllocationResult::Allocated(assignment)),
        ..
    } = &cancelling.source
    else {
        panic!("invalid VLAN must retain its original grant: {cancelling:?}");
    };
    assert_eq!(
        assignment.value,
        model::resource_pool::allocation::ResourcePoolValue::Integer(4095)
    );
    fixture
        .remote(VLANID)
        .reconcile(cancelling.allocation_id, &fixture.cancel)
        .await?;
    let cancelled = receipt(&fixture, id, "vlan_id").await?;
    assert_eq!(cancelled.state, AllocationState::Cancelled);
    assert_eq!(cancelled.source, cancelling.source);
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    fixture.stop().await
}

/// A successful VLAN reservation cannot disappear when preparing VNI or saving
/// the segment fails. Recovery must clean both attempts without a segment row.
#[crate::sqlx_test]
async fn remote_segment_failed_creation_preserves_both_cleanup_requests(
    database: PgPool,
) -> eyre::Result<()> {
    #[derive(Clone, Copy, Debug)]
    enum Failure {
        VniRejected,
        VniReplyLost,
        ReverseZone,
    }

    let mut fixture = segment_fixture(database, &SEGMENT_POOLS).await?;
    create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
    let vpc = fixture
        .env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
                .tonic_request(),
        )
        .await?
        .into_inner();
    let zone =
        db::dns::cidr_to_reverse_zone("198.51.100.0/24".parse()?).expect("aligned test prefix");
    for (failure, provisioned, code) in [
        (Failure::VniRejected, 1, Code::Unavailable),
        (Failure::VniReplyLost, 2, Code::Unavailable),
        (Failure::ReverseZone, 2, Code::Internal),
    ] {
        let id = NetworkSegmentId::new();
        let allocations = fixture.provider.allocations.load(Ordering::SeqCst);
        let pause = fixture.provider.allocate_pause.clone();
        match failure {
            Failure::VniRejected => fixture
                .provider
                .reject_allocate_call
                .store(allocations + 2, Ordering::SeqCst),
            Failure::VniReplyLost => pause.pause_next.store(true, Ordering::SeqCst),
            Failure::ReverseZone => {
                // This zone write follows segment, prefix, SVI and attachment
                // writes, so its failure must roll back the whole creation.
                let constraint = format!(
                    "ALTER TABLE domains ADD CONSTRAINT test_remote_segment_dns_failure CHECK (name <> '{zone}')"
                );
                sqlx::query(sqlx::AssertSqlSafe(constraint.as_str()))
                    .execute(&fixture.env.pool)
                    .await?;
            }
        }

        let mut request = creation_request(id, "failed-remote-segment");
        request.vpc_id = vpc.id;
        let (result, logs) = {
            let creation = fixture
                .env
                .api
                .create_network_segment(Request::new(request.clone()));
            tokio::pin!(creation);
            if matches!(failure, Failure::VniReplyLost) {
                // Rearm the pause during VLAN so the second stop is VNI. Lose
                // that reply and stop Recover from hiding the failed attempt.
                tokio::select! {
                    result = &mut creation => panic!("creation ended before VLAN pause: {result:?}"),
                    result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
                }
                pause.pause_next.store(true, Ordering::SeqCst);
                pause.resume.notify_one();
                tokio::select! {
                    result = &mut creation => panic!("creation ended before VNI pause: {result:?}"),
                    result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
                }
                fixture
                    .provider
                    .lose_allocate_reply
                    .store(true, Ordering::SeqCst);
                fixture
                    .provider
                    .allocation_unavailable
                    .store(true, Ordering::SeqCst);
                pause.resume.notify_one();
            }
            capture_logs_async(creation).await
        };
        let error = result.expect_err("failed creation must not return a usable segment");
        assert_eq!(error.code(), code, "{failure:?}: {error}");
        if matches!(failure, Failure::ReverseZone) {
            // Core logs the database cause and redacts it from the RPC response.
            assert!(logs.iter().any(|log| {
                log.field("error")
                    .is_some_and(|message| message.contains("test_remote_segment_dns_failure"))
            }));
        }
        assert_eq!(segment_rows(&fixture, id).await?, 0, "{failure:?}");
        let found = fixture
            .env
            .api
            .find_network_segments_by_ids(Request::new(forge::NetworkSegmentsByIdsRequest {
                network_segments_ids: vec![id],
                ..Default::default()
            }))
            .await?
            .into_inner();
        assert!(found.network_segments.is_empty(), "{failure:?}");
        let prefix_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM network_prefixes WHERE segment_id = $1")
                .bind(id)
                .fetch_one(&fixture.env.pool)
                .await?;
        assert_eq!(prefix_count, 0, "{failure:?}");
        assert!(
            db::dns::domain::find_reverse_zone_by_normalized_name(&fixture.env.pool, &zone)
                .await?
                .is_empty(),
            "{failure:?}"
        );
        assert_eq!(
            fixture.provider.local.provisioned_count(),
            provisioned,
            "{failure:?}"
        );

        let vlan = receipt(&fixture, id, "vlan_id").await?;
        let vni = receipt(&fixture, id, "vni").await?;
        assert_ne!(vlan.allocation_id, vni.allocation_id);
        for allocation in [&vlan, &vni] {
            assert_eq!(
                allocation.state,
                AllocationState::CancelRequested,
                "{failure:?}"
            );
            assert_eq!(allocation.owner_id, id.to_string());
        }
        assert!(matches!(
            &vlan.source,
            AllocationSource::Remote {
                result: Some(AllocationResult::Allocated(_)),
                ..
            }
        ));
        assert_eq!(
            fixture.provider.allocations.load(Ordering::SeqCst),
            allocations + 2
        );

        fixture
            .provider
            .allocation_unavailable
            .store(false, Ordering::SeqCst);
        fixture.initialize(PoolDefinitionSource::ListenOnly).await?;
        for (pool, original) in [(VLANID, vlan), (VNI, vni)] {
            fixture
                .remote(pool)
                .reconcile(original.allocation_id, &fixture.cancel)
                .await?;
            let cleaned = remote::load(&fixture.env.pool, original.allocation_id)
                .await?
                .expect("cleanup receipt survives");
            assert_eq!(cleaned.state, AllocationState::Cancelled, "{failure:?}");
            assert_eq!(cleaned.source, original.source, "{failure:?}");
        }
        assert_eq!(fixture.provider.local.provisioned_count(), 0, "{failure:?}");
        if matches!(failure, Failure::ReverseZone) {
            sqlx::query("ALTER TABLE domains DROP CONSTRAINT test_remote_segment_dns_failure")
                .execute(&fixture.env.pool)
                .await?;
            fixture
                .env
                .api
                .create_network_segment(Request::new(request))
                .await?;
            let saved =
                db::network_segment::find_by_name(&fixture.env.pool, "failed-remote-segment")
                    .await?;
            assert_eq!(saved.id, id);
            assert!(saved.prefixes[0].svi_ip.is_some());
            assert_eq!(
                db::dns::domain::find_reverse_zone_by_normalized_name(&fixture.env.pool, &zone)
                    .await?
                    .len(),
                1
            );
            for slot in ["vlan_id", "vni"] {
                assert_eq!(
                    receipt(&fixture, id, slot).await?.state,
                    AllocationState::Attached
                );
            }
        }
    }
    fixture.stop().await
}

/// A failed final DNS write must roll back the native VLAN and leave the exact external VNI recoverable.
#[crate::sqlx_test]
async fn remote_segment_dns_failure_rolls_back_the_integrated_vlan(
    database: PgPool,
) -> eyre::Result<()> {
    let fixture = segment_fixture(database, &SEGMENT_POOLS[1..]).await?;
    let pool = &fixture.env.pool;
    let id = NetworkSegmentId::new();
    let name = "dns-rollback";
    let zone =
        db::dns::cidr_to_reverse_zone("198.51.100.0/24".parse()?).expect("aligned test prefix");
    let constraint = format!(
        "ALTER TABLE domains ADD CONSTRAINT test_segment_dns_failure CHECK (name <> '{zone}')"
    );
    sqlx::query(sqlx::AssertSqlSafe(constraint.as_str()))
        .execute(pool)
        .await?;
    let stats = db::resource_pool::stats(&mut fixture.env.api.db_reader(), VLANID).await?;
    let (result, logs) = capture_logs_async(
        fixture
            .env
            .api
            .create_network_segment(Request::new(creation_request(id, name))),
    )
    .await;
    let error = result.expect_err("the reverse zone fails after both assignments");
    assert_eq!(error.code(), Code::Internal);
    assert!(logs.iter().any(|log| {
        log.field("error")
            .is_some_and(|message| message.contains("test_segment_dns_failure"))
    }));
    assert_eq!(segment_rows(&fixture, id).await?, 0);
    assert_eq!(
        db::resource_pool::stats(&mut fixture.env.api.db_reader(), VLANID).await?,
        stats
    );
    let native_receipts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM resource_pool_allocations WHERE pool_name = $1 AND owner_id = $2",
    )
    .bind(VLANID)
    .bind(name)
    .fetch_one(pool)
    .await?;
    assert_eq!(native_receipts, 0);
    let vni = receipt(&fixture, id, "vni").await?;
    assert_eq!(vni.state, AllocationState::CancelRequested);
    fixture
        .remote(VNI)
        .reconcile(vni.allocation_id, &fixture.cancel)
        .await?;
    assert_eq!(
        remote::load(pool, vni.allocation_id).await?.unwrap().state,
        AllocationState::Cancelled
    );
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    fixture.stop().await
}

/// Configured startup can combine a remote VLAN and an Integrated VNI, and a
/// restart must retain both assignments without preparing another generation.
/// Final deletion commits both backends' release with the segment removal.
#[crate::sqlx_test]
async fn configured_segment_mixes_backends_and_retains_assignments_on_restart(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &SEGMENT_POOLS[..1]).await?;
    let networks = HashMap::from([(
        "configured-remote-segment".into(),
        NetworkDefinition {
            segment_type: NetworkDefinitionSegmentType::Admin,
            prefix: "198.51.100.0/24".parse()?,
            prefix_v6: None,
            gateway: Some("198.51.100.1".parse()?),
            dhcpv6_link_address: None,
            mtu: 1500,
            reserve_first: 1,
            allocation_strategy: Default::default(),
            infer_slaac_eui64_addresses: false,
            vpc_name: None,
        },
    )]);
    crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks).await?;
    let original =
        db::network_segment::find_by_name(&fixture.env.pool, "configured-remote-segment").await?;
    assert_eq!(original.status.vlan_id, Some(101));
    let vni = original.status.vni.expect("Integrated VNI");
    assert_eq!(original.prefixes.len(), 1);
    let remote_vlan = receipt(&fixture, original.id, "vlan_id").await?;
    assert_eq!(remote_vlan.state, AllocationState::Attached);
    let native_owner = ResourcePoolEntryState::Allocated {
        owner: original.config.name.clone(),
        owner_type: OwnerType::NetworkSegment.to_string(),
    };
    assert_eq!(integrated_vni_state(&fixture, vni).await?, native_owner);
    let native_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT allocation_id FROM resource_pool_allocations WHERE pool_name = $1 AND owner_type = $2 AND owner_id = $3 AND integrated_resource_id IS NOT NULL",
    )
    .bind(VNI)
    .bind(OwnerType::NetworkSegment.to_string())
    .bind(&original.config.name)
    .fetch_one(&fixture.env.pool)
    .await?;
    let native_vni = db::resource_pool::allocation::load(&fixture.env.pool, native_id)
        .await?
        .expect("Integrated VNI allocation");
    let snapshot_query = "SELECT segment_id, definition FROM network_def WHERE name = $1";
    let snapshot: (NetworkSegmentId, sqlx::types::Json<NetworkDefinition>) =
        sqlx::query_as(snapshot_query)
            .bind(&original.config.name)
            .fetch_one(&fixture.env.pool)
            .await?;
    assert_eq!(snapshot.0, original.id);
    assert_eq!(&snapshot.1.0, &networks[&original.config.name]);

    fixture.initialize(PoolDefinitionSource::ListenOnly).await?;
    crate::db_init::create_initial_networks(&fixture.env.api, &fixture.env.pool, &networks).await?;
    let restarted =
        db::network_segment::find_by_name(&fixture.env.pool, "configured-remote-segment").await?;
    assert_eq!(restarted.id, original.id);
    assert_eq!(restarted.status.vlan_id, original.status.vlan_id);
    assert_eq!(restarted.status.vni, original.status.vni);
    assert_eq!(
        receipt(&fixture, original.id, "vlan_id").await?,
        remote_vlan
    );
    assert_eq!(integrated_vni_state(&fixture, vni).await?, native_owner);
    assert_eq!(
        db::resource_pool::allocation::load(&fixture.env.pool, native_id).await?,
        Some(native_vni.clone())
    );
    let restarted_snapshot: (NetworkSegmentId, sqlx::types::Json<NetworkDefinition>) =
        sqlx::query_as(snapshot_query)
            .bind(&original.config.name)
            .fetch_one(&fixture.env.pool)
            .await?;
    assert_eq!(restarted_snapshot, snapshot);
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.provider.local.provisioned_count(), 1);

    let mut controller = segment_controller(&fixture)?;
    fixture
        .env
        .api
        .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
            id: Some(original.id),
        }))
        .await?;
    controller.run_single_iteration_ext(false).await;
    controller.run_single_iteration_ext(false).await;
    let drained =
        db::network_segment::find_by_name(&fixture.env.pool, &original.config.name).await?;
    assert_eq!(
        drained.status.controller_state.value,
        NetworkSegmentControllerState::Deleting {
            deletion_state: NetworkSegmentDeletionState::DBDelete,
        }
    );
    // An allocator on another segment can hold the whole address table. The controller
    // must leave this segment at DBDelete and let routing readers run while allocation finishes.
    {
        let mut allocator = fixture.env.pool.txn_begin().await?;
        db::instance_address::lock_table_for_allocation(&mut allocator).await?;
        tokio::time::timeout(
            Duration::from_secs(5),
            controller.run_single_iteration_ext(false),
        )
        .await?;
        let mut reader = fixture.env.pool.txn_begin().await?;
        tokio::time::timeout(
            Duration::from_secs(2),
            db::tenant_prefix_overlap::lock_config(&mut reader),
        )
        .await??;
        reader.rollback().await?;
        allocator.rollback().await?;
    }
    let waiting =
        db::network_segment::find_by_name(&fixture.env.pool, &original.config.name).await?;
    assert!(
        matches!(waiting.status.controller_state_outcome, Some(PersistentStateHandlerOutcome::Wait { ref reason, .. }) if reason.contains("Address allocation is in progress"))
    );
    assert_eq!(
        receipt(&fixture, original.id, "vlan_id").await?,
        remote_vlan
    );
    assert_eq!(integrated_vni_state(&fixture, vni).await?, native_owner);

    // This late allocation fails final_delete after both release writes. The
    // rollback must restore Integrated inventory and the remote release intent.
    let instance_id = seed_late_address(&fixture, original.id).await?;
    controller.run_single_iteration_ext(false).await;
    let blocked =
        db::network_segment::find_by_name(&fixture.env.pool, &original.config.name).await?;
    let Some(PersistentStateHandlerOutcome::Error { err, .. }) =
        &blocked.status.controller_state_outcome
    else {
        panic!("late allocation must fail final deletion: {blocked:?}");
    };
    assert!(
        err.contains("network segment can't be deleted while allocations still reference it"),
        "{err}"
    );
    assert_eq!(integrated_vni_state(&fixture, vni).await?, native_owner);
    assert_eq!(
        db::resource_pool::allocation::load(&fixture.env.pool, native_id).await?,
        Some(native_vni)
    );
    assert_eq!(
        receipt(&fixture, original.id, "vlan_id").await?,
        remote_vlan
    );
    assert_eq!(fixture.provider.releases.load(Ordering::SeqCst), 0);

    sqlx::query("DELETE FROM instance_addresses WHERE instance_id = $1")
        .bind(instance_id)
        .execute(&fixture.env.pool)
        .await?;
    // Integrated uses a name for ownership. A live sibling with the same name
    // must keep both of its assignments when the original segment is deleted.
    let sibling = NetworkSegmentId::new();
    let mut request = creation_request(sibling, &original.config.name);
    request.prefixes[0].prefix = "203.0.113.0/24".into();
    request.prefixes[0].gateway = Some("203.0.113.1".into());
    fixture
        .env
        .api
        .create_network_segment(Request::new(request))
        .await?;
    let sibling_vlan = receipt(&fixture, sibling, "vlan_id").await?;
    let sibling_vni: i32 = sqlx::query_scalar("SELECT vni_id FROM network_segments WHERE id = $1")
        .bind(sibling)
        .fetch_one(&fixture.env.pool)
        .await?;
    assert_ne!(sibling_vni, vni);
    controller.run_single_iteration_ext(false).await;
    assert_eq!(segment_rows(&fixture, original.id).await?, 0);
    assert_eq!(
        integrated_vni_state(&fixture, vni).await?,
        ResourcePoolEntryState::Free
    );
    assert_eq!(
        db::resource_pool::allocation::load(&fixture.env.pool, native_id).await?,
        None
    );
    assert_eq!(
        db::network_segment::stored_def(&fixture.env.pool, &original.config.name).await?,
        None
    );
    let releasing = receipt(&fixture, original.id, "vlan_id").await?;
    assert_eq!(releasing.state, AllocationState::ReleaseRequested);
    assert_eq!(releasing.source, remote_vlan.source);
    assert_eq!(releasing.allocation_id, remote_vlan.allocation_id);
    fixture
        .remote(VLANID)
        .reconcile(remote_vlan.allocation_id, &fixture.cancel)
        .await?;
    assert_eq!(
        receipt(&fixture, original.id, "vlan_id").await?.state,
        AllocationState::Released
    );
    assert_eq!(receipt(&fixture, sibling, "vlan_id").await?, sibling_vlan);
    assert_eq!(sibling_vlan.state, AllocationState::Attached);
    assert_eq!(
        integrated_vni_state(&fixture, sibling_vni).await?,
        native_owner
    );
    assert_eq!(fixture.provider.local.provisioned_count(), 1);
    fixture.stop().await
}

/// The controller keeps attached allocations through IP drain, then commits
/// both release requests with deletion. Provider failure remains retryable after
/// the segment is gone and Core reconstructs its registry.
#[crate::sqlx_test]
async fn remote_segment_controller_drains_then_retries_persisted_release(
    database: PgPool,
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database, &SEGMENT_POOLS).await?;
    let id = NetworkSegmentId::new();
    let created = fixture
        .env
        .api
        .create_network_segment(Request::new(creation_request(
            id,
            "remote-controller-segment",
        )))
        .await?
        .into_inner();
    assert_eq!(created.id, Some(id));
    // A caller can retrieve the committed segment by its requested ID. VLAN
    // and VNI are internal assignments and are checked against storage below.
    let found = fixture
        .env
        .api
        .find_network_segments_by_ids(Request::new(forge::NetworkSegmentsByIdsRequest {
            network_segments_ids: vec![id],
            ..Default::default()
        }))
        .await?
        .into_inner()
        .network_segments;
    let [found] = found.as_slice() else {
        panic!("expected the created segment")
    };
    assert_eq!(found.id, created.id);
    assert_eq!(found.config, created.config);
    assert_eq!(found.metadata, created.metadata);
    let persisted =
        db::network_segment::find_by_name(&fixture.env.pool, "remote-controller-segment").await?;
    assert_eq!(persisted.status.vlan_id, Some(101));
    assert_eq!(persisted.status.vni, Some(20_001));
    let vlan = receipt(&fixture, id, "vlan_id").await?;
    let vni = receipt(&fixture, id, "vni").await?;
    for allocation in [&vlan, &vni] {
        assert_eq!(allocation.state, AllocationState::Attached);
    }
    let mut controller = segment_controller(&fixture)?;
    controller.run_single_iteration_ext(false).await;

    fixture
        .env
        .api
        .delete_network_segment(Request::new(forge::NetworkSegmentDeletionRequest {
            id: Some(id),
        }))
        .await?;
    // The public delete rejects existing allocations. Seed a late address after
    // it accepts deletion so the controller must still enforce its own drain.
    let instance_id = seed_late_address(&fixture, id).await?;
    controller.run_single_iteration_ext(false).await;
    let draining =
        db::network_segment::find_by_name(&fixture.env.pool, "remote-controller-segment").await?;
    let NetworkSegmentControllerState::Deleting {
        deletion_state:
            NetworkSegmentDeletionState::DrainAllocatedIps {
                delete_at: first_deadline,
            },
    } = draining.status.controller_state.value
    else {
        panic!("expected persisted drain state: {draining:?}");
    };
    controller.run_single_iteration_ext(false).await;
    let blocked =
        db::network_segment::find_by_name(&fixture.env.pool, "remote-controller-segment").await?;
    let NetworkSegmentControllerState::Deleting {
        deletion_state:
            NetworkSegmentDeletionState::DrainAllocatedIps {
                delete_at: renewed_deadline,
            },
    } = blocked.status.controller_state.value
    else {
        panic!("allocated IP must retain drain state: {blocked:?}");
    };
    assert!(renewed_deadline > first_deadline);
    assert_ne!(
        blocked.status.controller_state.version,
        draining.status.controller_state.version
    );
    assert_eq!(receipt(&fixture, id, "vlan_id").await?, vlan);
    assert_eq!(receipt(&fixture, id, "vni").await?, vni);
    assert_eq!(fixture.provider.releases.load(Ordering::SeqCst), 0);

    sqlx::query("DELETE FROM instance_addresses WHERE instance_id = $1")
        .bind(instance_id)
        .execute(&fixture.env.pool)
        .await?;
    controller.run_single_iteration_ext(false).await;
    let drained =
        db::network_segment::find_by_name(&fixture.env.pool, "remote-controller-segment").await?;
    assert_eq!(
        drained.status.controller_state.value,
        NetworkSegmentControllerState::Deleting {
            deletion_state: NetworkSegmentDeletionState::DBDelete
        }
    );

    // VLAN release follows VNI release. A VLAN that differs from its receipt
    // must roll back the first release intent and preserve the segment.
    sqlx::query("UPDATE network_segments SET vlan_id = 102 WHERE id = $1")
        .bind(id)
        .execute(&fixture.env.pool)
        .await?;
    controller.run_single_iteration_ext(false).await;
    assert_eq!(segment_rows(&fixture, id).await?, 1);
    let mismatched =
        db::network_segment::find_by_name(&fixture.env.pool, "remote-controller-segment").await?;
    assert_eq!(mismatched.status.vlan_id, Some(102));
    assert_eq!(
        mismatched.status.controller_state.value,
        NetworkSegmentControllerState::Deleting {
            deletion_state: NetworkSegmentDeletionState::DBDelete
        }
    );
    let Some(PersistentStateHandlerOutcome::Error { err, .. }) =
        &mismatched.status.controller_state_outcome
    else {
        panic!("mismatched receipt must persist a diagnostic: {mismatched:?}");
    };
    let expected_failure = format!(
        "resource pool `{VLANID}` has no attached vlan_id allocation matching network_segment `{id}` and value `102`"
    );
    assert!(err.contains(&expected_failure), "{err}");
    assert_eq!(receipt(&fixture, id, "vlan_id").await?, vlan);
    assert_eq!(receipt(&fixture, id, "vni").await?, vni);
    sqlx::query("UPDATE network_segments SET vlan_id = 101 WHERE id = $1")
        .bind(id)
        .execute(&fixture.env.pool)
        .await?;
    controller.run_single_iteration_ext(false).await;
    assert_eq!(segment_rows(&fixture, id).await?, 0);
    for (slot, original) in [("vlan_id", &vlan), ("vni", &vni)] {
        let releasing = receipt(&fixture, id, slot).await?;
        assert_eq!(releasing.state, AllocationState::ReleaseRequested);
        assert_eq!(releasing.source, original.source);
        assert_eq!(releasing.allocation_id, original.allocation_id);
    }
    assert_eq!(fixture.provider.releases.load(Ordering::SeqCst), 0);
    fixture
        .provider
        .release_unavailable
        .store(true, Ordering::SeqCst);
    fixture
        .remote(VLANID)
        .reconcile(vlan.allocation_id, &fixture.cancel)
        .await
        .expect_err("injected transient provider release failure");
    assert_eq!(fixture.provider.releases.load(Ordering::SeqCst), 1);
    assert_eq!(
        receipt(&fixture, id, "vlan_id").await?.state,
        AllocationState::ReleaseRequested
    );
    assert_eq!(fixture.provider.local.provisioned_count(), 2);

    drop(controller);
    fixture.initialize(PoolDefinitionSource::ListenOnly).await?;
    fixture
        .provider
        .release_unavailable
        .store(false, Ordering::SeqCst);
    for (pool, original) in [(VLANID, vlan), (VNI, vni)] {
        fixture
            .remote(pool)
            .reconcile(original.allocation_id, &fixture.cancel)
            .await?;
        let released = remote::load(&fixture.env.pool, original.allocation_id)
            .await?
            .expect("released receipt");
        assert_eq!(released.state, AllocationState::Released);
        assert_eq!(released.source, original.source);
    }
    assert_eq!(fixture.provider.releases.load(Ordering::SeqCst), 3);
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    assert_eq!(segment_rows(&fixture, id).await?, 0);
    fixture.stop().await
}
