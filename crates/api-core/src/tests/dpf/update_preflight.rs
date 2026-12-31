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

//! Checks compatibility before automatic DPF updates queue or restart DPUs.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use carbide_dpf::types::HostDpfSnapshot;
use carbide_dpf::{DpfError, DpuDeploymentType, DpuPhase};
use carbide_instrument::testing::capture_logs_async;
use carbide_machine_controller::dpf::{
    DpfOperations, MockDpfOperations, validate_reprovision_compatibility,
};
use carbide_machine_controller::io::MachineStateControllerIO;
use carbide_redfish::libredfish::test_support::RedfishSimAction;
use carbide_utils::test_support::test_meter::TestMeter;
use carbide_uuid::machine::{AsMachineId, StableHostMachineId};
use libredfish::{PowerState, SystemPowerControl};
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::dpu_machine_update::{DpuMachineUpdate, OutdatedDpfDpu};
use model::expected_machine::ExpectedInterface;
use model::machine::{
    DecommissioningState, DpfState, FailureCause, InstallDpuOsState, Machine,
    MachineValidationContext, MachineValidationFilter, ManagedHostState, ReprovisionState,
};
use model::machine_update_module::{
    AutomaticFirmwareUpdateReference, DpuReprovisionInitiator, HOST_UPDATE_HEALTH_REPORT_SOURCE,
};
use model::test_support::dpu::{DPU_BF3_INFO_JSON, DPU_BF4_INFO_JSON};
use model::test_support::{HardwareInfoTemplate, nic_firmware};
use rpc::forge::dpu_reprovisioning_request::Mode;
use rpc::forge::forge_server::Forge;
use state_controller::controller::StateController;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{bf4_deployment_config, dpf_config, expect_dpf_service_inventory, phase_observation};
use crate::cfg::file::CarbideConfig;
use crate::machine_update_manager::MachineUpdateManager;
use crate::machine_update_manager::dpu_nic_firmware::DpuNicFirmwareUpdate;
use crate::machine_update_manager::machine_update_module::MachineUpdateModule;
use crate::tests::common::api_fixtures::instance::{
    default_os_config, default_tenant_config, single_interface_network_config,
};
use crate::tests::common::api_fixtures::{
    TestEnv, TestEnvOverrides, TestManagedHost, create_managed_host_with_config,
    create_managed_host_with_dpf_bf4, create_managed_host_with_dpf_multi,
    create_managed_host_with_dpf_multi_hw, create_test_env_with_overrides, get_config,
};
use crate::tests::common::postgres::{pending_at, wait_for_blocked_query};
use crate::tests::common::rpc_builder::{
    InstanceAllocationRequest, InstanceConfig, InstanceConfigExt,
};
use crate::tests::dpu_machine_update::{get_all_snapshots, update_nic_firmware_version};
use crate::tests::nic_firmware_operation::{idle_config, select_outdated_nics};

const TEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
enum LabelObservation {
    Current,
    Stale,
    Unavailable,
    AstraOnly,
}

struct Fixture {
    env: TestEnv,
    host: TestManagedHost,
    updater: DpuNicFirmwareUpdate,
    labels: Arc<Mutex<LabelObservation>>,
    outdated: Arc<Mutex<Vec<OutdatedDpfDpu>>>,
    label_reads: Arc<AtomicUsize>,
    verified_deployments: Arc<Mutex<Vec<DpuDeploymentType>>>,
    reject_next_reads: Arc<AtomicUsize>,
}

async fn fixture(pool: sqlx::PgPool) -> Fixture {
    fixture_with_deployment(pool, DpuDeploymentType::Bf4Generic, 1).await
}

async fn fixture_with_deployment(
    pool: sqlx::PgPool,
    deployment: DpuDeploymentType,
    dpu_count: usize,
) -> Fixture {
    fixture_with_config(pool, deployment, dpu_count, get_config()).await
}

/// Provision the host before enabling idle NIC updates. This isolates DPU
/// maintenance from initial NIC preparation at ingestion.
///
/// # Arguments
/// * `pool` - Database shared across controller restarts.
/// * `deployment` - DPF deployment and hardware used for ingestion.
/// * `dpu_count` - Number of DPUs attached to the same host.
/// * `slots` - Site's automatic update budget during reprovisioning.
/// * `enable_dpf` - Whether the restarted site offers DPF for reprovisioning.
async fn fixture_for_combined_update(
    pool: sqlx::PgPool,
    deployment: DpuDeploymentType,
    dpu_count: usize,
    slots: i32,
    enable_dpf: bool,
) -> Fixture {
    let mut config = idle_config();
    config.firmware_global.nic_firmware_updates_enabled = false;
    config
        .machine_updater
        .max_concurrent_machine_updates_absolute = Some(slots);
    let mut f = fixture_with_config(pool, deployment, dpu_count, config).await;
    let mut config = (*f.env.config).clone();
    config.firmware_global.nic_firmware_updates_enabled = true;
    config.dpf.enabled = enable_dpf;
    f.env = f.env.restart_with_config(config).await;
    f.host.api = f.env.api.clone();
    f.updater.config = f.env.config.clone();
    f
}

async fn fixture_with_config(
    pool: sqlx::PgPool,
    deployment: DpuDeploymentType,
    dpu_count: usize,
    mut config: CarbideConfig,
) -> Fixture {
    let labels = Arc::new(Mutex::new(LabelObservation::Current));
    let outdated = Arc::new(Mutex::new(Vec::<OutdatedDpfDpu>::new()));
    let label_reads = Arc::new(AtomicUsize::new(0));
    let verified_deployments = Arc::new(Mutex::new(Vec::new()));
    let reject_next_reads = Arc::new(AtomicUsize::new(0));
    let mut mock = MockDpfOperations::new();
    mock.expect_register_dpu_device()
        .returning(|_, _, _| Ok(()));
    mock.expect_set_dpu_node_host_machine_id()
        .returning(|_, _| Ok(()));
    mock.expect_register_dpu_node().returning(|_| Ok(()));
    mock.expect_release_maintenance_hold().returning(|_| Ok(()));
    mock.expect_is_reboot_required().returning(|_| Ok(false));
    // The fixture must observe `WaitingForReady` before completing DPU
    // discovery. Park each device there once so a controller iteration
    // with multiple hosts cannot skip that checkpoint.
    let mut observed_devices = HashSet::new();
    mock.expect_get_dpu_phase_observation()
        .returning(move |device, _| {
            Ok(phase_observation(
                if observed_devices.insert(device.to_string()) {
                    DpuPhase::NodeEffect
                } else {
                    DpuPhase::Ready
                },
            ))
        });
    mock.expect_deployment_type_for_dpu()
        .returning(move |_, astra_nics| {
            Ok(
                if astra_nics && deployment == DpuDeploymentType::Bf4Generic {
                    DpuDeploymentType::Bf4Astra
                } else {
                    deployment
                },
            )
        });
    let observed_labels = labels.clone();
    let reads = label_reads.clone();
    let deployments = verified_deployments.clone();
    let reject_reads = reject_next_reads.clone();
    mock.expect_verify_node_labels()
        .returning(move |_, deployment| {
            reads.fetch_add(1, Ordering::SeqCst);
            deployments.lock().unwrap().push(deployment);
            if reject_reads
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Ok(false);
            }
            match *observed_labels.lock().unwrap() {
                LabelObservation::Current => Ok(true),
                LabelObservation::Stale => Ok(false),
                LabelObservation::Unavailable => {
                    Err(DpfError::timeout("read DPUNode", "injected read failure"))
                }
                LabelObservation::AstraOnly => Ok(deployment == DpuDeploymentType::Bf4Astra),
            }
        });
    let observed_outdated = outdated.clone();
    mock.expect_find_outdated_dpus_dpf()
        .returning(move || Ok(observed_outdated.lock().unwrap().clone()));
    // Compatibility checks must not delete DPUs or change selector labels.
    mock.expect_reprovision_dpu().never();
    mock.expect_transfer_dpu_node_deployment_labels().never();
    expect_dpf_service_inventory(&mut mock);
    let dpf: Arc<dyn DpfOperations> = Arc::new(mock);
    config.dpf = dpf_config();
    // Configure both BF4 classes because preflight tests can add CX9 inventory after Generic provisioning.
    if deployment == DpuDeploymentType::Bf4Generic {
        // Enable deployment-scoped ServiceInterfaces because configuring bf4_astra requires them.
        config.dpf.deployment_scoped_service_interfaces = true;
        config.dpf.deployments.bf4_generic = Some(bf4_deployment_config("bf4-generic"));
        config.dpf.deployments.bf4_astra = Some(bf4_deployment_config("bf4-astra"));
    }
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config).with_dpf_sdk(dpf.clone()),
    )
    .await;
    let host = timeout(TEST_TIMEOUT, async {
        match deployment {
            DpuDeploymentType::Bf3 => create_managed_host_with_dpf_multi(&env, dpu_count).await,
            DpuDeploymentType::Bf4Generic => {
                create_managed_host_with_dpf_multi_hw(&env, dpu_count, DPU_BF4_INFO_JSON).await
            }
            _ => panic!("unsupported fixture deployment: {deployment:?}"),
        }
    })
    .await
    .expect("timed out during initial provisioning");
    outdated.lock().unwrap().push(OutdatedDpfDpu {
        dpu_machine_id: host.dpu_ids[0],
        target_source: "updated-bfb".to_string(),
    });
    let updater = DpuNicFirmwareUpdate {
        instrumentation: env.api.instrumentation.clone(),
        reported_wrong_versions: Mutex::new(HashSet::new()),
        metrics: None,
        config: env.config.clone(),
        dpf: Some(dpf),
    };
    label_reads.store(0, Ordering::SeqCst);
    Fixture {
        env,
        host,
        updater,
        labels,
        outdated,
        label_reads,
        verified_deployments,
        reject_next_reads,
    }
}

/// Incompatible labels and a failed Kubernetes read defer automatic requests.
/// A later successful check queues the update.
#[crate::sqlx_test]
async fn automatic_update_defers_incompatible_or_unavailable_dpf(pool: sqlx::PgPool) {
    let f = fixture(pool).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");
    for observation in [LabelObservation::Stale, LabelObservation::Unavailable] {
        *f.labels.lock().unwrap() = observation;
        let snapshots = get_all_snapshots(&f.env).await;
        let started = f
            .updater
            .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
            .await
            .unwrap();
        assert!(started.is_empty(), "{observation:?}");
        let mut txn = f.env.db_txn().await;
        assert!(
            f.host
                .dpu()
                .db_machine(&mut txn)
                .await
                .reprovision_requested
                .is_none(),
            "{observation:?}"
        );
        assert!(
            matches!(
                f.host.host().db_machine(&mut txn).await.state.value,
                ManagedHostState::Ready
            ),
            "{observation:?}"
        );
        txn.commit().await.unwrap();
    }
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 2);
    *f.labels.lock().unwrap() = LabelObservation::Current;
    let snapshots = get_all_snapshots(&f.env).await;
    assert_eq!(
        f.updater
            .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
            .await
            .unwrap(),
        HashSet::from([f.host.id.into()])
    );
    let request = f
        .host
        .dpu()
        .db_machine(&f.env.pool)
        .await
        .reprovision_requested
        .unwrap();
    assert!(request.started_at.is_none());
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 3);
}

