// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Exercise VPC loopback allocation through the DPU's network configuration request.

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use carbide_resource_pool::PoolDefinitionSource;
use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::vpc::VpcId;
use eyre::WrapErr;
use ipnetwork::IpNetwork;
use mac_address::MacAddress;
use model::machine::ManagedHostState;
use model::resource_pool::OwnerType;
use model::resource_pool::allocation::{
    AllocationSource, AllocationState, ResourcePoolAllocation, ResourcePoolValue,
};
use model::resource_pool::common::VPC_DPU_LOOPBACK;
use model::resource_pool::remote::{AllocationResult, CompletionAuthority};
use model::vpc::VpcDpuLoopback;
use rpc::forge;
use rpc::forge::forge_server::Forge;
use sqlx::PgPool;
use tonic::Request;

use super::{create_service_vpc_endpoint, mark_host_dpf_ingested, set_host_use_admin_network};
use crate::api::Api;
use crate::cfg::file::AdminFnnConfig;
use crate::tests::common::api_fixtures::{self, TestEnv, TestManagedHost};
use crate::tests::common::postgres::wait_for_blocked_query;
use crate::tests::common::resource_pool::RemotePoolFixture;
use crate::tests::common::rpc_builder::VpcCreationRequest;
use crate::vpc_dpu_loopback::{LoopbackInterface, RenderLoopbacks};

const TENANT: &str = "remote-loopback-tenant";

/// Both host and service interfaces need FNN to request a VPC loopback.
fn fnn_vpc(name: &str, id: VpcId) -> forge::VpcCreationRequest {
    VpcCreationRequest::builder(TENANT)
        .id(id)
        .metadata(rpc::Metadata {
            name: name.into(),
            ..Default::default()
        })
        .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
        .routing_profile_type("INTERNAL".to_string())
        .rpc()
}

/// Allocate the instance before enabling loopbacks so its fixture polls cannot reserve an address.
async fn tenant_host(
    env: &TestEnv,
    dpu_count: usize,
) -> eyre::Result<(TestManagedHost, InstanceId, VpcId)> {
    env.api
        .create_tenant(Request::new(forge::CreateTenantRequest {
            organization_id: TENANT.into(),
            routing_profile_type: Some("INTERNAL".into()),
            metadata: Some(rpc::Metadata {
                name: TENANT.into(),
                ..Default::default()
            }),
        }))
        .await?;
    let segment = env
        .create_vpc_and_tenant_segment_with_vpc_details(fnn_vpc("host", uuid::Uuid::max().into()))
        .await;
    let host = api_fixtures::create_managed_host_multi_dpu(env, dpu_count).await;
    let instance = host
        .instance_builer(env)
        .tenant_org(TENANT.to_string())
        .single_interface_network_config(segment)
        .build()
        .await
        .id;
    let vpc = db::vpc::find_by_segment(&env.pool, segment)
        .await?
        .expect("host segment has a VPC");
    Ok((host, instance, vpc.id))
}

/// Give the service a VPC separate from the tenant port on the host.
async fn create_service_vpc(env: &TestEnv) -> eyre::Result<VpcId> {
    Ok(env
        .api
        .create_vpc(Request::new(fnn_vpc("service", VpcId::nil().offset(1))))
        .await?
        .into_inner()
        .id
        .expect("created service VPC"))
}

/// Read the boot interface to identify the primary DPU regardless of discovery order.
async fn dpu_roles(env: &TestEnv, host: &TestManagedHost) -> (DpuMachineId, DpuMachineId) {
    let primary = host
        .snapshot(&mut env.db_reader())
        .await
        .host_snapshot
        .primary_attached_dpu_machine_id()
        .expect("fixture host has a primary DPU");
    let secondary = host
        .dpu_ids
        .iter()
        .copied()
        .find(|id| *id != primary)
        .expect("fixture host has a secondary DPU");
    (primary, secondary)
}

/// Attach the first /31 of this prefix to the selected service slot.
async fn add_service_port(
    env: &TestEnv,
    instance: InstanceId,
    dpu: DpuMachineId,
    vpc: VpcId,
    prefix: &str,
    slot: u8,
) -> eyre::Result<()> {
    let prefix: IpNetwork = prefix.parse()?;
    let endpoint = create_service_vpc_endpoint(
        env,
        vpc,
        prefix,
        IpNetwork::new(prefix.network(), 31)?,
        dpu,
        uuid::Uuid::new_v4(),
        0,
        u32::from(slot),
        MacAddress::new([0x02, 0, 0, 0, 0, 0x41 + slot]),
    )
    .await;
    api_fixtures::instance::persist_service_vpc_attachment(
        env,
        instance,
        TENANT.to_string(),
        vec![endpoint],
    )
    .await;
    Ok(())
}

/// Ask for the configuration as the DPU does, including any allocations needed to render it.
async fn render(
    api: &Api,
    dpu: DpuMachineId,
) -> Result<forge::ManagedHostNetworkConfigResponse, tonic::Status> {
    api.get_managed_host_network_config(Request::new(forge::ManagedHostNetworkConfigRequest {
        dpu_machine_id: Some(dpu),
        ..Default::default()
    }))
    .await
    .map(tonic::Response::into_inner)
}

/// Hold one successful Allocate reply while another connection inspects or changes the host.
/// A failed assertion or timeout drops both futures, so a stalled GET cannot outlive its test.
async fn render_while_paused<T>(
    fixture: &RemotePoolFixture,
    dpu: DpuMachineId,
    observe: impl Future<Output = eyre::Result<T>>,
) -> eyre::Result<(
    Result<forge::ManagedHostNetworkConfigResponse, tonic::Status>,
    T,
)> {
    let pause = &fixture.provider.allocate_pause;
    pause.pause_next.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut get = Box::pin(render(&fixture.env.api, dpu));
        tokio::select! {
            result = &mut get => { eyre::bail!("GET finished before the provider reserved a loopback: {result:?}"); }
            _ = pause.entered.notified() => {}
        }
        let resume = async {
            let value = observe.await?;
            pause.resume.notify_one();
            Ok(value)
        };
        tokio::try_join!(async { Ok(get.await) }, resume)
    })
    .await
    .wrap_err("renderer or concurrent operation did not finish")?
}

/// Spend part of the original GET budget in its first SQL read, before starting any provider timer.
async fn spend_render_budget<T: std::fmt::Debug>(
    env: &TestEnv,
    get: &mut (impl Future<Output = T> + Unpin),
    spent: Duration,
) -> eyre::Result<tokio::time::Instant> {
    let mut writer = env.db_txn().await;
    assert!(db::tenant_prefix_overlap::try_lock_checks(&mut writer).await?);
    let blocker = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    // The first poll starts the handler's work timer at this exact instant.
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    assert!(futures::poll!(&mut *get).is_pending());
    tokio::time::resume();
    tokio::select! {
        result = get => { eyre::bail!("GET finished before its initial routing read: {result:?}"); }
        _ = wait_for_blocked_query(&env.pool, blocker, "pg_advisory_xact_lock_shared") => {}
    }
    tokio::time::pause();
    tokio::time::advance(spent).await;
    tokio::time::resume();
    writer.rollback().await?;
    Ok(started)
}

/// Let SQL and provider replies finish at one Tokio instant. Yielding keeps the paused
/// clock from advancing to the next timer while the wall clock bounds a stalled operation.
async fn finish_at_paused_time<T>(future: impl Future<Output = T>) -> eyre::Result<T> {
    tokio::pin!(future);
    let watchdog = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let std::task::Poll::Ready(result) = futures::poll!(&mut future) {
            return Ok(result);
        }
        eyre::ensure!(
            std::time::Instant::now() < watchdog,
            "GET stalled while the test clock was paused"
        );
        tokio::task::yield_now().await;
    }
}

/// Look up the request by its DPU and VPC, even when cancellation has removed the provider grant.
async fn receipt(
    pool: &PgPool,
    dpu: DpuMachineId,
    vpc: VpcId,
) -> eyre::Result<ResourcePoolAllocation> {
    Ok(db::resource_pool::remote::latest_for_owner_slot(
        pool,
        OwnerType::Machine,
        &dpu.to_string(),
        &VpcDpuLoopback::allocation_slot(&vpc),
    )
    .await?
    .expect("renderer saved the provider request"))
}

/// Keep a membership writer open so the renderer has to read around it or reject a new attachment.
async fn lock_instance(env: &TestEnv, instance: InstanceId) -> eyre::Result<db::Transaction<'_>> {
    let mut writer = env.db_txn().await;
    db::instance::find_by_id_for_update(writer.as_mut(), instance)
        .await?
        .expect("fixture instance");
    Ok(writer)
}

/// Run the startup steps that let the renderer allocate a loopback for the Admin segment.
async fn enable_admin_loopbacks(fixture: &mut RemotePoolFixture) -> eyre::Result<VpcId> {
    let fnn = Arc::make_mut(&mut fixture.env.config).fnn.as_mut().unwrap();
    fnn.use_vpc_vrf_loopback = true;
    fnn.admin_vpc = Some(AdminFnnConfig {
        enabled: true,
        l3_only: false,
        vpc_vni: Some(65_000),
        routing_profile: Default::default(),
    });
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    crate::db_init::create_admin_vpc(&fixture.env.api, Some(65_000)).await?;
    crate::db_init::update_network_segments_svi_ip(&fixture.env.pool).await?;
    Ok(db::network_segment::admin(&fixture.env.pool).await?[0]
        .config
        .vpc_id
        .expect("seeded Admin segment has a VPC"))
}

/// Each rendered VPC needs its own address, and a later poll must reuse the same three grants.
#[crate::sqlx_test]
#[allow(deprecated)] // Older DPUs read the scalar IPv4 loopback.
async fn remote_loopbacks_follow_the_rendered_vpcs(pool: PgPool) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start_ipv4_pool(pool, VPC_DPU_LOOPBACK).await?;
    let (host, instance, tenant_vpc) = tenant_host(&fixture.env, 1).await?;
    let dpu = host.dpu_ids[0];

    // A service in a separate VPC needs its own loopback on the same DPU.
    let service_vpc = create_service_vpc(&fixture.env).await?;
    mark_host_dpf_ingested(&fixture.env, host.id).await;
    // The second service shares the tenant VPC and must reuse the tenant port's grant.
    for (vpc, prefix, slot) in [
        (service_vpc, "192.2.4.0/24", 0),
        (tenant_vpc, "192.1.4.0/25", 1),
    ] {
        add_service_port(&fixture.env, instance, dpu, vpc, prefix, slot).await?;
    }

    let config = Arc::make_mut(&mut fixture.env.config);
    config.dpu_config.service_vpc_slot_count = 2;
    config.dpu_config.allow_service_vpc_tenant_overlap = true;
    config.site_global_vpc_vni = None;
    let admin_vpc = enable_admin_loopbacks(&mut fixture).await?;

    // Let the first grant through and hold the next reply. The first pair must already
    // be attached while another GET is contending for the second pair.
    // Fixed tenant and service IDs put the last port visited first in allocation order.
    let vpcs = [service_vpc, admin_vpc, tenant_vpc];
    assert!(service_vpc < admin_vpc && admin_vpc < tenant_vpc);
    let pause = &fixture.provider.allocate_pause;
    pause.pause_next.store(true, Ordering::SeqCst);
    let mut first_get = Box::pin(render(&fixture.env.api, dpu));
    let started =
        spend_render_budget(&fixture.env, &mut first_get, Duration::from_secs(18)).await?;
    let deadline = started + Duration::from_secs(30);
    tokio::select! {
        result = &mut first_get => panic!("GET finished before the first provider reply: {result:?}"),
        entered = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => entered?,
    }
    pause.pause_next.store(true, Ordering::SeqCst);
    pause.resume.notify_one();
    let inspect_second = async {
        pause.entered.notified().await;
        let attached = receipt(&fixture.env.pool, dpu, vpcs[0]).await?;
        assert_eq!(attached.state, AllocationState::Attached);
        assert!(
            db::vpc_dpu_loopback::find(&fixture.env.pool, &dpu, &vpcs[0])
                .await?
                .is_some()
        );
        let pending = receipt(&fixture.env.pool, dpu, vpcs[1]).await?;
        assert_eq!(pending.state, AllocationState::Pending);
        assert!(
            matches!(&pending.source, AllocationSource::Remote {request, result: None, ..}
            if matches!(request.completion_authority, CompletionAuthority::Foreground { .. }))
        );
        let error = render(&fixture.env.api, dpu)
            .await
            .expect_err("second VPC is still pending");
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert!(
            error
                .message()
                .contains(&VpcDpuLoopback::allocation_slot(&vpcs[1])),
            "{error}"
        );
        assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 2);
        assert_eq!(receipt(&fixture.env.pool, dpu, vpcs[1]).await?, pending);
        Ok::<_, eyre::Report>((attached, pending))
    };
    let (first_grant, unfinished) = tokio::select! {
        result = &mut first_get => panic!("GET finished before the second provider reply: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), inspect_second) => result??,
    };

    // Deliver the second grant and hold SQL on the next reload. Its provider RPC has
    // finished, so its transport timeout cannot produce the deadline observed below.
    let mut routing_writer = fixture.env.db_txn().await;
    assert!(db::tenant_prefix_overlap::try_lock_checks(&mut routing_writer).await?);
    let blocker = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *routing_writer)
        .await?;
    pause.resume.notify_one();
    tokio::select! {
        result = &mut first_get => panic!("GET finished before reloading after the grant: {result:?}"),
        _ = wait_for_blocked_query(&fixture.env.pool, blocker, "pg_advisory_xact_lock_shared") => {}
    }
    let saved = receipt(&fixture.env.pool, dpu, vpcs[1]).await?;
    assert_eq!(saved.allocation_id, unfinished.allocation_id);
    assert!(matches!(
        saved.source,
        AllocationSource::Remote {
            result: Some(AllocationResult::Allocated(_)),
            ..
        }
    ));

    // Hold the reload just past the original deadline. Only the unused grant should be cancelled.
    tokio::time::pause();
    let cutoff = deadline + Duration::from_millis(2);
    tokio::time::advance(cutoff.saturating_duration_since(tokio::time::Instant::now())).await;
    let error = finish_at_paused_time(&mut first_get)
        .await?
        .expect_err("DPU GET exceeded its total preparation budget");
    drop(first_get);
    assert!(
        tokio::time::Instant::now() <= cutoff,
        "virtual time advanced during cleanup"
    );
    tokio::time::resume();
    assert_eq!(error.code(), tonic::Code::DeadlineExceeded);
    assert_eq!(error.message(), "DPU network configuration timed out");
    routing_writer.rollback().await?;
    assert_eq!(receipt(&fixture.env.pool, dpu, vpcs[0]).await?, first_grant);
    let unused = receipt(&fixture.env.pool, dpu, vpcs[1]).await?;
    assert_eq!(unused.allocation_id, unfinished.allocation_id);
    assert_eq!(unused.state, AllocationState::CancelRequested);
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 2);
    fixture
        .remote(VPC_DPU_LOOPBACK)
        .reconcile(unused.allocation_id, &fixture.cancel)
        .await?;
    assert_eq!(
        receipt(&fixture.env.pool, dpu, vpcs[1]).await?.state,
        AllocationState::Cancelled
    );
    assert_eq!(fixture.provider.local.provisioned_count(), 1);

    // The same work must still succeed just before the deadline. Run the retry through
    // its first SQL read, then leave time fixed while it prepares and attaches the missing pairs.
    let mut retry = Box::pin(render(&fixture.env.api, dpu));
    let retry_started = spend_render_budget(&fixture.env, &mut retry, Duration::ZERO).await?;
    tokio::time::pause();
    let before_deadline = retry_started + Duration::from_secs(30) - Duration::from_millis(2);
    tokio::time::advance(before_deadline.saturating_duration_since(tokio::time::Instant::now()))
        .await;
    let response = finish_at_paused_time(retry).await??;
    assert_eq!(tokio::time::Instant::now(), before_deadline);
    tokio::time::resume();
    assert_eq!(receipt(&fixture.env.pool, dpu, vpcs[0]).await?, first_grant);
    assert_ne!(
        receipt(&fixture.env.pool, dpu, vpcs[1])
            .await?
            .allocation_id,
        unused.allocation_id
    );
    // The host and service port in the tenant VPC share one address. Each other VPC has its own.
    let find_service = |vpc| {
        response
            .service_interfaces
            .iter()
            .find(|service| service.vpc_id == Some(vpc))
            .expect("service VPC was rendered")
    };
    let admin = response.admin_interface.as_ref().expect("Admin interface");
    let tenant = &response.tenant_interfaces[0];
    assert_eq!(
        admin.tenant_vrf_loopback_ip,
        admin.addresses[0].tenant_vrf_loopback_ip
    );
    assert_eq!(
        tenant.tenant_vrf_loopback_ip,
        tenant.addresses[0].tenant_vrf_loopback_ip
    );
    assert_eq!(response.service_interfaces.len(), 2);
    assert_eq!(
        find_service(tenant_vpc).tenant_vrf_loopback_ip,
        response.tenant_interfaces[0].addresses[0].tenant_vrf_loopback_ip
    );
    let loopbacks = [
        (
            admin_vpc,
            &response.admin_interface.as_ref().unwrap().addresses[0].tenant_vrf_loopback_ip,
        ),
        (
            tenant_vpc,
            &response.tenant_interfaces[0].addresses[0].tenant_vrf_loopback_ip,
        ),
        (
            service_vpc,
            &find_service(service_vpc).tenant_vrf_loopback_ip,
        ),
    ];
    let mut addresses = HashSet::new();
    for (vpc, loopback) in loopbacks {
        let association = db::vpc_dpu_loopback::find(&fixture.env.pool, &dpu, &vpc)
            .await?
            .expect("attached loopback");
        assert_eq!(
            loopback.as_deref().unwrap(),
            association.loopback_ip.to_string()
        );
        assert!(
            addresses.insert(association.loopback_ip),
            "VPC {vpc} reused another VPC's address"
        );
        let saved = receipt(&fixture.env.pool, dpu, vpc).await?;
        assert_eq!(saved.state, AllocationState::Attached);
        let AllocationSource::Remote {
            result: Some(AllocationResult::Allocated(grant)),
            ..
        } = saved.source
        else {
            panic!("expected the provider's assigned address");
        };
        assert_eq!(
            grant.value,
            ResourcePoolValue::IpAddress(association.loopback_ip)
        );
    }

    // All three addresses are committed. A membership writer must not block a later read
    // of the tenant and service ports or cause either port to request another grant.
    let writer = lock_instance(&fixture.env, instance).await?;
    let repeated =
        tokio::time::timeout(Duration::from_secs(5), render(&fixture.env.api, dpu)).await??;
    writer.rollback().await?;
    assert_eq!(repeated.admin_interface, response.admin_interface);
    assert_eq!(repeated.tenant_interfaces, response.tenant_interfaces);
    assert_eq!(repeated.service_interfaces, response.service_interfaces);
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 4);
    assert_eq!(fixture.provider.local.provisioned_count(), 3);
    fixture.stop().await
}