/// The compatibility budget covers database reads and releases the reader
/// connection even while the database lock that blocked the read remains held.
#[crate::sqlx_test]
async fn automatic_update_times_out_blocked_inventory_and_recovers(pool: sqlx::PgPool) {
    let f = fixture(pool).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");
    let other_host = timeout(TEST_TIMEOUT, create_managed_host_with_dpf_bf4(&f.env))
        .await
        .expect("timed out provisioning the second deadline candidate");
    f.outdated.lock().unwrap().push(OutdatedDpfDpu {
        dpu_machine_id: other_host.dpu_ids[0],
        target_source: "updated-bfb".to_string(),
    });
    f.label_reads.store(0, Ordering::SeqCst);
    let snapshots = get_all_snapshots(&f.env).await;
    let reader_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(60))
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query(
                    "SELECT set_config('statement_timeout', '5s', false), \
                     set_config('lock_timeout', '0', false)",
                )
                .execute(connection)
                .await?;
                Ok(())
            })
        })
        .connect_with(f.env.pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    // The abandoned backend waits for this cap before exiting. Leave time for
    // both lock observations, and keep the 5s default on replacement sessions.
    // `deployment_reads_bound_server_work_and_preserve_operator_limits`
    // separately checks the production SQL cap.
    let (reader_pid, _): (i32, String) =
        sqlx::query_as("SELECT pg_backend_pid(), set_config('statement_timeout', '2s', false)")
            .fetch_one(&reader_pool)
            .await
            .unwrap();
    let mut blocker = f.env.db_txn().await;
    sqlx::query("LOCK TABLE expected_machines IN ACCESS EXCLUSIVE MODE")
        .execute(blocker.as_mut())
        .await
        .unwrap();
    let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(blocker.as_mut())
        .await
        .unwrap();
    let updating_hosts = HashSet::new();
    let admission =
        f.updater
            .start_updates(&reader_pool, &work_lock, 1, &updating_hosts, &snapshots);
    tokio::pin!(admission);
    let started_at = tokio::time::Instant::now();
    let blocked_pid = tokio::select! {
        result = &mut admission => panic!("inventory read did not wait for the table lock: {result:?}"),
        pid = wait_for_blocked_query(&f.env.pool, blocker_pid, "expected_machines") => pid,
    };
    assert_eq!(
        blocked_pid, reader_pid,
        "the original inventory read must remain blocked until observation"
    );
    // The real query is blocked. Admission must finish on its Tokio deadline,
    // before PostgreSQL's separate wall-clock cap can release the query.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(29).saturating_sub(started_at.elapsed())).await;
    assert!(
        futures::poll!(&mut admission).is_pending(),
        "blocked inventory must not fail before the compatibility deadline"
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    let timed_out_admission = timeout(Duration::from_millis(100), &mut admission)
        .await
        .expect("admission must stop on its deadline while the database query is still blocked")
        .unwrap();
    tokio::time::resume();
    assert_eq!(
        reader_pool.size(),
        0,
        "cancelled inventory read must release local capacity immediately"
    );
    let still_blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
         WHERE pid = $1 AND wait_event_type = 'Lock' \
         AND $2 = ANY(pg_blocking_pids(pid)))",
    )
    .bind(blocked_pid)
    .bind(blocker_pid)
    .fetch_one(&f.env.pool)
    .await
    .unwrap();
    assert!(
        still_blocked,
        "admission must stop before PostgreSQL releases the blocked query"
    );
    assert!(timed_out_admission.is_empty());
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 0);
    let connection = timeout(Duration::from_secs(5), reader_pool.acquire())
        .await
        .expect("cancelled inventory read must release the pool slot while its lock is held")
        .unwrap();
    drop(connection);
    timeout(Duration::from_secs(10), async {
        loop {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)")
                    .bind(blocked_pid)
                    .fetch_one(&f.env.pool)
                    .await
                    .unwrap();
            if !exists {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the cancelled backend must exit while its table blocker remains held");
    assert!(
        f.host
            .dpu()
            .db_machine(&f.env.pool)
            .await
            .reprovision_requested
            .is_none()
    );
    blocker.commit().await.unwrap();

    // The public compatibility check must return an operator's statement timeout.
    sqlx::query("SELECT set_config('statement_timeout', '100ms', false)")
        .execute(&reader_pool)
        .await
        .unwrap();
    let mut blocker = f.env.db_txn().await;
    sqlx::query("LOCK TABLE expected_machines IN ACCESS EXCLUSIVE MODE")
        .execute(blocker.as_mut())
        .await
        .unwrap();
    let error = timeout(
        Duration::from_secs(2),
        validate_reprovision_compatibility(
            &snapshots[&f.host.id],
            &f.host.dpu_ids,
            &reader_pool,
            &f.env.config.rack_profiles,
            &f.env.config.bluefield_bmc_rules,
            f.updater.dpf.as_deref().unwrap(),
        ),
    )
    .await
    .expect("a shorter operator timeout must remain effective")
    .unwrap_err();
    assert!(error.to_string().contains("statement timeout"), "{error}");
    blocker.commit().await.unwrap();

    let admitted = timeout(
        TEST_TIMEOUT,
        f.updater
            .start_updates(&reader_pool, &work_lock, 1, &HashSet::new(), &snapshots),
    )
    .await
    .expect("admission must recover after the inventory lock is released")
    .unwrap();
    assert_eq!(admitted.len(), 1);
    for host in [&f.host, &other_host] {
        assert_eq!(
            host.dpu()
                .db_machine(&f.env.pool)
                .await
                .reprovision_requested
                .is_some(),
            admitted.contains(&host.id),
            "{}",
            host.id
        );
    }
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 1);
    reader_pool.close().await;
}

/// A DPF-ingested BF3 with an old BMC uses network installation, so DPF labels
/// must not block its automatic update.
#[crate::sqlx_test]
async fn automatic_update_skips_dpf_preflight_for_legacy_reprovision(pool: sqlx::PgPool) {
    let f = fixture_for_combined_update(pool, DpuDeploymentType::Bf3, 1, 1, true).await;
    // The old BMC requires network installation even when the same window includes a NIC.
    select_outdated_nics(&f.env, &f.host, &[nic_firmware::target()]).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");
    let mut txn = f.env.db_txn().await;
    db::machine_topology::update_firmware_version_by_machine_id(
        txn.as_mut(),
        &f.host.dpu_ids[0].to_machine_id(),
        "BF-24.04",
        "test-bios",
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    *f.labels.lock().unwrap() = LabelObservation::Stale;
    let snapshots = get_all_snapshots(&f.env).await;
    let snapshot = &snapshots[&f.host.id];
    assert!(snapshot.host_snapshot.config.dpf.used_for_ingestion);
    assert_eq!(
        snapshot.dpu_snapshots[0]
            .status
            .bmc_info
            .firmware_version
            .as_deref(),
        Some("BF-24.04")
    );
    assert_eq!(
        f.updater
            .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
            .await
            .unwrap(),
        HashSet::from([f.host.id.into()])
    );
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 0);
    let queued = f
        .host
        .dpu()
        .db_machine(&f.env.pool)
        .await
        .reprovision_requested
        .unwrap();
    assert!(queued.started_at.is_none());

    // The approval list can change after this automatic request was queued.
    // Keep both updates unstarted until the operator supplies an approved version.
    let mut config = (*f.env.config).clone();
    config.dpu_config.dpu_nic_firmware_update_versions.clear();
    let blocked = f.env.restart_with_config(config).await;
    let bmc = snapshot.dpu_snapshots[0]
        .status
        .bmc_info
        .ip
        .unwrap()
        .to_string();
    let before = blocked.redfish_sim.timepoint();
    blocked
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    let deferred = f.host.snapshot(&mut blocked.db_reader()).await;
    assert_eq!(deferred.managed_state, ManagedHostState::Ready);
    assert!(matches!(deferred.host_snapshot.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::Wait { reason, .. })
            if reason.contains("dpu_config.dpu_nic_firmware_update_versions")));
    assert_eq!(
        deferred.dpu_snapshots[0].reprovision_requested.as_ref(),
        Some(&queued)
    );
    assert!(
        db::nic_firmware::idle::in_progress(&blocked.pool)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        blocked
            .redfish_sim
            .actions_since(&before)
            .for_host(&bmc)
            .is_empty()
    );

    let assert_http_boot_before_reset = |checkpoint| {
        let actions = f.env.redfish_sim.actions_since(&checkpoint).for_host(&bmc);
        let reset = actions
            .iter()
            .position(|action| matches!(action, RedfishSimAction::Power(_)))
            .expect("expected a DPU network-install reset");
        assert!(
            actions[..reset].contains(&RedfishSimAction::BootOnce(libredfish::Boot::UefiHttp)),
            "expected a one-time UEFI HTTP boot before the DPU reset, got {actions:?}"
        );
    };
    // A controller with the restored approval can send the original network-install request.
    f.env
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_http_boot_before_reset(before);
    let host = f.host.host().db_machine(&f.env.pool).await;
    let dpu = f.host.dpu().db_machine(&f.env.pool).await;
    let ManagedHostState::DPUReprovision { dpu_states } = host.state.value else {
        panic!("expected legacy reprovision, got {:?}", host.state.value);
    };
    assert_eq!(
        dpu_states.states.get(&f.host.dpu_ids[0]),
        Some(&ReprovisionState::WaitingForNetworkInstall)
    );
    let request = dpu.reprovision_requested.unwrap();
    assert_eq!(request.requested_at, queued.requested_at);
    assert!(request.started_at.is_some());
    assert_eq!(
        request.combined_route,
        Some(ReprovisionState::WaitingForNetworkInstall)
    );
    assert_ne!(
        dpu.status.last_reboot_requested,
        snapshot.dpu_snapshots[0].status.last_reboot_requested
    );
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 0);
    assert_eq!(
        db::nic_firmware::idle::in_progress(&f.env.pool)
            .await
            .unwrap(),
        HashSet::from([*f.host.id])
    );

    // Scout reported its reboot but never completed installation. Advance past
    // the discovery deadline and observe the same one-time boot on the retry.
    f.host.dpu().reboot_completed().await;
    let dpu = f.host.dpu().db_machine(&f.env.pool).await;
    crate::tests::common::api_fixtures::update_time_params(&f.env.pool, &dpu, 1, None).await;
    let retry = f.env.redfish_sim.timepoint();
    f.env
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_http_boot_before_reset(retry);
    let retried = f.host.dpu().db_machine(&f.env.pool).await;
    assert_eq!(retried.current_state(), dpu.current_state());
    assert_eq!(retried.reprovision_requested.as_ref(), Some(&request));
}