/// A shutdown and the GET deadline can both arrive while the allocator cancels a live grant.
/// The caller must receive the first interruption even when saving cancellation takes longer.
#[crate::sqlx_test]
async fn render_preserves_the_first_interruption_of_an_outstanding_grant(
    pool: PgPool,
) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start_ipv4_pool(pool, VPC_DPU_LOOPBACK).await?;
    let host = api_fixtures::create_managed_host_multi_dpu(&fixture.env, 1).await;
    let dpu = host.dpu_ids[0];
    let vpc = enable_admin_loopbacks(&mut fixture).await?;
    let mut cancelled = HashSet::new();
    for (first, diagnostic) in [
        (
            tonic::Code::Cancelled,
            "DPU network configuration was cancelled",
        ),
        (
            tonic::Code::DeadlineExceeded,
            "DPU network configuration timed out",
        ),
    ] {
        let pause = &fixture.provider.allocate_pause;
        pause.pause_next.store(true, Ordering::SeqCst);
        let mut get = Box::pin(render(&fixture.env.api, dpu));
        let started = spend_render_budget(&fixture.env, &mut get, Duration::from_secs(22)).await?;
        tokio::select! {
            result = &mut get => { eyre::bail!("GET finished before its provider reply: {result:?}"); }
            entered = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => entered?,
        }
        let original = receipt(&fixture.env.pool, dpu, vpc).await?;
        assert_eq!(original.state, AllocationState::Pending);
        assert!(matches!(
            original.source,
            AllocationSource::Remote { result: None, .. }
        ));
        assert_eq!(fixture.provider.local.provisioned_count(), 1);

        // Hold only this request. PostgreSQL can tell us when the first interruption
        // has reached its cancellation write, before we deliver the other signal.
        let mut writer = fixture.env.db_txn().await;
        let blocker: i32 = sqlx::query_scalar(
            "SELECT pg_backend_pid() FROM resource_pool_allocations WHERE allocation_id = $1 FOR UPDATE",
        ).bind(original.allocation_id).fetch_one(&mut *writer).await?;
        let deadline = started + Duration::from_secs(30);
        let advance_to = async |target: tokio::time::Instant| {
            tokio::time::pause();
            tokio::time::advance(target.saturating_duration_since(tokio::time::Instant::now()))
                .await;
            tokio::time::resume();
        };
        // Leave the real provider and SQL setup time to run, then approach the deadline.
        // Crossing it while the UPDATE waits must fit inside the separate cancellation-write budget.
        advance_to(deadline - Duration::from_secs(3)).await;
        let after_deadline = deadline + Duration::from_millis(2);
        if first == tonic::Code::Cancelled {
            assert!(tokio::time::Instant::now() < deadline);
            fixture.env.api.cancel_token.cancel();
        } else {
            advance_to(after_deadline).await;
        }
        tokio::select! {
            result = &mut get => { eyre::bail!("GET missed its blocked cancellation write: {result:?}"); }
            _ = wait_for_blocked_query(&fixture.env.pool, blocker, "UPDATE resource_pool_allocations") => {}
        }
        if first == tonic::Code::Cancelled {
            advance_to(after_deadline).await;
        } else {
            fixture.env.api.cancel_token.cancel();
        }
        writer.rollback().await?;
        let error = tokio::time::timeout(Duration::from_secs(5), get)
            .await?
            .expect_err("the reservation outlived its GET");
        assert_eq!(error.code(), first);
        assert_eq!(error.message(), diagnostic);
        pause.resume.notify_waiters();
        let unused = receipt(&fixture.env.pool, dpu, vpc).await?;
        assert_eq!(unused.allocation_id, original.allocation_id);
        assert_eq!(unused.state, AllocationState::CancelRequested);
        assert!(
            db::vpc_dpu_loopback::find(&fixture.env.pool, &dpu, &vpc)
                .await?
                .is_none()
        );

        // A restarted API recovers the original request without redispatching its allocation.
        fixture
            .initialize(PoolDefinitionSource::SeedConfiguration)
            .await?;
        fixture
            .remote(VPC_DPU_LOOPBACK)
            .reconcile(unused.allocation_id, &fixture.cancel)
            .await?;
        assert_eq!(
            receipt(&fixture.env.pool, dpu, vpc).await?.state,
            AllocationState::Cancelled
        );
        assert!(cancelled.insert(unused.allocation_id));
        assert_eq!(
            fixture.provider.allocations.load(Ordering::SeqCst),
            cancelled.len()
        );
        assert_eq!(fixture.provider.local.provisioned_count(), 0);
    }

    let config = render(&fixture.env.api, dpu).await?;
    let attached = receipt(&fixture.env.pool, dpu, vpc).await?;
    assert!(!cancelled.contains(&attached.allocation_id));
    assert_eq!(attached.state, AllocationState::Attached);
    let address = db::vpc_dpu_loopback::find(&fixture.env.pool, &dpu, &vpc)
        .await?
        .expect("attached loopback")
        .loopback_ip;
    assert_eq!(
        config.admin_interface.expect("Admin port").addresses[0].tenant_vrf_loopback_ip,
        Some(address.to_string())
    );
    fixture.stop().await
}

/// A host can return to Admin while the provider is reserving its tenant address.
#[crate::sqlx_test]
async fn render_discards_a_loopback_when_the_host_changes_networks(
    pool: PgPool,
) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start_ipv4_pool(pool, VPC_DPU_LOOPBACK).await?;
    let (host, _, tenant_vpc) = tenant_host(&fixture.env, 1).await?;
    let dpu = host.dpu_ids[0];
    // The selected provider is already registered. A disabled render must leave it idle.
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let disabled = render(&fixture.env.api, dpu).await?;
    assert!(
        disabled.tenant_interfaces[0].addresses[0]
            .tenant_vrf_loopback_ip
            .is_none()
    );
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 0);
    Arc::make_mut(&mut fixture.env.config)
        .fnn
        .as_mut()
        .unwrap()
        .use_vpc_vrf_loopback = true;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;

    // A renderer that cannot build an FNN response must find the missing ASN before
    // asking the provider for an address. Restore it for the live configuration change below.
    let asn = db::machine::get_asn(&fixture.env.pool, &dpu.into())
        .await?
        .expect("FNN DPU has an ASN");
    sqlx::query("UPDATE machines SET asn = NULL WHERE id = $1")
        .bind(dpu)
        .execute(&fixture.env.pool)
        .await?;
    let error = render(&fixture.env.api, dpu)
        .await
        .expect_err("FNN needs an ASN");
    assert_eq!(error.code(), tonic::Code::Internal);
    assert!(
        error.message().contains("has not been assigned an ASN"),
        "{error}"
    );
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 0);
    assert!(
        db::resource_pool::remote::latest_for_owner_slot(
            &fixture.env.pool,
            OwnerType::Machine,
            &dpu.to_string(),
            &VpcDpuLoopback::allocation_slot(&tenant_vpc),
        )
        .await?
        .is_none()
    );
    sqlx::query("UPDATE machines SET asn = $1 WHERE id = $2")
        .bind(i64::from(asn))
        .bind(dpu)
        .execute(&fixture.env.pool)
        .await?;

    // A provider call must leave the exclusive routing lock available and allow a host
    // network change to commit. The refreshed configuration no longer needs the tenant grant.
    let (response, pending) = render_while_paused(&fixture, dpu, async {
        let mut txn = fixture.env.db_txn().await;
        assert!(db::tenant_prefix_overlap::try_lock_checks(&mut txn).await?);
        txn.rollback().await?;
        let pending = receipt(&fixture.env.pool, dpu, tenant_vpc).await?;
        assert_eq!(pending.state, AllocationState::Pending);
        assert!(matches!(
            &pending.source,
            AllocationSource::Remote { result: None, .. }
        ));
        assert_eq!(fixture.provider.local.provisioned_count(), 1);
        set_host_use_admin_network(&fixture.env, host.id, true).await;
        Ok(pending)
    })
    .await?;
    let response = response?;
    assert!(response.use_admin_network);
    assert!(response.tenant_interfaces.is_empty());
    assert!(
        db::vpc_dpu_loopback::find(&fixture.env.pool, &dpu, &tenant_vpc)
            .await?
            .is_none()
    );
    let unused = receipt(&fixture.env.pool, dpu, tenant_vpc).await?;
    assert_eq!(unused.allocation_id, pending.allocation_id);
    assert_eq!(unused.state, AllocationState::CancelRequested);

    // Recovery frees the exact grant. A later tenant render can reserve and attach a fresh one.
    fixture
        .remote(VPC_DPU_LOOPBACK)
        .reconcile(unused.allocation_id, &fixture.cancel)
        .await?;
    let cancelled = receipt(&fixture.env.pool, dpu, tenant_vpc).await?;
    assert_eq!(cancelled.allocation_id, pending.allocation_id);
    assert_eq!(cancelled.state, AllocationState::Cancelled);
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    set_host_use_admin_network(&fixture.env, host.id, false).await;
    let retry = render(&fixture.env.api, dpu).await?;
    let attached = receipt(&fixture.env.pool, dpu, tenant_vpc).await?;
    assert_ne!(attached.allocation_id, pending.allocation_id);
    assert_eq!(attached.state, AllocationState::Attached);
    let association = db::vpc_dpu_loopback::find(&fixture.env.pool, &dpu, &tenant_vpc)
        .await?
        .expect("retried render attached the new grant");
    assert_eq!(
        retry.tenant_interfaces[0].addresses[0]
            .tenant_vrf_loopback_ip
            .as_deref()
            .unwrap(),
        association.loopback_ip.to_string()
    );
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.provider.local.provisioned_count(), 1);
    fixture.stop().await
}