/// The first DPF reprovision of a PXE-ingested host can reserve its NIC even
/// when the site has no approved versions for a classic installation.
#[crate::sqlx_test]
async fn first_dpf_reprovision_reserves_qualified_nic_on_pxe_host(pool: sqlx::PgPool) {
    // PXE ingestion left no DPF resources. The first DPF install must register
    // the device and node before waiting for provisioning.
    let mut mock = MockDpfOperations::new();
    mock.expect_deployment_type_for_dpu()
        .returning(|_, _| Ok(DpuDeploymentType::Bf3));
    mock.expect_verify_node_labels().returning(|_, _| Ok(true));
    mock.expect_snapshot_host().returning(|_| {
        Ok(HostDpfSnapshot {
            dpu_node: None,
            dpu_devices: vec![],
            dpus: vec![],
        })
    });
    mock.expect_register_dpu_device()
        .once()
        .returning(|_, _, _| Ok(()));
    mock.expect_register_dpu_node().once().returning(|_| Ok(()));
    let initial = create_test_env_with_overrides(
        pool,
        TestEnvOverrides::default().with_dpf_sdk(Arc::new(mock)),
    )
    .await;
    let mut host_config = initial.managed_host_config();
    host_config.dpus[0].hardware_info_template = HardwareInfoTemplate::Custom(DPU_BF3_INFO_JSON);
    let host = create_managed_host_with_config(&initial, host_config).await;
    let dpf = host.host().db_machine(&initial.pool).await.config.dpf;
    assert!(dpf.enabled && !dpf.used_for_ingestion);
    // The ordinary update was queued before the site enabled DPF.
    let mut txn = initial.db_txn().await;
    assert!(
        db::dpu_machine_update::trigger_reprovisioning_for_managed_host(
            txn.as_mut(),
            &[DpuMachineUpdate {
                host_machine_id: host.id.into(),
                dpu_machine_id: host.dpu_ids[0],
                firmware_version: "old firmware".into(),
                dpf_managed: false,
            }],
        )
        .await
        .unwrap()
    );
    txn.commit().await.unwrap();

    let mut config = idle_config();
    config.dpf = dpf_config();
    config.dpu_config.dpu_nic_firmware_update_versions.clear();
    let env = initial.restart_with_config(config).await;
    select_outdated_nics(&env, &host, &[nic_firmware::target()]).await;
    let route = ReprovisionState::DpfStates {
        substate: DpfState::Reprovisioning,
    };
    let expected = host.new_dpu_reprovision_state(route.clone());
    env.run_machine_state_controller_iteration_until_state_condition_with_requeue(
        &host.id,
        4,
        false,
        |machine| machine.current_state() == &expected,
    )
    .await;
    let request = host
        .dpu()
        .db_machine(&env.pool)
        .await
        .reprovision_requested
        .unwrap();
    assert!(request.started_at.is_some());
    assert_eq!(request.combined_route, Some(route));
    assert_eq!(
        db::nic_firmware::idle::in_progress(&env.pool)
            .await
            .unwrap(),
        HashSet::from([*host.id])
    );

    let registered = host.new_dpu_reprovision_state(ReprovisionState::DpfStates {
        substate: DpfState::WaitingForReady { phase_detail: None },
    });
    env.run_machine_state_controller_iteration_until_state_condition_with_requeue(
        &host.id,
        4,
        false,
        |machine| machine.current_state() == &registered,
    )
    .await;
    let after = host.snapshot(&mut env.db_reader()).await;
    assert!(after.host_snapshot.config.dpf.used_for_ingestion);
    assert_eq!(
        after.dpu_snapshots[0].reprovision_requested.as_ref(),
        Some(&request)
    );
    assert_eq!(
        db::nic_firmware::idle::in_progress(&env.pool)
            .await
            .unwrap(),
        HashSet::from([*host.id])
    );
}

/// Direct BF4 verification on the classic fallback lets a healthy sibling advance
/// while a missing installed member waits for its own live readback.
#[crate::sqlx_test]
async fn automatic_bf4_classic_fallback_verifies_installed_nic(pool: sqlx::PgPool) {
    let f = fixture_for_combined_update(pool, DpuDeploymentType::Bf4Generic, 2, 1, true).await;
    f.outdated.lock().unwrap().push(OutdatedDpfDpu {
        dpu_machine_id: f.host.dpu_ids[1],
        target_source: "updated-bfb".into(),
    });
    select_outdated_nics(&f.env, &f.host, &[nic_firmware::target()]).await;
    let discovered = "24.35.2000";
    let mut setup = f.env.db_txn().await;
    for id in &f.host.dpu_ids {
        update_nic_firmware_version(setup.as_mut(), id, discovered)
            .await
            .unwrap();
    }
    setup.commit().await.unwrap();
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .unwrap();
    let snapshots = get_all_snapshots(&f.env).await;
    assert_eq!(
        f.updater
            .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
            .await
            .unwrap(),
        HashSet::from([f.host.id.into()])
    );

    let mut config = (*f.env.config).clone();
    config.dpf.enabled = false;
    let fallback = f.env.restart_with_config(config).await;
    let install = ReprovisionState::InstallDpuOs {
        substate: InstallDpuOsState::InstallingBFB,
    };
    let classic = f.host.new_dpus_reprovision_state(&[&install; 2]);
    fallback
        .run_machine_state_controller_iteration_until_state_condition_with_requeue(
            &f.host.id,
            4,
            false,
            |machine| machine.current_state() == &classic,
        )
        .await;
    // Resume after the classic install and its verified restart. The simulator's
    // BF3 collection omits the BF4 member and reports a different NIC version.
    let installed = "24.42.1000";
    let mut txn = fallback.db_txn().await;
    for dpu in f.host.dpu_db_machines(&fallback.pool).await {
        assert_eq!(dpu.reported_nic_firmware_version(), Some(discovered));
        let reboot = dpu.status.last_reboot_requested.unwrap();
        assert_eq!(
            db::machine::update_restart_verification_status(
                &dpu.id,
                reboot,
                Some(true),
                1,
                &mut txn
            )
            .await
            .unwrap(),
            db::ConditionalWrite::Applied(())
        );
    }
    let check = ReprovisionState::VerifyFirmareVersions;
    let network = ReprovisionState::WaitingForNetworkConfig;
    let verify = f.host.new_dpus_reprovision_state(&[&check; 2]);
    db::machine::update_state(&mut txn, &f.host.id, &verify)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let missing = f.host.dpu_n(0);
    let healthy = f.host.dpu_n(1);
    let bmc = missing.bmc_ip(&fallback.pool).await.unwrap().to_string();
    fallback
        .redfish_sim
        .set_missing_firmware_member(&bmc, Some("BlueField_FW_NIC_0"));
    let partial = f.host.new_dpus_reprovision_state(&[&check, &network]);
    fallback.run_machine_state_controller_iteration_until_state_condition_with_requeue(
        &f.host.id, 4, false, |machine| {
            machine.current_state() == &partial && matches!(&machine.controller_state_outcome,
                Some(PersistentStateHandlerOutcome::Wait { reason, .. })
                    if reason.contains(&missing.id.to_string()) && reason.contains("BlueField_FW_NIC_0"))
        },
    ).await;
    assert_eq!(
        missing
            .db_machine(&fallback.pool)
            .await
            .reported_nic_firmware_version(),
        Some(discovered)
    );
    assert_eq!(
        healthy
            .db_machine(&fallback.pool)
            .await
            .reported_nic_firmware_version(),
        Some(installed)
    );
    fallback.redfish_sim.set_missing_firmware_member(&bmc, None);
    let verified = f.host.new_dpus_reprovision_state(&[&network; 2]);
    fallback
        .run_machine_state_controller_iteration_until_state_condition_with_requeue(
            &f.host.id,
            3,
            false,
            |machine| machine.current_state() == &verified,
        )
        .await;
    assert_eq!(
        missing
            .db_machine(&fallback.pool)
            .await
            .reported_nic_firmware_version(),
        Some(installed)
    );
}

/// Disabling DPF at runtime preserves Ready's legacy reprovision route for
/// a DPF-ingested host, even when the installed node's labels are incompatible.
#[crate::sqlx_test]
async fn runtime_dpf_disable_preserves_legacy_ready_reprovision(pool: sqlx::PgPool) {
    let f = fixture_for_combined_update(pool, DpuDeploymentType::Bf4Generic, 1, 1, true).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");
    let snapshots = get_all_snapshots(&f.env).await;
    assert!(
        snapshots[&f.host.id]
            .host_snapshot
            .config
            .dpf
            .used_for_ingestion
    );
    assert_eq!(
        f.updater
            .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
            .await
            .unwrap(),
        HashSet::from([f.host.id.into()])
    );
    let mut site_config = f.env.config.machine_state_handler_site_config();
    site_config.dpf_enabled = false;
    // No host NIC qualifies. An empty automatic approval list must still
    // allow the ordinary classic DPU reprovision to start.
    site_config.dpu_nic_firmware_update_versions.clear();
    let mut services = f.env.machine_state_handler_services();
    services.site_config = Arc::new(site_config);
    let mut controller = StateController::<MachineStateControllerIO>::builder()
        .database(
            f.env.pool.clone(),
            f.env.api.work_lock_manager_handle.clone(),
            &f.env.api.instrumentation,
        )
        .processor_id(uuid::Uuid::new_v4().to_string())
        .services(Arc::new(services))
        .state_handler(Arc::new(f.env.machine_state_handler.clone()))
        .io(Arc::new(MachineStateControllerIO {
            host_health: f.env.config.host_health,
            sla_config: model::machine::slas::MachineSlaConfig::new(
                f.env.config.machine_state_controller.failure_retry_time,
            ),
        }))
        .build_for_manual_iterations(CancellationToken::new())
        .unwrap();
    *f.labels.lock().unwrap() = LabelObservation::Stale;
    let timepoint = f.env.redfish_sim.timepoint();
    timeout(TEST_TIMEOUT, controller.run_single_iteration())
        .await
        .expect("legacy reprovision did not start after runtime DPF disable");

    let host = f.host.host().db_machine(&f.env.pool).await;
    let dpu = f.host.dpu().db_machine(&f.env.pool).await;
    let ManagedHostState::DPUReprovision { dpu_states } = host.state.value else {
        panic!("expected legacy reprovision, got {:?}", host.state.value);
    };
    assert_eq!(
        dpu_states.states.get(&f.host.dpu_ids[0]),
        Some(&ReprovisionState::InstallDpuOs {
            substate: InstallDpuOsState::InstallingBFB,
        })
    );
    let request = dpu.reprovision_requested.unwrap();
    assert!(request.started_at.is_some());
    assert!(request.combined_route.is_none());
    assert!(
        db::nic_firmware::idle::in_progress(&f.env.pool)
            .await
            .unwrap()
            .is_empty()
    );
    assert_ne!(
        dpu.status.last_reboot_requested,
        snapshots[&f.host.id].dpu_snapshots[0]
            .status
            .last_reboot_requested
    );
    assert!(
        host.health_reports
            .merges
            .contains_key(HOST_UPDATE_HEALTH_REPORT_SOURCE)
    );
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 1);
    assert!(
        f.env
            .redfish_sim
            .actions_since(&timepoint)
            .for_host(&dpu.status.bmc_info.ip.unwrap().to_string())
            .iter()
            .any(|action| matches!(action, RedfishSimAction::Power(_)))
    );
}

/// Automatic admission preserves a manual request committed after its snapshot
/// and does not report that update as started.
#[crate::sqlx_test]
async fn automatic_update_preserves_concurrent_manual_request(pool: sqlx::PgPool) {
    let f = fixture(pool).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");
    let snapshots = get_all_snapshots(&f.env).await;
    let mut manual = f.env.db_txn().await;
    db::machine::trigger_dpu_reprovisioning_request(
        &f.host.dpu_ids[0],
        manual.as_mut(),
        rpc::forge::UpdateInitiator::AdminCli.as_str_name(),
        false,
    )
    .await
    .unwrap();
    let expected_request = f
        .host
        .dpu()
        .db_machine(&mut manual)
        .await
        .reprovision_requested;
    let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(manual.as_mut())
        .await
        .unwrap();
    let updating_hosts = HashSet::new();
    let admission = capture_logs_async(f.updater.start_updates(
        &f.env.pool,
        &work_lock,
        1,
        &updating_hosts,
        &snapshots,
    ));
    tokio::pin!(admission);
    tokio::select! {
        result = &mut admission => panic!("automatic request did not wait for the manual writer: {result:?}"),
        _ = wait_for_blocked_query(&f.env.pool, blocker_pid, "SELECT reprovisioning_requested IS NOT NULL") => {}
    }
    manual.commit().await.unwrap();
    let (admitted, logs) = timeout(TEST_TIMEOUT, admission)
        .await
        .expect("automatic admission did not finish after the manual request committed");
    assert!(admitted.unwrap().is_empty());
    assert!(logs.iter().all(|log| !matches!(
        log.field("event_name"),
        Some("firmware_update_failed" | "firmware_update_progress")
    )));
    assert_eq!(
        f.host
            .dpu()
            .db_machine(&f.env.pool)
            .await
            .reprovision_requested,
        expected_request
    );
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 1);
}

/// A manual DPU/NIC claim made during compatibility checking consumes one
/// automatic slot, including when a later pass has already counted the host.
#[crate::sqlx_test]
async fn automatic_update_rechecks_capacity_after_dpf_compatibility(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
    use model::machine::nic_firmware::initial::InitialNicFirmwareStage;

    let f = fixture(pool).await;
    let peer = create_managed_host_with_dpf_bf4(&f.env).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await?;
    let mut txn = f.env.db_txn().await;
    db::machine::trigger_dpu_reprovisioning_request(
        &peer.dpu_ids[0],
        txn.as_mut(),
        rpc::forge::UpdateInitiator::AdminCli.as_str_name(),
        false,
    )
    .await?;
    // A queued manual request alone leaves the automatic slot free.
    let counted = f.updater.get_updates_in_progress(txn.as_mut()).await?;
    assert!(counted.is_empty());
    txn.commit().await?;
    let snapshots = get_all_snapshots(&f.env).await;
    f.label_reads.store(0, Ordering::SeqCst);

    // Commit the controller's combined claim only after the automatic candidate
    // is waiting on its DPF compatibility read.
    let mut claim = f.env.db_txn().await;
    db::machine::update_dpu_reprovision_start_time(&peer.dpu_ids[0], claim.as_mut()).await?;
    db::nic_firmware::baseline::update(&mut claim, *peer.id, |baseline| {
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
        baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
            cards: Vec::new(),
            submitted: Vec::new(),
        });
    })
    .await?;
    sqlx::query("LOCK TABLE expected_machines IN ACCESS EXCLUSIVE MODE")
        .execute(claim.as_mut())
        .await?;
    let claim_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(claim.as_mut())
        .await?;
    let admission = f
        .updater
        .start_updates(&f.env.pool, &work_lock, 1, &counted, &snapshots);
    tokio::pin!(admission);
    tokio::select! {
        result = &mut admission => panic!("expected compatibility to wait for inventory: {result:?}"),
        _ = wait_for_blocked_query(&f.env.pool, claim_pid, "expected_machines") => {}
    }
    claim.commit().await?;
    assert!(timeout(TEST_TIMEOUT, admission).await??.is_empty());
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 1);
    assert!(
        f.host
            .dpu()
            .db_machine(&f.env.pool)
            .await
            .reprovision_requested
            .is_none()
    );

    // With two slots the persisted peer already accounts for one. The manager
    // must be able to commit the automatic request into the remaining slot.
    let counted = db::nic_firmware::idle::in_progress(&f.env.pool).await?;
    assert_eq!(counted, HashSet::from([*peer.id]));
    let started = f
        .updater
        .start_updates(&f.env.pool, &work_lock, 1, &counted, &snapshots)
        .await?;
    assert_eq!(started, HashSet::from([*f.host.id]));
    assert!(
        f.host
            .dpu()
            .db_machine(&f.env.pool)
            .await
            .reprovision_requested
            .is_some()
    );
    Ok(())
}

/// A blocked candidate leaves the update slot available for another host.
/// Reject the first node read so map iteration order cannot affect the case.
#[crate::sqlx_test]
async fn incompatible_dpf_update_does_not_consume_capacity(pool: sqlx::PgPool) {
    let f = fixture(pool).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");
    let mut other_hosts = Vec::new();
    for _ in 0..2 {
        let host = timeout(TEST_TIMEOUT, create_managed_host_with_dpf_bf4(&f.env))
            .await
            .expect("timed out during initial provisioning");
        f.outdated.lock().unwrap().push(OutdatedDpfDpu {
            dpu_machine_id: host.dpu_ids[0],
            target_source: "updated-bfb".to_string(),
        });
        other_hosts.push(host);
    }
    f.reject_next_reads.store(1, Ordering::SeqCst);
    f.label_reads.store(0, Ordering::SeqCst);
    let snapshots = get_all_snapshots(&f.env).await;
    let started = f
        .updater
        .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
        .await
        .unwrap();
    assert_eq!(started.len(), 1);
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 2);
    for host in std::iter::once(&f.host).chain(&other_hosts) {
        assert_eq!(
            host.dpu()
                .db_machine(&f.env.pool)
                .await
                .reprovision_requested
                .is_some(),
            started.contains(&host.id)
        );
    }
}

/// A request admitted earlier must be checked again if labels or Kubernetes
/// availability change before the `Ready` controller starts it.
#[test]
fn queued_dpf_update_rechecks_before_restart() {
    let args = sqlx::testing::TestArgs::new(concat!(
        module_path!(),
        "::queued_dpf_update_rechecks_before_restart"
    ));
    let test_fn: fn(sqlx::PgPool) -> _ = queued_dpf_update_rechecks_before_restart_body;
    // Match Core's worker stack: this preflight path nests enough unoptimized
    // state-machine frames to exceed libtest's default without changing
    // production runtime settings.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || sqlx_testing::TestFn::run_test(test_fn, args))
        .expect("spawn queued DPF update recheck test")
        .join()
        .expect("queued DPF update recheck test panicked");
}

async fn queued_dpf_update_rechecks_before_restart_body(pool: sqlx::PgPool) {
    let f = fixture(pool).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");
    let timepoint = f.env.redfish_sim.timepoint();
    let reboot_before = f
        .host
        .dpu()
        .db_machine(&f.env.pool)
        .await
        .status
        .last_reboot_requested;

    for (observation, expected_reason) in [
        (
            LabelObservation::Stale,
            "reconcile expected hardware inventory and deployment selector labels before reprovisioning",
        ),
        (LabelObservation::Unavailable, "injected read failure"),
    ] {
        *f.labels.lock().unwrap() = LabelObservation::Current;
        let snapshots = get_all_snapshots(&f.env).await;
        assert_eq!(
            f.updater
                .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
                .await
                .unwrap(),
            HashSet::from([f.host.id.into()])
        );
        let mut txn = f.env.db_txn().await;
        assert_eq!(
            f.updater
                .get_updates_in_progress(txn.as_mut())
                .await
                .unwrap(),
            HashSet::from([f.host.id.into()])
        );
        txn.commit().await.unwrap();
        *f.labels.lock().unwrap() = observation;
        f.env.run_machine_state_controller_iteration().await;
        let mut txn = f.env.db_txn().await;
        let host = f.host.host().db_machine(&mut txn).await;
        let dpu = f.host.dpu().db_machine(&mut txn).await;
        assert!(
            matches!(host.state.value, ManagedHostState::Ready),
            "{observation:?}"
        );
        assert!(
            matches!(host.controller_state_outcome, Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason.contains(expected_reason)),
            "{observation:?}"
        );
        assert!(dpu.reprovision_requested.is_none(), "{observation:?}");
        assert_eq!(
            dpu.status.last_reboot_requested, reboot_before,
            "{observation:?}"
        );
        assert!(
            f.updater
                .get_updates_in_progress(txn.as_mut())
                .await
                .unwrap()
                .is_empty(),
            "{observation:?}"
        );
        txn.commit().await.unwrap();
    }
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 4);
    assert!(
        f.env
            .redfish_sim
            .actions_since(&timepoint)
            .all_hosts()
            .iter()
            .all(|action| !matches!(action, RedfishSimAction::Power(_)))
    );

    *f.labels.lock().unwrap() = LabelObservation::Current;
    let snapshots = get_all_snapshots(&f.env).await;
    assert_eq!(
        f.updater
            .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
            .await
            .unwrap(),
        HashSet::from([f.host.id.into()])
    );
    f.env.run_machine_state_controller_iteration().await;
    let host = f.host.host().db_machine(&f.env.pool).await;
    let dpu = f.host.dpu().db_machine(&f.env.pool).await;
    assert!(matches!(
        host.state.value,
        ManagedHostState::DPUReprovision { .. }
    ));
    assert!(dpu.reprovision_requested.unwrap().started_at.is_some());
    assert_ne!(dpu.status.last_reboot_requested, reboot_before);
    let dpu_bmc_ip = dpu.status.bmc_info.ip.unwrap().to_string();
    assert!(
        f.env
            .redfish_sim
            .actions_since(&timepoint)
            .for_host(&dpu_bmc_ip)
            .iter()
            .any(|action| matches!(action, RedfishSimAction::Power(_)))
    );
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 6);

    // Admission cannot prevent selector drift after the request starts.
    // Execution must still reject the incompatible node before touching DPF.
    *f.labels.lock().unwrap() = LabelObservation::Stale;
    f.env.run_machine_state_controller_iteration().await;
    let host = f.host.host().db_machine(&f.env.pool).await;
    assert!(matches!(
        host.state.value,
        ManagedHostState::Failed { details, .. }
            if matches!(&details.cause, FailureCause::DpfProvisioning { err } if err.contains("stale labels"))
    ));
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 7);
}