/// A stale service grant must enter cleanup before the GET asks for a still-needed tenant grant.
#[crate::sqlx_test]
async fn render_cancels_removed_service_before_requesting_the_tenant_loopback(
    pool: PgPool,
) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start_ipv4_pool(pool, VPC_DPU_LOOPBACK).await?;
    let (host, instance, tenant_vpc) = tenant_host(&fixture.env, 1).await?;
    let dpu = host.dpu_ids[0];
    let service_vpc = create_service_vpc(&fixture.env).await?;
    mark_host_dpf_ingested(&fixture.env, host.id).await;
    add_service_port(&fixture.env, instance, dpu, service_vpc, "192.2.4.0/24", 0).await?;
    let config = Arc::make_mut(&mut fixture.env.config);
    config.fnn.as_mut().unwrap().use_vpc_vrf_loopback = true;
    config.dpu_config.service_vpc_slot_count = 1;
    config.site_global_vpc_vni = None;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;

    let (response, cancelled_id) = render_while_paused(&fixture, dpu, async {
        let pending = receipt(&fixture.env.pool, dpu, service_vpc).await?;
        assert_eq!(pending.state, AllocationState::Pending);
        super::replace_service_vpc_endpoints(&fixture.env, instance, &[]).await;

        // Hold the tenant grant as well so a cancel deferred until GET exit cannot pass.
        let pause = &fixture.provider.allocate_pause;
        pause.pause_next.store(true, Ordering::SeqCst);
        pause.resume.notify_one();
        pause.entered.notified().await;
        assert_eq!(
            receipt(&fixture.env.pool, dpu, tenant_vpc).await?.state,
            AllocationState::Pending
        );
        let stale = receipt(&fixture.env.pool, dpu, service_vpc).await?;
        assert_eq!(stale.allocation_id, pending.allocation_id);
        assert_eq!(stale.state, AllocationState::CancelRequested);
        Ok(stale.allocation_id)
    })
    .await?;
    let response = response?;
    assert!(response.service_interfaces.is_empty());
    let attached = db::vpc_dpu_loopback::find(&fixture.env.pool, &dpu, &tenant_vpc)
        .await?
        .expect("the same GET completed the tenant port");
    assert_eq!(
        response.tenant_interfaces[0].addresses[0].tenant_vrf_loopback_ip,
        Some(attached.loopback_ip.to_string())
    );
    assert!(
        db::vpc_dpu_loopback::find(&fixture.env.pool, &dpu, &service_vpc)
            .await?
            .is_none()
    );
    fixture
        .remote(VPC_DPU_LOOPBACK)
        .reconcile(cancelled_id, &fixture.cancel)
        .await?;
    assert_eq!(fixture.provider.local.provisioned_count(), 1);
    fixture.stop().await
}

/// A provider-assigned IPv6 loopback needs complete Admin IPv6 configuration to appear on that port.
#[crate::sqlx_test]
#[allow(deprecated)] // The IPv4 compatibility field must stay empty for an IPv6 loopback.
async fn admin_ipv6_loopbacks_require_complete_ipv6_configuration(
    pool: PgPool,
) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start_ipv6_pool(pool, VPC_DPU_LOOPBACK).await?;
    let host = api_fixtures::create_managed_host_multi_dpu(&fixture.env, 1).await;
    let dpu = host.dpu_ids[0];
    let admin_vpc = enable_admin_loopbacks(&mut fixture).await?;

    let error = render(&fixture.env.api, dpu)
        .await
        .expect_err("the grant cannot appear in this response");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(
        error
            .message()
            .contains("complete admin IPv6 configuration"),
        "{error}"
    );
    assert!(
        db::vpc_dpu_loopback::find(&fixture.env.pool, &dpu, &admin_vpc)
            .await?
            .is_none()
    );
    let unused = receipt(&fixture.env.pool, dpu, admin_vpc).await?;
    assert_eq!(unused.state, AllocationState::CancelRequested);
    assert!(
        matches!(unused.source, AllocationSource::Remote {result: Some(AllocationResult::Allocated(grant)), ..}
        if matches!(grant.value, ResourcePoolValue::IpAddress(std::net::IpAddr::V6(_))))
    );
    fixture
        .remote(VPC_DPU_LOOPBACK)
        .reconcile(unused.allocation_id, &fixture.cancel)
        .await?;
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    // Add IPv6 to this same Admin interface. The next grant must be published on its IPv6 entry.
    let snapshot = host.snapshot(&mut fixture.env.db_reader()).await;
    let primary = snapshot
        .host_snapshot
        .status
        .interfaces
        .iter()
        .find(|iface| iface.primary_interface)
        .expect("primary Admin interface");
    sqlx::query("INSERT INTO network_prefixes (segment_id, prefix, num_reserved, svi_ip) VALUES ($1, '2001:db8:9::/64', 3, '2001:db8:9::2')")
        .bind(primary.segment_id).execute(&fixture.env.pool).await?;
    fixture
        .env
        .api
        .assign_static_address(Request::new(forge::AssignStaticAddressRequest {
            interface_id: Some(primary.id),
            ip_address: "2001:db8:9::40".into(),
        }))
        .await?;
    let admin = render(&fixture.env.api, dpu)
        .await?
        .admin_interface
        .expect("Admin port");
    let attached = db::vpc_dpu_loopback::find(&fixture.env.pool, &dpu, &admin_vpc)
        .await?
        .expect("attached IPv6 grant");
    assert!(attached.loopback_ip.is_ipv6());
    let saved = receipt(&fixture.env.pool, dpu, admin_vpc).await?;
    assert_ne!(saved.allocation_id, unused.allocation_id);
    assert_eq!(saved.state, AllocationState::Attached);
    assert!(
        matches!(saved.source, AllocationSource::Remote { result: Some(AllocationResult::Allocated(grant)), .. } if grant.value == ResourcePoolValue::IpAddress(attached.loopback_ip))
    );
    assert_eq!(admin.tenant_vrf_loopback_ip, None);
    let [ipv4, ipv6] = admin.addresses.as_slice() else {
        eyre::bail!("expected a dual-stack admin port: {admin:?}");
    };
    assert_eq!(ipv4.tenant_vrf_loopback_ip, None);
    assert_eq!(ipv6.ip, "2001:db8:9::40");
    assert_eq!(
        ipv6.tenant_vrf_loopback_ip,
        Some(attached.loopback_ip.to_string())
    );
    fixture.stop().await
}