/// A concurrent request change wins over both a successful compatibility
/// check and withdrawal after an incompatible result.
#[crate::sqlx_test]
async fn queued_dpf_update_preserves_concurrent_request_changes(pool: sqlx::PgPool) {
    let f = fixture(pool).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");
    for (case, observation, replacement, expected_reason) in [
        (
            "clear before claim",
            LabelObservation::Current,
            None,
            "claim inputs changed or were busy",
        ),
        (
            "replace before claim",
            LabelObservation::Current,
            Some(
                rpc::forge::UpdateInitiator::AdminCli
                    .as_str_name()
                    .to_string(),
            ),
            "claim inputs changed or were busy",
        ),
        (
            "replace before withdrawal",
            LabelObservation::Stale,
            Some(
                DpuReprovisionInitiator::Automatic(AutomaticFirmwareUpdateReference {
                    from: "replacement".to_string(),
                    to: "updated-bfb".to_string(),
                })
                .to_string(),
            ),
            "selected Bf4Generic deployment",
        ),
    ] {
        *f.labels.lock().unwrap() = LabelObservation::Current;
        let snapshots = get_all_snapshots(&f.env).await;
        let host_before = &snapshots[&f.host.id].host_snapshot;
        let reboot_before = snapshots[&f.host.id].dpu_snapshots[0]
            .status
            .last_reboot_requested;
        f.label_reads.store(0, Ordering::SeqCst);
        assert_eq!(
            f.updater
                .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
                .await
                .unwrap(),
            HashSet::from([f.host.id.into()])
        );
        let mut writer = f.env.db_txn().await;
        db::machine::lock_by_id_for_update(writer.as_mut(), &f.host.id.to_machine_id())
            .await
            .unwrap();
        let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(writer.as_mut())
            .await
            .unwrap();
        let timepoint = f.env.redfish_sim.timepoint();
        *f.labels.lock().unwrap() = observation;
        let iteration = f.env.run_machine_state_controller_iteration();
        tokio::pin!(iteration);
        tokio::select! {
            () = &mut iteration => panic!("{case}: controller did not wait to claim the host"),
            _ = wait_for_blocked_query(&f.env.pool, blocker_pid, "SELECT id FROM machines WHERE id = $1 FOR UPDATE") => {}
        }
        assert_eq!(f.label_reads.load(Ordering::SeqCst), 2, "{case}");
        if let Some(initiator) = replacement {
            let previous = f
                .host
                .dpu()
                .db_machine(&mut writer)
                .await
                .reprovision_requested
                .unwrap();
            db::machine::trigger_dpu_reprovisioning_request(
                &f.host.dpu_ids[0],
                writer.as_mut(),
                &initiator,
                false,
            )
            .await
            .unwrap();
            let replacement = f
                .host
                .dpu()
                .db_machine(&mut writer)
                .await
                .reprovision_requested
                .unwrap();
            assert_ne!(previous.requested_at, replacement.requested_at, "{case}");
        } else {
            db::machine::clear_dpu_reprovisioning_request(
                writer.as_mut(),
                &f.host.dpu_ids[0],
                true,
            )
            .await
            .unwrap();
        }
        let expected_request = f
            .host
            .dpu()
            .db_machine(&mut writer)
            .await
            .reprovision_requested;
        writer.commit().await.unwrap();
        timeout(TEST_TIMEOUT, iteration)
            .await
            .expect("controller did not finish after the request changed");

        let mut txn = f.env.db_txn().await;
        let host = f.host.host().db_machine(&mut txn).await;
        let dpu = f.host.dpu().db_machine(&mut txn).await;
        assert_eq!(host.state.value, ManagedHostState::Ready, "{case}");
        assert_eq!(host.state.version, host_before.state.version, "{case}");
        assert_eq!(host.health_reports, host_before.health_reports, "{case}");
        assert!(
            matches!(host.controller_state_outcome, Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason.contains(expected_reason)),
            "{case}"
        );
        assert_eq!(dpu.reprovision_requested, expected_request, "{case}");
        assert_eq!(dpu.status.last_reboot_requested, reboot_before, "{case}");
        assert!(
            f.env
                .redfish_sim
                .actions_since(&timepoint)
                .all_hosts()
                .iter()
                .all(|action| !matches!(action, RedfishSimAction::Power(_))),
            "{case}"
        );
        db::machine::clear_dpu_reprovisioning_request(txn.as_mut(), &f.host.dpu_ids[0], false)
            .await
            .unwrap();
        sqlx::query("UPDATE machines SET controller_state_outcome = NULL WHERE id = $1")
            .bind(f.host.id)
            .execute(txn.as_mut())
            .await
            .unwrap();
        txn.commit().await.unwrap();
    }
}

/// Allocation can commit without changing the host's Ready state or version.
/// The reprovision claim must recheck the instance after acquiring that row.
#[crate::sqlx_test]
async fn queued_dpf_update_preserves_concurrent_allocation(pool: sqlx::PgPool) {
    let f = fixture(pool).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");
    let segment_id = f.env.create_vpc_and_tenant_segment().await;
    let snapshots = get_all_snapshots(&f.env).await;
    let host_before = &snapshots[&f.host.id].host_snapshot;
    let reboot_before = snapshots[&f.host.id].dpu_snapshots[0]
        .status
        .last_reboot_requested;
    assert_eq!(
        f.updater
            .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
            .await
            .unwrap(),
        HashSet::from([f.host.id.into()])
    );
    let expected_request = f
        .host
        .dpu()
        .db_machine(&f.env.pool)
        .await
        .reprovision_requested;

    // Allocation owns the host row before inserting the instance. Hold only
    // that insert so the controller can observe Ready and finish preflight.
    let mut blocker = f.env.db_txn().await;
    sqlx::query("LOCK TABLE instances IN SHARE MODE")
        .execute(blocker.as_mut())
        .await
        .unwrap();
    let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(blocker.as_mut())
        .await
        .unwrap();
    let allocation =
        f.env
            .api
            .allocate_instance(tonic::Request::new(rpc::forge::InstanceAllocationRequest {
                machine_id: Some(f.host.host().id),
                config: Some(rpc::forge::InstanceConfig {
                    tenant: Some(default_tenant_config()),
                    os: Some(default_os_config()),
                    network: Some(single_interface_network_config(segment_id)),
                    ..Default::default()
                }),
                ..Default::default()
            }));
    tokio::pin!(allocation);
    let allocation_pid = tokio::select! {
        result = &mut allocation => panic!("allocation did not wait to insert the instance: {result:?}"),
        pid = wait_for_blocked_query(&f.env.pool, blocker_pid, "INSERT INTO instances") => pid,
    };
    let timepoint = f.env.redfish_sim.timepoint();
    let iteration = f.env.run_machine_state_controller_iteration();
    tokio::pin!(iteration);
    tokio::select! {
        result = &mut allocation => panic!("allocation passed the blocked instance insert: {result:?}"),
        () = &mut iteration => panic!("controller did not wait for allocation's host lock"),
        _ = wait_for_blocked_query(&f.env.pool, allocation_pid, "SELECT id FROM machines WHERE id = $1 FOR UPDATE") => {}
    }
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 2);
    blocker.commit().await.unwrap();
    let (allocation, ()) = timeout(TEST_TIMEOUT, async { tokio::join!(allocation, iteration) })
        .await
        .expect("allocation and controller did not finish after releasing the instance insert");
    let instance_id = allocation.unwrap().into_inner().id.unwrap();

    let snapshot = f
        .host
        .snapshot(&mut db::db_read::PgPoolReader::from(f.env.pool.clone()))
        .await;
    assert_eq!(snapshot.instance.as_ref().unwrap().id, instance_id);
    assert_eq!(snapshot.host_snapshot.state.value, ManagedHostState::Ready);
    assert_eq!(
        snapshot.host_snapshot.state.version,
        host_before.state.version
    );
    assert_eq!(
        snapshot.host_snapshot.health_reports,
        host_before.health_reports
    );
    assert!(
        matches!(&snapshot.host_snapshot.controller_state_outcome, Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason.contains("claim inputs changed or were busy"))
    );
    assert_eq!(
        snapshot.dpu_snapshots[0].reprovision_requested,
        expected_request
    );
    assert_eq!(
        snapshot.dpu_snapshots[0].status.last_reboot_requested,
        reboot_before
    );
    assert!(
        f.env
            .redfish_sim
            .actions_since(&timepoint)
            .all_hosts()
            .iter()
            .all(|action| !matches!(action, RedfishSimAction::Power(_)))
    );
}