/// Deletion waits for the Admin generation, which keeps an active service port on the secondary DPU.
#[crate::sqlx_test]
async fn force_delete_can_allocate_the_missing_admin_loopback(pool: PgPool) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start_ipv4_pool(pool, VPC_DPU_LOOPBACK).await?;
    let (host, instance, tenant_vpc) = tenant_host(&fixture.env, 2).await?;
    let (primary, secondary) = dpu_roles(&fixture.env, &host).await;
    let service_vpc = create_service_vpc(&fixture.env).await?;
    mark_host_dpf_ingested(&fixture.env, host.id).await;
    add_service_port(
        &fixture.env,
        instance,
        secondary,
        service_vpc,
        "192.2.4.0/24",
        0,
    )
    .await?;
    let config = Arc::make_mut(&mut fixture.env.config);
    config.dpu_config.restart_ovs_on_use_admin_network_change = true;
    config.dpu_config.service_vpc_slot_count = 1;
    config.site_global_vpc_vni = None;
    let admin_vpc = enable_admin_loopbacks(&mut fixture).await?;
    let env = &fixture.env;

    // Orphan consent allows deletion to start. The requested ACK keeps the instance
    // and its active service attachment around while the two DPUs fetch Admin.
    let delete = forge::AdminForceDeleteMachineRequest {
        host_query: host.id.to_string(),
        allow_delete_with_instance: true,
        wait_for_instance_dpu: true,
        allow_delete_with_orphaned_dpf_crds: true,
        ..Default::default()
    };
    assert!(
        !env.api
            .admin_force_delete_machine(Request::new(delete.clone()))
            .await?
            .get_ref()
            .all_done
    );
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 0);

    let snapshot = host.snapshot(&mut env.db_reader()).await;
    assert!(matches!(
        snapshot.host_snapshot.state.value,
        ManagedHostState::ForceDeletion
    ));
    assert_eq!(
        snapshot.host_snapshot.force_delete_requires_admin_ack,
        Some(true)
    );
    assert!(!snapshot.managed_host_network_config_version_synced());

    let mut grants = Vec::new();
    for dpu in [primary, secondary] {
        let response = render(&env.api, dpu).await?;
        assert!(response.use_admin_network);
        assert_eq!(response.is_primary_dpu, dpu == primary);
        assert!(response.tenant_interfaces.is_empty());
        assert!(
            db::resource_pool::remote::latest_for_owner_slot(
                &env.pool,
                OwnerType::Machine,
                &dpu.to_string(),
                &VpcDpuLoopback::allocation_slot(&tenant_vpc)
            )
            .await?
            .is_none()
        );
        assert!(
            db::vpc_dpu_loopback::find(&env.pool, &dpu, &tenant_vpc)
                .await?
                .is_none()
        );
        let admin = response.admin_interface.as_ref().expect("Admin interface");
        let mut ports = vec![(admin_vpc, &admin.addresses[0].tenant_vrf_loopback_ip)];
        if dpu == primary {
            assert!(response.service_interfaces.is_empty());
        } else {
            let [service] = response.service_interfaces.as_slice() else {
                panic!(
                    "the active service port must remain in the secondary's Admin configuration"
                );
            };
            assert_eq!(service.vpc_id, Some(service_vpc));
            assert_eq!(service.slot_index, 0);
            assert_eq!(service.link_prefix, "192.2.4.0/31");
            ports.push((service_vpc, &service.tenant_vrf_loopback_ip));
        }
        for (vpc, address) in ports {
            let association = db::vpc_dpu_loopback::find(&env.pool, &dpu, &vpc)
                .await?
                .expect("rendered loopback");
            assert_eq!(
                address.as_deref().unwrap(),
                association.loopback_ip.to_string()
            );
            let grant = receipt(&env.pool, dpu, vpc).await?;
            assert_eq!(grant.state, AllocationState::Attached);
            grants.push((dpu, vpc, grant));
        }
        api_fixtures::network_configured_with_health(env, &dpu, None).await;
    }

    // The next delete releases both Admin grants and the secondary's exact service grant.
    assert!(
        env.api
            .admin_force_delete_machine(Request::new(delete))
            .await?
            .get_ref()
            .all_done
    );
    for (dpu, vpc, grant) in grants {
        assert!(
            db::vpc_dpu_loopback::find(&env.pool, &dpu, &vpc)
                .await?
                .is_none()
        );
        let queued = receipt(&env.pool, dpu, vpc).await?;
        assert_eq!(queued.allocation_id, grant.allocation_id);
        assert_eq!(queued.source, grant.source);
        assert_eq!(queued.state, AllocationState::ReleaseRequested);
        fixture
            .remote(VPC_DPU_LOOPBACK)
            .reconcile(grant.allocation_id, &fixture.cancel)
            .await?;
    }
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 3);
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    fixture.stop().await
}

/// During force deletion a live DPU retries after its Admin ACK. A removed DPU receives NotFound.
#[crate::sqlx_test]
async fn force_delete_rejects_new_loopbacks_after_the_dpu_acknowledges(
    pool: PgPool,
) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start_ipv4_pool(pool, VPC_DPU_LOOPBACK).await?;
    let (host, _, _) = tenant_host(&fixture.env, 2).await?;
    let (primary, secondary) = dpu_roles(&fixture.env, &host).await;

    // Only the primary acknowledges the forced Admin generation. The secondary keeps
    // the group alive long enough for the site to enable loopbacks on a later GET.
    let delete = forge::AdminForceDeleteMachineRequest {
        host_query: host.id.to_string(),
        allow_delete_with_instance: true,
        wait_for_instance_dpu: true,
        ..Default::default()
    };
    assert!(
        !fixture
            .env
            .api
            .admin_force_delete_machine(Request::new(delete.clone()))
            .await?
            .get_ref()
            .all_done
    );
    let generation = render(&fixture.env.api, primary)
        .await?
        .managed_host_config_version;
    let admin_vpc = enable_admin_loopbacks(&mut fixture).await?;
    let env = &fixture.env;

    // The provider reserves the missing loopback before the primary reports the delivered generation.
    let (result, id) = render_while_paused(&fixture, primary, async {
        let pending = receipt(&env.pool, primary, admin_vpc).await?;
        assert_eq!(pending.state, AllocationState::Pending);
        super::record_dpu_network_status(env, primary, Some(generation.clone())).await;
        Ok(pending.allocation_id)
    })
    .await?;
    let stale = result.expect_err("the ACK discharged the need for this allocation");
    assert_eq!(stale.code(), tonic::Code::FailedPrecondition);
    assert!(stale.message().contains("being force deleted"), "{stale}");
    let unused = receipt(&env.pool, primary, admin_vpc).await?;
    assert_eq!(unused.allocation_id, id);
    assert_eq!(unused.state, AllocationState::CancelRequested);
    fixture
        .remote(VPC_DPU_LOOPBACK)
        .reconcile(id, &fixture.cancel)
        .await?;
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    let snapshot = host.snapshot(&mut env.db_reader()).await;
    assert!(matches!(
        snapshot.host_snapshot.state.value,
        ManagedHostState::ForceDeletion
    ));
    assert_eq!(
        snapshot.host_snapshot.force_delete_requires_admin_ack,
        Some(true)
    );
    assert!(!snapshot.managed_host_network_config_version_synced());
    let primary_snapshot = snapshot
        .dpu_snapshots
        .iter()
        .find(|dpu| dpu.id == primary)
        .unwrap();
    assert!(
        primary_snapshot.managed_host_network_config_version_synced(
            snapshot.host_snapshot.network_config.version
        )
    );

    let error = render(&env.api, primary)
        .await
        .expect_err("this DPU already acknowledged Admin");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("being force deleted"), "{error}");
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 1);
    assert!(
        db::vpc_dpu_loopback::find(&env.pool, &primary, &admin_vpc)
            .await?
            .is_none()
    );
    let cancelled = receipt(&env.pool, primary, admin_vpc).await?;
    assert_eq!(cancelled.allocation_id, id);
    assert_eq!(cancelled.state, AllocationState::Cancelled);

    // The secondary's ACK lets final deletion remove the group before its provider reply arrives.
    let (result, id) = render_while_paused(&fixture, secondary, async {
        let pending = receipt(&env.pool, secondary, admin_vpc).await?;
        super::record_dpu_network_status(env, secondary, Some(generation)).await;
        let deleted = env
            .api
            .admin_force_delete_machine(Request::new(delete))
            .await?;
        assert!(deleted.get_ref().all_done);
        assert!(
            db::machine::find_dpu_id(&env.pool, &secondary)
                .await?
                .is_none()
        );
        Ok(pending.allocation_id)
    })
    .await?;
    assert_eq!(result.unwrap_err().code(), tonic::Code::NotFound);

    // A first render can also read the live snapshot above before deletion, then
    // select a missing loopback and try to lock the group after deletion commits.
    let mut initial = RenderLoopbacks::new(&env.api, secondary, true);
    let mut txn = env.db_txn().await;
    assert!(
        initial
            .address(
                &mut txn,
                admin_vpc,
                LoopbackInterface::Admin { ipv6: false }
            )
            .await?
            .is_none()
    );
    let secondary_snapshot = snapshot
        .dpu_snapshots
        .iter()
        .find(|dpu| dpu.id == secondary)
        .unwrap();
    let error = initial
        .finish_pass(&mut txn, &snapshot, secondary_snapshot)
        .await
        .expect_err("the initially rendered DPU has been deleted");
    assert_eq!(tonic::Status::from(error).code(), tonic::Code::NotFound);
    txn.rollback().await?;

    let unused = receipt(&env.pool, secondary, admin_vpc).await?;
    assert_eq!(unused.allocation_id, id);
    assert_eq!(unused.state, AllocationState::CancelRequested);
    fixture
        .remote(VPC_DPU_LOOPBACK)
        .reconcile(id, &fixture.cancel)
        .await?;
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    fixture.stop().await
}