/// A DPU-first writer must not deadlock either claiming or withdrawing an
/// automatic request. Both paths release the host and preserve pending work.
#[crate::sqlx_test]
async fn queued_dpf_update_defers_contended_dpu_locks(pool: sqlx::PgPool) {
    let f = fixture(pool).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");
    let snapshots = get_all_snapshots(&f.env).await;
    assert_eq!(
        f.updater
            .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
            .await
            .unwrap(),
        HashSet::from([f.host.id.into()])
    );
    for observation in [LabelObservation::Current, LabelObservation::Stale] {
        let mut writer = f.env.db_txn().await;
        db::machine::lock_by_id_for_update(writer.as_mut(), &f.host.dpu_ids[0].into())
            .await
            .unwrap();
        let expected = f
            .host
            .dpu()
            .db_machine(&mut writer)
            .await
            .reprovision_requested;
        *f.labels.lock().unwrap() = observation;
        let timepoint = f.env.redfish_sim.timepoint();
        timeout(
            Duration::from_secs(5),
            f.env.run_machine_state_controller_iteration(),
        )
        .await
        .expect("DPU contention must defer without waiting on its writer");
        // A health writer can now acquire the host while still owning its DPU.
        sqlx::query("SELECT id FROM machines WHERE id = $1 FOR UPDATE NOWAIT")
            .bind(f.host.id)
            .execute(writer.as_mut())
            .await
            .unwrap();
        let host = f.host.host().db_machine(&mut writer).await;
        let dpu = f.host.dpu().db_machine(&mut writer).await;
        assert_eq!(host.state.value, ManagedHostState::Ready, "{observation:?}");
        assert!(
            matches!(
                host.controller_state_outcome,
                Some(PersistentStateHandlerOutcome::Wait { .. })
            ),
            "{observation:?}"
        );
        assert_eq!(dpu.reprovision_requested, expected, "{observation:?}");
        assert_eq!(
            dpu.status.last_reboot_requested,
            snapshots[&f.host.id].dpu_snapshots[0]
                .status
                .last_reboot_requested,
            "{observation:?}"
        );
        assert_eq!(
            host.health_reports, snapshots[&f.host.id].host_snapshot.health_reports,
            "{observation:?}"
        );
        assert!(
            f.env
                .redfish_sim
                .actions_since(&timepoint)
                .all_hosts()
                .iter()
                .all(|action| !matches!(action, RedfishSimAction::Power(_))),
            "{observation:?}"
        );
        sqlx::query("UPDATE machines SET controller_state_outcome = NULL WHERE id = $1")
            .bind(f.host.id)
            .execute(writer.as_mut())
            .await
            .unwrap();
        writer.commit().await.unwrap();
    }
    *f.labels.lock().unwrap() = LabelObservation::Current;
    f.env.run_machine_state_controller_iteration().await;
    let mut txn = f.env.db_txn().await;
    assert!(matches!(
        f.host.host().db_machine(&mut txn).await.state.value,
        ManagedHostState::DPUReprovision { .. }
    ));
    assert!(
        f.host
            .dpu()
            .db_machine(&mut txn)
            .await
            .reprovision_requested
            .unwrap()
            .started_at
            .is_some()
    );
}

/// Ready requests committed during compatibility keep DPU reprovisioning unstarted.
/// Their writers do not change the controller-state version checked by the claim.
#[crate::sqlx_test]
async fn queued_dpf_update_rechecks_pending_work_before_claim(pool: sqlx::PgPool) {
    #[derive(Clone, Copy, Debug)]
    enum PendingWork {
        HostReprovision,
        MachineValidation,
        SkuVerification,
        Decommission,
    }

    type RequestCheck = fn(&Machine<StableHostMachineId>) -> bool;
    let cases: [(PendingWork, RequestCheck); 4] = [
        (PendingWork::HostReprovision, |host| {
            host.host_reprovision_requested
                .as_ref()
                .is_some_and(|request| request.started_at.is_none())
        }),
        (PendingWork::MachineValidation, |host| {
            host.on_demand_machine_validation_request == Some(true)
                && host.on_demand_machine_validation_id.is_some()
        }),
        (PendingWork::SkuVerification, |host| {
            host.config.hw_sku.is_some()
                && host.status.hw_sku.as_ref().is_some_and(|status| {
                    status
                        .verify_request_time
                        .is_some_and(|time| time > host.state.version.timestamp())
                })
        }),
        (PendingWork::Decommission, |host| {
            host.decommission_requested
        }),
    ];
    let mut config = get_config();
    config.bom_validation.enabled = true;
    let f = fixture_with_config(pool, DpuDeploymentType::Bf4Generic, 1, config).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");

    for (work, check_request) in cases {
        let snapshots = get_all_snapshots(&f.env).await;
        let host_before = &snapshots[&f.host.id].host_snapshot;
        assert!(host_before.config.hw_sku.is_some(), "{work:?}");
        f.label_reads.store(0, Ordering::SeqCst);
        assert_eq!(
            f.updater
                .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
                .await
                .unwrap(),
            HashSet::from([f.host.id.into()]),
            "{work:?}"
        );
        let mut writer = f.env.db_txn().await;
        db::machine::lock_by_id_for_update(writer.as_mut(), &f.host.id.into())
            .await
            .unwrap();
        let expected_request = f
            .host
            .dpu()
            .db_machine(&mut writer)
            .await
            .reprovision_requested;
        let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(writer.as_mut())
            .await
            .unwrap();
        let timepoint = f.env.redfish_sim.timepoint();
        let iteration = f.env.run_machine_state_controller_iteration();
        tokio::pin!(iteration);
        tokio::select! {
            () = &mut iteration => panic!("{work:?}: controller did not wait for the host writer"),
            _ = wait_for_blocked_query(&f.env.pool, blocker_pid, "SELECT id FROM machines WHERE id = $1 FOR UPDATE") => {}
        }
        assert_eq!(f.label_reads.load(Ordering::SeqCst), 2, "{work:?}");
        match work {
            PendingWork::HostReprovision => {
                db::host_machine_update::trigger_host_reprovisioning_request(
                    writer.as_mut(),
                    "test",
                    &f.host.id.into(),
                )
                .await
                .unwrap();
            }
            PendingWork::MachineValidation => {
                db::machine_validation::create_new_run(
                    writer.as_mut(),
                    &f.host.id.into(),
                    MachineValidationContext::OnDemand,
                    MachineValidationFilter::default(),
                )
                .await
                .unwrap();
                db::machine::set_machine_validation_request(
                    writer.as_mut(),
                    &f.host.id.into(),
                    true,
                )
                .await
                .unwrap();
            }
            PendingWork::SkuVerification => {
                db::machine::update_sku_status_verify_request_time(
                    writer.as_mut(),
                    &f.host.id.into(),
                )
                .await
                .unwrap();
            }
            PendingWork::Decommission => {
                db::machine::set_decommission_requested(writer.as_mut(), f.host.id)
                    .await
                    .unwrap();
            }
        }
        let requested_host = f.host.host().db_machine(&mut writer).await;
        writer.commit().await.unwrap();
        timeout(TEST_TIMEOUT, iteration)
            .await
            .expect("controller did not observe the committed request");
        let mut txn = f.env.db_txn().await;
        let host = f.host.host().db_machine(&mut txn).await;
        let dpu = f.host.dpu().db_machine(&mut txn).await;
        assert_eq!(host.state.value, ManagedHostState::Ready, "{work:?}");
        assert_eq!(host.state.version, host_before.state.version, "{work:?}");
        assert!(check_request(&host), "{work:?}");
        assert!(
            matches!(host.controller_state_outcome, Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason.contains("claim inputs changed or were busy")),
            "{work:?}"
        );
        assert_eq!(dpu.reprovision_requested, expected_request, "{work:?}");
        assert!(
            dpu.reprovision_requested.unwrap().started_at.is_none(),
            "{work:?}"
        );
        assert_eq!(
            dpu.status.last_reboot_requested,
            snapshots[&f.host.id].dpu_snapshots[0]
                .status
                .last_reboot_requested,
            "{work:?}"
        );
        assert_eq!(
            host.health_reports, requested_host.health_reports,
            "{work:?}"
        );
        assert!(
            f.env
                .redfish_sim
                .actions_since(&timepoint)
                .all_hosts()
                .iter()
                .all(|action| !matches!(action, RedfishSimAction::Power(_))),
            "{work:?}"
        );
        match work {
            PendingWork::HostReprovision => {
                db::host_machine_update::clear_host_reprovisioning_request(
                    txn.as_mut(),
                    &f.host.id.into(),
                )
                .await
                .unwrap();
            }
            PendingWork::MachineValidation => {
                db::machine::set_machine_validation_request(txn.as_mut(), &f.host.id.into(), false)
                    .await
                    .unwrap();
            }
            PendingWork::SkuVerification => {
                sqlx::query("UPDATE machines SET hw_sku_status = $2 WHERE id = $1")
                    .bind(f.host.id)
                    .bind(host_before.status.hw_sku.as_ref().map(sqlx::types::Json))
                    .execute(txn.as_mut())
                    .await
                    .unwrap();
            }
            PendingWork::Decommission => {}
        }
        if !matches!(work, PendingWork::Decommission) {
            db::machine::clear_dpu_reprovisioning_request(txn.as_mut(), &f.host.dpu_ids[0], false)
                .await
                .unwrap();
            sqlx::query("UPDATE machines SET controller_state_outcome = NULL WHERE id = $1")
                .bind(f.host.id)
                .execute(txn.as_mut())
                .await
                .unwrap();
        }
        txn.commit().await.unwrap();
    }

    f.env.run_machine_state_controller_iteration().await;
    let host = f.host.host().db_machine(&f.env.pool).await;
    assert_eq!(
        host.state.value,
        ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::SuppressingSiteExplorer,
        }
    );
    assert!(!host.decommission_requested);
    assert!(
        f.host
            .dpu()
            .db_machine(&f.env.pool)
            .await
            .reprovision_requested
            .unwrap()
            .started_at
            .is_none()
    );
}

/// Ready preserves a manual request while labels are stale, then starts the
/// same request after recovery without requiring the operator to queue it again.
#[crate::sqlx_test]
async fn manual_dpf_update_defers_and_recovers(pool: sqlx::PgPool) {
    let f = fixture(pool).await;
    let mut txn = f.env.db_txn().await;
    db::machine::trigger_dpu_reprovisioning_request(
        &f.host.dpu_ids[0],
        txn.as_mut(),
        rpc::forge::UpdateInitiator::AdminCli.as_str_name(),
        true,
    )
    .await
    .unwrap();
    let before = f.host.dpu().db_machine(&mut txn).await;
    txn.commit().await.unwrap();
    *f.labels.lock().unwrap() = LabelObservation::Stale;
    let timepoint = f.env.redfish_sim.timepoint();
    f.env.run_machine_state_controller_iteration().await;
    let host = f.host.host().db_machine(&f.env.pool).await;
    let dpu = f.host.dpu().db_machine(&f.env.pool).await;
    assert_eq!(host.state.value, ManagedHostState::Ready);
    assert!(
        matches!(host.controller_state_outcome, Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason.contains("reconcile expected hardware inventory and deployment selector labels before reprovisioning"))
    );
    assert_eq!(dpu.reprovision_requested, before.reprovision_requested);
    assert_eq!(
        dpu.status.last_reboot_requested,
        before.status.last_reboot_requested
    );
    assert!(
        f.env
            .redfish_sim
            .actions_since(&timepoint)
            .all_hosts()
            .iter()
            .all(|action| !matches!(action, RedfishSimAction::Power(_)))
    );
    *f.labels.lock().unwrap() = LabelObservation::Current;
    f.env.run_machine_state_controller_iteration().await;
    let host = f.host.host().db_machine(&f.env.pool).await;
    let dpu = f.host.dpu().db_machine(&f.env.pool).await;
    assert!(matches!(
        host.state.value,
        ManagedHostState::DPUReprovision { .. }
    ));
    let request = dpu.reprovision_requested.unwrap();
    assert_eq!(
        request.requested_at,
        before.reprovision_requested.unwrap().requested_at
    );
    assert!(request.started_at.is_some());
    assert_ne!(
        dpu.status.last_reboot_requested,
        before.status.last_reboot_requested
    );
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 2);
}