/// Hold the final loopback INSERT and observe the actual topology writer blocked
/// behind that renderer. Releasing the gate lets the GET commit before the writer.
async fn render_before_topology_writer<T: std::fmt::Debug>(
    env: &TestEnv,
    dpu: DpuMachineId,
    writer: impl Future<Output = Result<T, tonic::Status>>,
    writer_sql: &str,
) -> eyre::Result<forge::ManagedHostNetworkConfigResponse> {
    let mut gate = env.db_txn().await;
    sqlx::query("LOCK TABLE vpc_dpu_loopbacks IN SHARE MODE")
        .execute(&mut *gate)
        .await?;
    let gate_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    let mut get = Box::pin(render(&env.api, dpu));
    let render_pid = tokio::select! {
        result = &mut get => panic!("GET finished before its loopback INSERT: {result:?}"),
        pid = wait_for_blocked_query(&env.pool, gate_pid, "INSERT INTO vpc_dpu_loopbacks") => pid,
    };
    tokio::pin!(writer);
    tokio::select! {
        result = &mut get => panic!("GET lost its attachment gate: {result:?}"),
        result = &mut writer => panic!("{writer_sql} passed the renderer: {result:?}"),
        _ = wait_for_blocked_query(&env.pool, render_pid, writer_sql) => {}
    }
    gate.commit().await?;
    let response = get.await?;
    writer.await?;
    Ok(response)
}

/// A secondary DPU uses the primary host interface for Admin. An address move on that
/// interface must wait until the refreshed render has attached its grant and committed.
#[crate::sqlx_test]
async fn admin_address_move_waits_for_secondary_dpu_attachment(pool: PgPool) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start_ipv4_pool(pool, VPC_DPU_LOOPBACK).await?;
    let host = api_fixtures::create_managed_host_multi_dpu(&fixture.env, 2).await;
    let (primary, secondary) = dpu_roles(&fixture.env, &host).await;
    let admin_vpc = enable_admin_loopbacks(&mut fixture).await?;
    let env = &fixture.env;
    let snapshot = host.snapshot(&mut env.db_reader()).await;
    let interface = snapshot
        .host_snapshot
        .status
        .interfaces
        .iter()
        .find(|iface| iface.primary_interface && iface.attached_dpu_machine_id == Some(primary))
        .expect("primary host interface supplies the secondary DPU's Admin addresses");

    let address = "192.0.1.200";
    let assign = env
        .api
        .assign_static_address(Request::new(forge::AssignStaticAddressRequest {
            interface_id: Some(interface.id),
            ip_address: address.into(),
        }));
    let response = render_before_topology_writer(
        env,
        secondary,
        assign,
        "SELECT segment_id FROM machine_interfaces",
    )
    .await?;
    let association = db::vpc_dpu_loopback::find(&env.pool, &secondary, &admin_vpc)
        .await?
        .expect("render committed the Admin loopback before the address move");
    assert_eq!(
        response.admin_interface.unwrap().addresses[0].tenant_vrf_loopback_ip,
        Some(association.loopback_ip.to_string())
    );
    assert_eq!(
        receipt(&env.pool, secondary, admin_vpc).await?.state,
        AllocationState::Attached
    );
    let moved = db::machine_interface::find_one(&env.pool, interface.id).await?;
    assert_ne!(moved.segment_id, interface.segment_id);
    assert!(moved.addresses.contains(&address.parse()?));
    fixture.stop().await
}

/// An explicit tenant locator comes from hardware discovery. Even an insecure host
/// report, which reads the boot interface without locking it, must wait for attachment.
#[crate::sqlx_test]
async fn host_rediscovery_waits_for_explicit_tenant_locator_attachment(
    pool: PgPool,
) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start_ipv4_pool(pool, VPC_DPU_LOOPBACK).await?;
    let (host, instance_id, vpc) = tenant_host(&fixture.env, 1).await?;
    let dpu = host.dpu_ids[0];
    let config = Arc::make_mut(&mut fixture.env.config);
    config.allow_insecure_discovery = true;
    config.fnn.as_mut().unwrap().use_vpc_vrf_loopback = true;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let env = &fixture.env;

    // Bind this tenant port to the existing locator, then schedule a fresh hardware report.
    let mut txn = env.db_txn().await;
    let snapshot = host.snapshot(&mut txn).await;
    let locator = snapshot.host_snapshot.get_device_locator_for_dpu_id(&dpu)?;
    let instance = snapshot.instance.expect("assigned instance");
    let mut network = instance.config.network.clone();
    network.interfaces[0].device_locator = Some(locator.clone());
    db::instance::update_network_config(
        txn.as_mut(),
        instance_id,
        instance.network_config_version,
        &network,
        false,
    )
    .await?;
    db::machine_topology::set_topology_update_needed(txn.as_mut(), &host.id.into(), true).await?;
    txn.commit().await?;

    // Keep the machine and MAC the same and change only the PCI device used for the locator.
    let host_snapshot = snapshot.host_snapshot;
    let interface = host_snapshot
        .status
        .interfaces
        .iter()
        .find(|iface| iface.attached_dpu_machine_id == Some(dpu))
        .expect("host interface");
    let mut hardware = host_snapshot
        .status
        .hardware_info
        .clone()
        .expect("discovered host");
    let device = hardware
        .network_interfaces
        .iter_mut()
        .find(|nic| nic.mac_address == interface.mac_address)
        .and_then(|nic| nic.pci_properties.as_mut())
        .expect("discovered DPU PCI device");
    device.device = "0xabba".into();
    assert_ne!(device.device, locator.device);
    let discovery = env
        .api
        .discover_machine(Request::new(rpc::MachineDiscoveryInfo {
            machine_interface_id: Some(interface.id),
            discovery_data: Some(rpc::DiscoveryData::Info(rpc::DiscoveryInfo::try_from(
                hardware,
            )?)),
            ..Default::default()
        }));
    let response = render_before_topology_writer(
        env,
        dpu,
        discovery,
        "UPDATE machine_topologies SET topology=",
    )
    .await?;
    let attached = db::vpc_dpu_loopback::find(&env.pool, &dpu, &vpc)
        .await?
        .expect("tenant loopback attached");
    assert_eq!(
        response.tenant_interfaces[0].addresses[0].tenant_vrf_loopback_ip,
        Some(attached.loopback_ip.to_string())
    );
    assert_eq!(
        receipt(&env.pool, dpu, vpc).await?.state,
        AllocationState::Attached
    );
    let fresh = host.snapshot(&mut env.db_reader()).await.host_snapshot;
    assert_eq!(fresh.get_device_locator_for_dpu_id(&dpu)?.device, "0xabba");

    // The same rediscovery can also win before the attachment guard. Check the stale render
    // against the committed topology. Unrelated GPU data must not affect either locator check.
    let mut txn = env.db_txn().await;
    sqlx::query(r#"UPDATE machine_topologies SET topology = jsonb_set(topology, '{discovery_data,Info,gpus}', '"invalid"'::jsonb) WHERE machine_id = $1"#)
        .bind(host.id).execute(txn.as_mut()).await?;
    db::vpc_dpu_loopback::lock_rendered_host_topology(&mut txn, &fresh, dpu).await?;
    let stale = db::vpc_dpu_loopback::lock_rendered_host_topology(&mut txn, &host_snapshot, dpu)
        .await
        .expect_err("the rediscovered NIC has a different locator");
    assert!(
        matches!(stale, db::DatabaseError::FailedPrecondition(message) if message.contains(&format!("device locator for DPU {dpu} changed")))
    );
    txn.rollback().await?;
    let next = render(&env.api, dpu).await?;
    assert!(next.use_admin_network && next.tenant_interfaces.is_empty());
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 1);
    fixture.stop().await
}