/// Observe the first of two physical restart commands before it returns, then
/// reject the second and return its index in the host fixture.
///
/// # Arguments
/// * `env` - Controller and BMC simulator for this request generation.
/// * `bmcs` - BMCs in the host fixture's DPU order.
/// * `at_first_command` - Assertions to run before the first BMC accepts its command.
async fn reject_second_dpu_restart(
    env: &TestEnv,
    bmcs: &[String; 2],
    at_first_command: impl std::future::Future<Output = ()>,
) -> usize {
    let restart = SystemPowerControl::ForceRestart;
    let (mut entered0, resume0) = env.redfish_sim.pause_next_power_action(&bmcs[0], restart);
    let (mut entered1, resume1) = env.redfish_sim.pause_next_power_action(&bmcs[1], restart);
    let before = env.redfish_sim.timepoint();
    let reject_sibling = async {
        let (resume_first, second, resume_second, accepted, rejected) = tokio::select! {
            done = &mut entered0 => {
                done.unwrap();
                (resume0, entered1, resume1, 0, 1)
            }
            done = &mut entered1 => {
                done.unwrap();
                (resume1, entered0, resume0, 1, 0)
            }
        };
        at_first_command.await;
        resume_first.send(()).unwrap();
        second.await.unwrap();
        env.redfish_sim
            .fail_next_power_action(restart, "rejected sibling restart");
        resume_second.send(()).unwrap();
        (accepted, rejected)
    };
    let (_, (accepted, rejected)) = timeout(TEST_TIMEOUT, async {
        tokio::join!(
            env.run_machine_state_controller_iteration_without_requeue(),
            reject_sibling
        )
    })
    .await
    .expect("both DPU BMCs must receive the requested restart");
    let actions = env.redfish_sim.actions_since(&before);
    assert!(
        actions
            .for_host(&bmcs[accepted])
            .contains(&RedfishSimAction::Power(restart))
    );
    assert!(
        actions
            .for_host(&bmcs[rejected])
            .contains(&RedfishSimAction::PowerFailed(restart))
    );
    rejected
}

/// A partial DPF restart keeps one manual maintenance slot and prevents allocation
/// while a fresh controller resumes the original request.
#[crate::sqlx_test]
async fn manual_dpf_nic_reservation_survives_a_partial_restart(pool: sqlx::PgPool) {
    reserved_partial_restart(
        pool,
        ReprovisionState::DpfStates {
            substate: DpfState::Reprovisioning,
        },
    )
    .await;
}

/// A classic reset excludes allocation. A later site switch to DPF must leave
/// the partly restarted window with the original classic route.
#[crate::sqlx_test]
async fn classic_nic_reservation_survives_a_partial_restart(pool: sqlx::PgPool) {
    reserved_partial_restart(
        pool,
        ReprovisionState::InstallDpuOs {
            substate: InstallDpuOsState::InstallingBFB,
        },
    )
    .await;
}

/// Exercise the same manual two-DPU reservation before its first reset and after a sibling fails.
///
/// # Arguments
/// * `pool` - Database shared across the simulated controller restarts.
/// * `route` - Installation route that must survive an inventory race, a reset failure, and a policy change.
async fn reserved_partial_restart(pool: sqlx::PgPool, route: ReprovisionState) {
    let enable_dpf = matches!(route, ReprovisionState::DpfStates { .. });
    let f =
        fixture_for_combined_update(pool, DpuDeploymentType::Bf4Generic, 2, 0, enable_dpf).await;
    defer_claim_until_qualifying_report_commits(&f)
        .await
        .unwrap();
    let bmcs = [
        f.host
            .dpu_n(0)
            .bmc_ip(&f.env.pool)
            .await
            .unwrap()
            .to_string(),
        f.host
            .dpu_n(1)
            .bmc_ip(&f.env.pool)
            .await
            .unwrap()
            .to_string(),
    ];
    for bmc in &bmcs {
        f.env.redfish_sim.set_power_state(bmc, PowerState::On);
    }
    let env = &f.env;
    let host = &f.host;
    let segment = env.create_vpc_and_tenant_segment().await;
    // Ignore health so the allocation RPC must enforce the durable DPU claim.
    let assert_unavailable = async || {
        let allocation = InstanceAllocationRequest::builder(true)
            .machine_id(host.id)
            .config(
                InstanceConfig::default_tenant_and_os()
                    .network(single_interface_network_config(segment)),
            )
            .tonic_request();
        let error = env.api.allocate_instance(allocation).await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert!(
            error.message().contains("started DPU reprovisioning"),
            "{error}"
        );
    };
    let rejected = reject_second_dpu_restart(env, &bmcs, async {
        assert_unavailable().await;
        // The manual window must already own its slot before either BMC replies.
        assert_eq!(
            db::nic_firmware::idle::in_progress(&env.pool)
                .await
                .unwrap(),
            HashSet::from([*host.id])
        );
    })
    .await;
    let failed = host.snapshot(&mut env.db_reader()).await;
    assert_eq!(failed.managed_state, ManagedHostState::Ready);
    assert!(
        matches!(failed.host_snapshot.controller_state_outcome.as_ref(),
        Some(PersistentStateHandlerOutcome::Error { err, .. }) if err.contains("rejected sibling restart"))
    );
    assert!(failed.dpu_snapshots.iter().all(|dpu| {
        dpu.reprovision_requested.as_ref().is_some_and(|request| {
            request.started_at.is_some() && request.combined_route.as_ref() == Some(&route)
        })
    }));

    assert_unavailable().await;
    let meter = TestMeter::default();
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        env.api.dpf_sdk.clone(),
        env.api.instrumentation.clone(),
    );
    manager.run_single_iteration().await.unwrap();
    assert_eq!(
        meter
            .formatted_metric("carbide_machines_in_maintenance_count")
            .as_deref(),
        Some("1")
    );

    // Lose a prerequisite of the saved route. Enabling DPF also makes it the
    // preferred route on the classic host, including after secure boot returns.
    let mut config = (*env.config).clone();
    config.dpf.enabled = !enable_dpf;
    if !enable_dpf {
        config.dpu_config.dpu_enable_secure_boot = false;
    }
    config.firmware_global.nic_firmware_updates_enabled = false;
    let changed = env.restart_with_config(config).await;
    let route_change = changed.redfish_sim.timepoint();
    let wait = if enable_dpf {
        "waiting for DPF reprovisioning to resume reserved NIC maintenance"
    } else {
        "reserved Redfish BFB installation"
    };
    let deferred = changed
        .run_machine_state_controller_iteration_until_state_condition_with_requeue(
            &host.id,
            4,
            false,
            |machine| {
                matches!(
                    &machine.controller_state_outcome,
                    Some(PersistentStateHandlerOutcome::Wait { reason, .. })
                        if reason.contains(wait)
                )
            },
        )
        .await;
    assert_eq!(deferred, ManagedHostState::Ready);
    assert!(
        changed
            .redfish_sim
            .actions_since(&route_change)
            .all_hosts()
            .iter()
            .all(|a| !matches!(
                a,
                RedfishSimAction::Power(_) | RedfishSimAction::PowerFailed(_)
            ))
    );

    assert_eq!(
        db::nic_firmware::idle::in_progress(&changed.pool)
            .await
            .unwrap(),
        HashSet::from([*host.id])
    );

    // The saved BFB route now works even though DPF is preferred. The DPF
    // reservation can likewise recover once its site support returns.
    let mut config = (*changed.config).clone();
    config.dpf.enabled = true;
    config.dpu_config.dpu_enable_secure_boot = env.config.dpu_config.dpu_enable_secure_boot;
    let recovered = changed.restart_with_config(config).await;
    let retry = recovered.redfish_sim.timepoint();
    let expected = host.new_dpus_reprovision_state(&[&route, &route]);
    recovered
        .run_machine_state_controller_iteration_until_state_condition_with_requeue(
            &host.id,
            4,
            false,
            |machine| machine.current_state() == &expected,
        )
        .await;
    assert!(
        recovered
            .redfish_sim
            .actions_since(&retry)
            .for_host(&bmcs[rejected])
            .contains(&RedfishSimAction::Power(SystemPowerControl::ForceRestart))
    );
    let resumed = host.snapshot(&mut recovered.db_reader()).await;
    for dpu in &resumed.dpu_snapshots {
        let prior = failed
            .dpu_snapshots
            .iter()
            .find(|old| old.id == dpu.id)
            .unwrap();
        let request = dpu.reprovision_requested.as_ref().unwrap();
        let prior = prior.reprovision_requested.as_ref().unwrap();
        assert_eq!(request.requested_at, prior.requested_at);
        assert_eq!(request.started_at, prior.started_at);
        assert_eq!(request.combined_route, prior.combined_route);
    }
    assert_eq!(
        db::nic_firmware::idle::in_progress(&recovered.pool)
            .await
            .unwrap(),
        HashSet::from([*host.id])
    );
}

/// A later DPU's existing request rolls back earlier writes in the same host
/// batch, even when the caller commits its surrounding transaction.
#[crate::sqlx_test]
async fn automatic_dpf_update_rolls_back_rejected_batch(pool: sqlx::PgPool) {
    let f = fixture_with_deployment(pool, DpuDeploymentType::Bf4Generic, 2).await;
    let mut txn = f.env.db_txn().await;
    db::machine::trigger_dpu_reprovisioning_request(
        &f.host.dpu_ids[1],
        txn.as_mut(),
        rpc::forge::UpdateInitiator::AdminCli.as_str_name(),
        false,
    )
    .await
    .unwrap();
    let expected = f
        .host
        .dpu_n(1)
        .db_machine(&mut txn)
        .await
        .reprovision_requested;
    let updates = f
        .host
        .dpu_ids
        .iter()
        .map(|dpu_id| DpuMachineUpdate {
            host_machine_id: f.host.id.into(),
            dpu_machine_id: *dpu_id,
            firmware_version: "updated-bfb".to_string(),
            dpf_managed: true,
        })
        .collect::<Vec<_>>();
    assert!(
        !db::dpu_machine_update::trigger_reprovisioning_for_managed_host(txn.as_mut(), &updates)
            .await
            .unwrap()
    );
    txn.commit().await.unwrap();
    assert!(
        f.host
            .dpu_n(0)
            .db_machine(&f.env.pool)
            .await
            .reprovision_requested
            .is_none()
    );
    assert_eq!(
        f.host
            .dpu_n(1)
            .db_machine(&f.env.pool)
            .await
            .reprovision_requested,
        expected
    );
}