/// A failed attachment must leave the original grant available for cancellation, even when
/// the replacement DPU wants the same address or the database has begun attaching its receipt.
#[crate::sqlx_test]
async fn render_cancels_the_grant_if_attachment_fails(pool: PgPool) -> eyre::Result<()> {
    enum Failure {
        ReplaceDpu,
        RejectAssociation,
        BusyInstance,
        BusyHostInterface,
    }
    let mut fixture = RemotePoolFixture::start_ipv4_pool(pool, VPC_DPU_LOOPBACK).await?;
    let (host, instance, vpc) = tenant_host(&fixture.env, 1).await?;
    let dpu = host.dpu_ids[0];
    Arc::make_mut(&mut fixture.env.config)
        .fnn
        .as_mut()
        .unwrap()
        .use_vpc_vrf_loopback = true;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;

    // A host writer can block the first group lock while the DPU still exists.
    // The GET can retry without having acquired a provider grant for this pair.
    let mut writer = fixture.env.db_txn().await;
    db::machine::lock_by_id_for_update(writer.as_mut(), &host.id.into()).await?;
    let busy = render(&fixture.env.api, dpu)
        .await
        .expect_err("a writer holds the live DPU's host");
    assert_eq!(busy.code(), tonic::Code::FailedPrecondition);
    assert!(busy.message().contains("machine group is busy or changed"));
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 0);
    assert!(
        db::resource_pool::remote::latest_for_owner_slot(
            &fixture.env.pool,
            OwnerType::Machine,
            &dpu.to_string(),
            &VpcDpuLoopback::allocation_slot(&vpc),
        )
        .await?
        .is_none()
    );
    writer.rollback().await?;

    let busy_instance = format!("network configuration for instance {instance} is busy or changed");
    let busy_host = format!("DPU {dpu} host interfaces are busy or changed");
    for (failure, code, diagnostic) in [
        (
            Failure::ReplaceDpu,
            tonic::Code::FailedPrecondition,
            "lifetime changed",
        ),
        (
            Failure::RejectAssociation,
            tonic::Code::Internal,
            "reject_loopback_insert",
        ),
        (
            Failure::BusyInstance,
            tonic::Code::FailedPrecondition,
            busy_instance.as_str(),
        ),
        (
            Failure::BusyHostInterface,
            tonic::Code::FailedPrecondition,
            busy_host.as_str(),
        ),
    ] {
        let mut writer = None;
        let fail_attachment = async {
            let pending = receipt(&fixture.env.pool, dpu, vpc).await?;
            match failure {
                Failure::ReplaceDpu => {
                    // Reinsert the same ID while its interface still selects this VPC. The
                    // prepared request belongs to the previous creation time.
                    let replacement = "WITH removed AS (
                            DELETE FROM machines WHERE id = $1 RETURNING machines AS machine
                        ) INSERT INTO machines SELECT replacement.*
                        FROM removed, LATERAL jsonb_populate_record(
                            removed.machine, jsonb_build_object('created', clock_timestamp())
                        ) AS replacement";
                    assert_eq!(
                        sqlx::query(replacement)
                            .bind(dpu)
                            .execute(&fixture.env.pool)
                            .await?
                            .rows_affected(),
                        1
                    );
                }
                Failure::BusyInstance => {
                    // The provider issued a grant, but an in-flight writer owns membership
                    // through attachment. The GET must reject it while this lock is still held.
                    writer = Some(lock_instance(&fixture.env, instance).await?);
                }
                Failure::BusyHostInterface => {
                    // A topology writer holds the live host link across the reload.
                    // The GET must report contention while that link is still locked.
                    let mut txn = fixture.env.db_txn().await;
                    let links = db::machine_interface::find_by_machine_id_for_update(
                        txn.as_mut(),
                        &host.id.into(),
                    )
                    .await?;
                    assert!(
                        links
                            .iter()
                            .any(|link| link.attached_dpu_machine_id == Some(dpu))
                    );
                    writer = Some(txn);
                }
                Failure::RejectAssociation => {
                    // This insert comes after the receipt's Attached write in the same transaction.
                    sqlx::query("ALTER TABLE vpc_dpu_loopbacks ADD CONSTRAINT reject_loopback_insert CHECK (false)")
                        .execute(&fixture.env.pool).await?;
                }
            }
            Ok(pending.allocation_id)
        };
        let (result, request_id) = render_while_paused(&fixture, dpu, fail_attachment).await?;
        let error = result.expect_err("the original grant cannot be attached");
        assert_eq!(error.code(), code);
        if matches!(failure, Failure::RejectAssociation) {
            let source = std::error::Error::source(&error).expect("database diagnostic");
            assert!(source.to_string().contains(diagnostic), "{source}");
            sqlx::query("ALTER TABLE vpc_dpu_loopbacks DROP CONSTRAINT reject_loopback_insert")
                .execute(&fixture.env.pool)
                .await?;
        } else {
            assert!(error.message().contains(diagnostic), "{error}");
        }
        let unused = receipt(&fixture.env.pool, dpu, vpc).await?;
        assert_eq!(unused.allocation_id, request_id);
        assert_eq!(unused.state, AllocationState::CancelRequested);
        assert!(
            db::vpc_dpu_loopback::find(&fixture.env.pool, &dpu, &vpc)
                .await?
                .is_none()
        );
        if let Some(writer) = writer {
            writer.rollback().await?;
        }
        fixture
            .remote(VPC_DPU_LOOPBACK)
            .reconcile(request_id, &fixture.cancel)
            .await?;
        assert_eq!(fixture.provider.local.provisioned_count(), 0);
    }

    // The replacement still needs this exact pair. A fresh GET can now attach its own request.
    let response = render(&fixture.env.api, dpu).await?;
    let association = db::vpc_dpu_loopback::find(&fixture.env.pool, &dpu, &vpc)
        .await?
        .expect("replacement DPU loopback");
    assert_eq!(
        response.tenant_interfaces[0].addresses[0]
            .tenant_vrf_loopback_ip
            .as_deref()
            .unwrap(),
        association.loopback_ip.to_string()
    );
    assert_eq!(
        receipt(&fixture.env.pool, dpu, vpc).await?.state,
        AllocationState::Attached
    );
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 5);
    fixture.stop().await
}