/// Install real site policy and return the matching Scout report for a later
/// commit. Earlier snapshots will see the policy without host NIC inventory.
async fn withhold_selected_nic_report(f: &Fixture) -> model::machine::status::MlxDeviceObservation {
    select_outdated_nics(&f.env, &f.host, &[nic_firmware::target()]).await;
    let report = f
        .host
        .host()
        .db_machine(&f.env.pool)
        .await
        .status
        .mlx_device_observation
        .unwrap();
    sqlx::query("UPDATE machines SET mlx_device_observation = NULL WHERE id = $1")
        .bind(*f.host.id)
        .execute(&f.env.pool)
        .await
        .unwrap();
    report
}

/// Hold a new qualifying report across the queued DPU claim. The stale
/// iteration must leave every request unstarted and issue no reset.
///
/// # Arguments
/// * `f` - Ready host with its selected DPU installation route and site policy.
async fn defer_claim_until_qualifying_report_commits(f: &Fixture) -> eyre::Result<()> {
    let env = &f.env;
    let host = &f.host;
    let id = *host.id;
    let report = withhold_selected_nic_report(f).await;
    host.mark_machine_for_updates().await;
    host.host()
        .trigger_dpu_reprovisioning(Mode::Set, true)
        .await;
    let queued = host.snapshot(&mut env.db_reader()).await;
    assert!(queued.dpu_snapshots.iter().all(|dpu| {
        dpu.reprovision_requested
            .as_ref()
            .is_some_and(|request| request.started_at.is_none())
    }));

    // The report writer holds the host row. The controller reads the old inventory
    // before its claim reaches this lock, then reloads the new report under the lock.
    let mut writer = env.db_txn().await;
    assert_eq!(
        db::machine::update_mlx_device_observation(writer.as_mut(), &id, &report).await?,
        db::ConditionalWrite::Applied(())
    );
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(writer.as_mut())
        .await?;
    let before = env.redfish_sim.timepoint();
    let claim = env.run_machine_state_controller_iteration_without_requeue();
    tokio::pin!(claim);
    pending_at(
        claim.as_mut(),
        &env.pool,
        pid,
        "SELECT id FROM machines WHERE id = $1 FOR UPDATE",
    )
    .await;
    writer.commit().await?;
    timeout(TEST_TIMEOUT, claim).await?;

    let deferred = host.snapshot(&mut env.db_reader()).await;
    assert_eq!(deferred.managed_state, ManagedHostState::Ready);
    assert!(matches!(&deferred.host_snapshot.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason.contains("claim inputs changed")));
    for dpu in &queued.dpu_snapshots {
        let current = deferred
            .dpu_snapshots
            .iter()
            .find(|other| other.id == dpu.id)
            .unwrap();
        assert_eq!(current.reprovision_requested, dpu.reprovision_requested);
    }
    assert!(
        db::nic_firmware::idle::in_progress(&env.pool)
            .await?
            .is_empty()
    );
    assert!(
        env.redfish_sim
            .actions_since(&before)
            .all_hosts()
            .iter()
            .all(|action| !matches!(
                action,
                RedfishSimAction::Power(_) | RedfishSimAction::PowerFailed(_)
            ))
    );

    Ok(())
}

/// A failed DPU-only start retains its original scope when matching NIC
/// inventory arrives before the retry. A site selection alone cannot reserve it.
#[crate::sqlx_test]
async fn started_dpf_update_retry_preserves_start_time(pool: sqlx::PgPool) {
    let f = fixture_for_combined_update(pool, DpuDeploymentType::Bf4Generic, 1, 1, true).await;
    let report = withhold_selected_nic_report(&f).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");
    let snapshots = get_all_snapshots(&f.env).await;
    assert_eq!(
        f.updater
            .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
            .await
            .unwrap(),
        HashSet::from([f.host.id.into()])
    );
    let dpu_before = &snapshots[&f.host.id].dpu_snapshots[0];
    let dpu_bmc_ip = dpu_before.status.bmc_info.ip.unwrap().to_string();
    f.env
        .redfish_sim
        .set_power_state(&dpu_bmc_ip, PowerState::On);
    f.env.redfish_sim.fail_next_power_action(
        SystemPowerControl::ForceRestart,
        "transient DPU restart failure",
    );
    let failed_attempt = f.env.redfish_sim.timepoint();
    f.env.run_machine_state_controller_iteration().await;
    let host = f.host.host().db_machine(&f.env.pool).await;
    let dpu = f.host.dpu().db_machine(&f.env.pool).await;
    assert_eq!(host.state.value, ManagedHostState::Ready);
    assert!(matches!(
        host.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::Error { err, .. })
            if err.contains("transient DPU restart failure")
    ));
    assert!(
        host.health_reports
            .merges
            .contains_key(HOST_UPDATE_HEALTH_REPORT_SOURCE)
    );
    let started_at = dpu.reprovision_requested.unwrap().started_at.unwrap();
    assert_eq!(
        dpu.status.last_reboot_requested,
        dpu_before.status.last_reboot_requested
    );
    assert_eq!(
        f.env
            .redfish_sim
            .actions_since(&failed_attempt)
            .for_host(&dpu_bmc_ip),
        vec![RedfishSimAction::PowerFailed(
            SystemPowerControl::ForceRestart
        )]
    );
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 2);

    assert!(
        db::nic_firmware::idle::in_progress(&f.env.pool)
            .await
            .unwrap()
            .is_empty()
    );
    // The card now qualifies. Retrying the already-started request must still leave its slot DPU-only.
    let mut txn = f.env.db_txn().await;
    assert_eq!(
        db::machine::update_mlx_device_observation(txn.as_mut(), &f.host.id, &report)
            .await
            .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();
    *f.labels.lock().unwrap() = LabelObservation::Stale;
    let timepoint = f.env.redfish_sim.timepoint();
    f.env.run_machine_state_controller_iteration().await;
    let host = f.host.host().db_machine(&f.env.pool).await;
    let dpu = f.host.dpu().db_machine(&f.env.pool).await;
    assert!(matches!(
        host.state.value,
        ManagedHostState::DPUReprovision { .. }
    ));
    assert!(
        db::nic_firmware::idle::in_progress(&f.env.pool)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        dpu.reprovision_requested.unwrap().started_at,
        Some(started_at)
    );
    assert_eq!(f.label_reads.load(Ordering::SeqCst), 2);
    assert_ne!(
        dpu.status.last_reboot_requested,
        dpu_before.status.last_reboot_requested
    );
    assert_eq!(
        f.env
            .redfish_sim
            .actions_since(&timepoint)
            .for_host(&dpu_bmc_ip),
        vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)]
    );
}

/// Mixed per-DPU deployment selections fail before any shared-node label check.
#[crate::sqlx_test]
async fn dpf_update_compatibility_rejects_mixed_deployments(pool: sqlx::PgPool) {
    let f = fixture_with_deployment(pool, DpuDeploymentType::Bf4Generic, 2).await;
    let first_dpu = f.host.dpu_ids[0];
    let mut mock = MockDpfOperations::new();
    mock.expect_deployment_type_for_dpu()
        .times(2)
        .returning(move |dpu, _| {
            Ok(if dpu.id == first_dpu {
                DpuDeploymentType::Bf3
            } else {
                DpuDeploymentType::Bf4Generic
            })
        });
    mock.expect_verify_node_labels().never();
    let snapshots = get_all_snapshots(&f.env).await;
    let error = validate_reprovision_compatibility(
        &snapshots[&f.host.id],
        &f.host.dpu_ids,
        &f.env.pool,
        &f.env.config.rack_profiles,
        &f.env.config.bluefield_bmc_rules,
        &mock,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("mixed DPF deployment types"));
}

/// For BF4, expected `CX9` inventory must select Astra before DPA discovery
/// populates interfaces; otherwise a correctly labeled Astra node looks
/// incompatible.
#[crate::sqlx_test]
async fn dpf_update_compatibility_uses_expected_astra_inventory(pool: sqlx::PgPool) {
    let f = fixture(pool).await;
    let work_lock = f
        .env
        .api
        .work_lock_manager_handle
        .try_acquire_lock("dpf-update-preflight-test".into())
        .await
        .expect("acquire update admission work lock");
    *f.labels.lock().unwrap() = LabelObservation::AstraOnly;
    let snapshots = get_all_snapshots(&f.env).await;
    let snapshot = &snapshots[&f.host.id];
    let check = async || {
        validate_reprovision_compatibility(
            snapshot,
            &f.host.dpu_ids,
            &f.env.pool,
            &f.env.config.rack_profiles,
            &f.env.config.bluefield_bmc_rules,
            f.updater.dpf.as_deref().unwrap(),
        )
        .await
    };
    let error = check().await.unwrap_err();
    assert!(error.to_string().contains("selected Bf4Generic deployment"));

    let mut txn = f.env.db_txn().await;
    let mut expected = db::expected_machine::find_by_bmc_mac_address(
        txn.as_mut(),
        snapshot.host_snapshot.status.bmc_info.mac.unwrap(),
    )
    .await
    .unwrap()
    .expect("the fixture has expected inventory");
    expected.data.interfaces.push(ExpectedInterface {
        physical_ifname: Some("C1-1-L1".to_string()),
        nic_type: Some("CX9".to_string()),
        ..Default::default()
    });
    db::expected_machine::update(txn.as_mut(), &expected)
        .await
        .unwrap();
    let discovered = db::dpa_interface::find_by_machine_id(
        txn.as_mut(),
        *f.host.id,
        model::dpa_interface::DpaSearchConfig {
            only_svpc: false,
            only_astra: true,
        },
    )
    .await
    .unwrap();
    assert!(discovered.is_empty());
    txn.commit().await.unwrap();

    check().await.unwrap();

    let snapshots = get_all_snapshots(&f.env).await;
    assert_eq!(
        f.updater
            .start_updates(&f.env.pool, &work_lock, 1, &HashSet::new(), &snapshots)
            .await
            .unwrap(),
        HashSet::from([f.host.id.into()])
    );
    f.env.run_machine_state_controller_iteration().await;
    let mut txn = f.env.db_txn().await;
    assert!(matches!(
        f.host.host().db_machine(&mut txn).await.state.value,
        ManagedHostState::DPUReprovision { .. }
    ));
    txn.commit().await.unwrap();

    // Record only execution's selector choice. Rejecting it stops before DPF
    // resource mutations while proving execution also uses expected CX9 data.
    f.verified_deployments.lock().unwrap().clear();
    *f.labels.lock().unwrap() = LabelObservation::Stale;
    f.env.run_machine_state_controller_iteration().await;
    assert_eq!(
        *f.verified_deployments.lock().unwrap(),
        vec![DpuDeploymentType::Bf4Astra]
    );
    let host = f.host.host().db_machine(&f.env.pool).await;
    assert!(matches!(
        host.state.value,
        ManagedHostState::Failed { details, .. }
            if matches!(&details.cause, FailureCause::DpfProvisioning { err } if err.contains("stale labels"))
    ));
}
