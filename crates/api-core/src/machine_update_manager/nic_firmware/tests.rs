// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use carbide_libmlx_model::firmware::FirmwareDeliveryMode;
use carbide_uuid::machine::{HostMachineId, MachineId, MachineIdSource, MachineType};
use db::TransactionVending as _;
use model::machine::ManagedHostState;
use model::machine::nic_firmware::NicFirmwarePreparationDiagnostic::Waiting;
use model::machine::nic_firmware::{
    NicFirmwareActivation, NicFirmwareExecutionOptions, NicFirmwareLockdownPolicy,
    NicFirmwareLockdownStatus, NicFirmwarePhase, NicFirmwarePreparation,
};
use tokio::task::JoinSet;

use super::*;
use crate::machine_update_manager::MachineUpdateManager;

// Failed workflows no longer retain artifacts, but still own their host's
// update slot until another lifecycle state takes over.
#[crate::sqlx_test]
async fn failed_workflow_occupies_its_host_until_state_departure(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let host: HostMachineId = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [17; 32],
        MachineType::Host,
    )
    .try_into()?;
    let mut operation = model::test_support::nic_firmware::operation();
    operation.phase = NicFirmwarePhase::Failed {
        reason: "settled failure after original lockdown readback".into(),
    };
    operation.validate()?;
    let mut txn = pool.txn_begin().await?;
    db::machine::create(
        &mut txn,
        None,
        &host.into(),
        ManagedHostState::NicFirmwareUpdating { operation },
        None,
        2,
    )
    .await?;
    txn.commit().await?;

    let mut txn = pool.txn_begin().await?;
    assert_eq!(
        NicFirmwareUpdate::default()
            .get_updates_in_progress(txn.as_mut())
            .await?,
        HashSet::from([host]),
    );
    txn.commit().await?;
    sqlx::query("UPDATE machines SET controller_state = $2 WHERE id = $1")
        .bind(host)
        .bind(sqlx::types::Json(ManagedHostState::Ready))
        .execute(&pool)
        .await?;
    let mut txn = pool.txn_begin().await?;
    assert!(
        NicFirmwareUpdate::default()
            .get_updates_in_progress(txn.as_mut())
            .await?
            .is_empty()
    );
    txn.commit().await?;
    Ok(())
}

/// Reload the current candidate after an iteration; the visible host state name
/// alone cannot distinguish a stale observation, capacity wait, or changed plan.
async fn pending_state(pool: &sqlx::PgPool, id: HostMachineId) -> NicFirmwarePreparation {
    match db::machine::find_one(pool, &id, Default::default())
        .await
        .unwrap()
        .unwrap()
        .state
        .value
    {
        ManagedHostState::CheckingNicFirmware { preparation } => preparation,
        state => panic!("expected pending host, got {state:?}"),
    }
}

/// A fresh whole-host publish returns true while this host owns a preparation check.
async fn publish(
    txn: &mut db::Transaction<'_>,
    id: HostMachineId,
    inventory: &model::machine::status::MlxDeviceObservation,
) -> Result<(), db::DatabaseError> {
    assert!(matches!(
        db::machine::publish_mlx_device_observation(txn, &id, inventory).await?,
        db::ConditionalWrite::Applied(true)
    ));
    Ok(())
}

/// Supply a read-only candidate or status under exactly the transaction used by the case.
async fn store_preparation(
    txn: &mut sqlx::PgConnection,
    id: HostMachineId,
    preparation: NicFirmwarePreparation,
) -> Result<(), db::DatabaseError> {
    db::machine::update_state(
        txn,
        &id,
        &ManagedHostState::CheckingNicFirmware { preparation },
    )
    .await
}

/// Await a committed state-change event instead of guessing when a manager pass
/// acquired its work lock or entered its periodic sleep.
struct StateEvents(tokio::sync::mpsc::UnboundedSender<(HostMachineId, ManagedHostState)>);

impl state_controller::state_change_emitter::StateChangeHook<HostMachineId, ManagedHostState>
    for StateEvents
{
    fn on_state_changed(
        &self,
        event: &state_controller::state_change_emitter::StateChangeEvent<
            '_,
            HostMachineId,
            ManagedHostState,
        >,
    ) {
        self.0
            .send((*event.object_id, event.new_state.clone()))
            .expect("state observer is alive");
    }
}

/// A full manager can complete an empty host at zero capacity. A changed host
/// keeps its original priority and rechecks an edited profile before using a slot.
#[crate::sqlx_test]
async fn zero_capacity_keeps_only_changed_hosts_pending(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use chrono::{Duration, Utc};
    use figment::Figment;
    use figment::providers::{Format, Toml};
    use model::machine::nic_firmware::NicFirmwarePlatform;
    use model::machine::status::MlxDeviceObservation;
    use model::machine::{CURRENT_STATE_MODEL_VERSION, MachineState};
    use model::nic_firmware::{NicFirmwareHardware, NicFirmwareProfileConfig};
    use model::test_support::{machine_snapshot, nic_firmware};

    use crate::cfg::file::CarbideConfig;

    let card = nic_firmware::target();
    let requested_at = Utc::now() - Duration::minutes(1);
    let pending = NicFirmwarePreparation {
        skip_reboot_wait: false,
        requested_at,
        diagnostic: None,
        targets: vec![],
        retry_inventory_after: None,
        preflight_inventory_received_at: None,
        observed_dispatch: None,
    };
    let changed: HostMachineId = machine_snapshot::host_machine_id().into();
    let empty: HostMachineId = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [99; 32],
        MachineType::Host,
    )
    .try_into()?;
    let mut txn = pool.txn_begin().await?;
    for (host, queued_at) in [
        (changed, requested_at),
        (empty, requested_at + Duration::seconds(1)),
    ] {
        db::machine::create(
            &mut txn,
            None,
            &host.into(),
            ManagedHostState::CheckingNicFirmware {
                preparation: NicFirmwarePreparation {
                    requested_at: queued_at,
                    ..pending.clone()
                },
            },
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?;
    }
    // Only the host with selected hardware needs a qualified DMI and exact profile.
    let topology = machine_snapshot::machine_snapshot_pg_json(changed)
        .topology
        .remove(0)
        .topology;
    let dmi = topology.discovery_data.info.dmi_data.clone().unwrap();
    sqlx::query("INSERT INTO machine_topologies (machine_id, topology) VALUES ($1,$2)")
        .bind(changed)
        .bind(sqlx::types::Json(topology))
        .execute(&mut *txn)
        .await?;
    let mut config = NicFirmwareProfileConfig {
        entries: vec![card.resolution.entry.clone()],
    };
    let profile = db::nic_firmware::create(&mut txn, &card.resolution.profile_id, &config).await?;
    let host = db::machine::find_one(&mut *txn, &changed, Default::default())
        .await?
        .unwrap();
    db::nic_firmware::set_machine_config(&mut txn, &changed, Some(&profile.id), None, host.version)
        .await?;
    let mut inventory = MlxDeviceObservation {
        observed_at: Utc::now(),
        received_at: None,
        devices: vec![],
    };
    inventory.devices.push(serde_json::from_value(serde_json::json!({
        "pci_name":card.pci_name,"device_type":"ConnectX","base_mac":"02:00:00:00:00:01",
        "part_number":card.resolution.entry.firmware.part_number, "psid":card.resolution.entry.firmware.psid,
        "fw_version_current":"0.9","fw_version_running":"0.9"
    }))?);
    publish(&mut txn, changed, &inventory).await?;
    txn.commit().await?;

    let mut site: CarbideConfig = Figment::new()
        .merge(Toml::file(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/cfg/test_data/full_config.toml"
        )))
        .extract()?;
    site.firmware_global.nic_firmware_updates_enabled = true;
    site.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::SiteCache;
    let expected_options = NicFirmwareExecutionOptions {
        verify_image: false,
        verify_version: true,
        activation: NicFirmwareActivation::CardReset {
            reset_level: 3,
            post_reset_verify_retry_interval_seconds: Some(12),
            post_reset_verify_timeout_seconds: Some(120),
        },
    };
    site.firmware_global.nic_firmware_platforms = vec![NicFirmwarePlatform {
        sys_vendor: dmi.sys_vendor,
        product_name: dmi.product_name,
        part_number: card.resolution.entry.firmware.part_number,
        psid: card.resolution.entry.firmware.psid,
        options: expected_options.clone(),
    }];
    let mut tasks = JoinSet::new();
    let locks = db::work_lock_manager::start(
        &mut tasks,
        pool.clone(),
        Default::default(),
        carbide_instrument::Instrumentation::noop(),
    )
    .await?;
    let manager = |capacity| {
        let mut cfg = site.clone();
        cfg.machine_updater.max_concurrent_machine_updates_absolute = Some(capacity);
        cfg.machine_updater.max_concurrent_machine_updates_percent = None;
        let module = NicFirmwareUpdate {
            firmware: cfg.firmware_global.clone(),
            legacy_pairs: vec![],
        };
        MachineUpdateManager::new_with_modules(
            pool.clone(),
            Arc::new(cfg),
            vec![Box::new(module)],
            locks.clone(),
            carbide_instrument::Instrumentation::noop(),
        )
    };
    // The first host's locked row must time out without rolling back or skipping the
    // later host. Only this manager pool has the short lock timeout.
    let mut held = pool.txn_begin().await?;
    sqlx::query("SELECT id FROM machines WHERE id = $1 FOR UPDATE")
        .bind(changed)
        .execute(&mut *held)
        .await?;
    let mut bounded = manager(0);
    bounded.database_connection = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect_with(
            pool.connect_options()
                .as_ref()
                .clone()
                .options([("lock_timeout", "100ms")]),
        )
        .await?;
    bounded.run_single_iteration().await?;
    assert_eq!(pending_state(&pool, changed).await, pending);
    let empty_after = db::machine::find_one(&pool, &empty, Default::default())
        .await?
        .unwrap();
    assert_eq!(
        empty_after.state.value,
        ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: true
            }
        }
    );
    assert!(
        empty_after
            .status
            .nic_firmware_baseline
            .unwrap()
            .preparation_checked
    );
    assert!(empty_after.status.mlx_device_observation.is_none());
    held.rollback().await?;
    bounded.database_connection.close().await;
    let zero = manager(0);
    zero.run_single_iteration().await?;
    let recovered = pending_state(&pool, changed).await;
    assert_eq!(recovered.requested_at, requested_at);
    assert_eq!(recovered.targets.len(), 1);
    // A new discovery now has a site policy. Only a fresh inventory can
    // distinguish absent cards from an unavailable MFT query.
    let hardware = NicFirmwareHardware {
        part_number: config.entries[0].firmware.part_number.clone(),
        psid: config.entries[0].firmware.psid.clone(),
    };
    let mut txn = pool.txn_begin().await?;
    db::nic_firmware::set_site_selection(&mut txn, &hardware, &profile.id, None).await?;
    db::nic_firmware::preparation::store_baseline(&mut txn, empty, &Default::default()).await?;
    let next_discovery = db::machine::database_now(&mut txn).await?;
    db::machine::update_state(
        &mut txn,
        &empty,
        &ManagedHostState::CheckingNicFirmware {
            preparation: NicFirmwarePreparation {
                requested_at: next_discovery,
                ..pending.clone()
            },
        },
    )
    .await?;
    txn.commit().await?;
    zero.run_single_iteration().await?;
    assert_eq!(
        pending_state(&pool, empty).await.diagnostic,
        Some(Waiting("waiting for fresh whole-host NIC inventory".into()))
    );
    // A collection from the preceding cycle is still stale even after a new receipt.
    let mut late = inventory.clone();
    late.devices.clear();
    late.observed_at = next_discovery - Duration::seconds(1);
    let mut txn = pool.txn_begin().await?;
    publish(&mut txn, empty, &late).await?;
    txn.commit().await?;
    zero.run_single_iteration().await?;
    assert_eq!(
        pending_state(&pool, empty).await.diagnostic,
        Some(Waiting("waiting for fresh whole-host NIC inventory".into()))
    );
    // A fresh but incomplete report must also request a replacement, rather
    // than letting the Scout poll return Noop forever.
    let mut txn = pool.txn_begin().await?;
    let mut incomplete = inventory.clone();
    incomplete.observed_at = db::machine::database_now(&mut txn).await?;
    incomplete.devices[0].fw_version_running = None;
    publish(&mut txn, empty, &incomplete).await?;
    txn.commit().await?;
    zero.run_single_iteration().await?;
    let retry = pending_state(&pool, empty).await;
    assert_eq!(retry.retry_inventory_after, Some(incomplete.observed_at));
    assert_eq!(
        retry.inventory_not_before(None, None),
        incomplete.observed_at
    );
    assert!(retry.targets.is_empty());
    // Confirmed empty inventory after the retry resumes discovery without a second reboot.
    inventory.devices.clear();
    let mut txn = pool.txn_begin().await?;
    inventory.observed_at = db::machine::database_now(&mut txn).await?;
    publish(&mut txn, empty, &inventory).await?;
    txn.commit().await?;
    let mut waiting = pending_state(&pool, changed).await;
    assert_eq!(waiting.targets.len(), 1);
    assert_eq!(
        waiting.targets[0].resolution.profile_version,
        profile.version
    );
    // A specific Scout error survives a manager pass and database reload. The same
    // display text from an ordinary wait must not be interpreted as Scout evidence.
    assert!(waiting.record_lockdown_status_error("device access timed out".into()));
    assert!(!waiting.record_lockdown_status_error("device access timed out".into()));
    let failed = waiting.diagnostic.take().unwrap();
    let display = "NIC lockdown status failed: device access timed out";
    assert_eq!(failed.to_string(), display);
    for (reported, expected) in [
        (failed.clone(), failed),
        (
            Waiting(display.into()),
            Waiting("waiting for correlated NIC lockdown status".into()),
        ),
    ] {
        waiting.diagnostic = Some(reported);
        let mut txn = pool.txn_begin().await?;
        store_preparation(&mut txn, changed, waiting).await?;
        txn.commit().await?;
        zero.run_single_iteration().await?;
        waiting = pending_state(&pool, changed).await;
        assert_eq!(waiting.diagnostic, Some(expected));
    }
    // Supply exactly the correlated readback. The public RPC proof is in the discovery test.
    waiting.targets[0].lockdown = Some(NicFirmwareLockdownStatus::Unlocked);
    let mut txn = pool.txn_begin().await?;
    store_preparation(&mut txn, changed, waiting).await?;
    txn.commit().await?;
    zero.run_single_iteration().await?;
    assert_eq!(
        db::machine::find_one(&pool, &empty, Default::default())
            .await?
            .unwrap()
            .state
            .value,
        empty_after.state.value
    );
    let waiting = pending_state(&pool, changed).await;
    assert_eq!(
        waiting.diagnostic,
        Some(Waiting("waiting for shared host update capacity".into()))
    );
    assert_eq!(waiting.requested_at, requested_at);
    assert_eq!(
        waiting.targets[0].lockdown,
        Some(NicFirmwareLockdownStatus::Unlocked)
    );

    // A new receipt for the same collection still can carry a changed MAC.
    // Recheck status before consulting the pinned card's lockdown key version.
    let latest = db::machine::find_one(&pool, &changed, Default::default())
        .await?
        .unwrap()
        .status
        .mlx_device_observation
        .unwrap();
    let mut txn = pool.txn_begin().await?;
    publish(&mut txn, changed, &latest).await?;
    txn.commit().await?;
    zero.run_single_iteration().await?;
    let mut refreshed = pending_state(&pool, changed).await;
    assert_ne!(
        refreshed.preflight_inventory_received_at,
        waiting.preflight_inventory_received_at
    );
    assert_eq!(refreshed.targets[0].lockdown, None);
    refreshed.targets[0].lockdown = Some(NicFirmwareLockdownStatus::Unlocked);
    let mut txn = pool.txn_begin().await?;
    store_preparation(&mut txn, changed, refreshed).await?;
    // The older host needs a NIC update. The younger host can go directly to
    // reprovision, so its request already needs the only physical slot.
    store_preparation(
        &mut txn,
        empty,
        NicFirmwarePreparation {
            requested_at: requested_at + Duration::microseconds(1),
            ..pending
        },
    )
    .await?;
    for id in [empty, changed] {
        assert!(
            db::host_machine_update::try_trigger_host_reprovisioning_request(&mut txn, "test", &id)
                .await?
        );
    }
    txn.commit().await?;
    manager(1).run_single_iteration().await?;
    let first = db::machine::find_one(&pool, &empty, Default::default())
        .await?
        .unwrap();
    assert_eq!(first.state.value, empty_after.state.value);
    assert!(first.host_reprovision_requested.is_some());
    let second = pending_state(&pool, changed).await;
    assert_eq!(
        second.diagnostic,
        Some(Waiting("waiting for shared host update capacity".into()))
    );
    assert_eq!(
        second.targets[0].lockdown,
        Some(NicFirmwareLockdownStatus::Unlocked)
    );
    // The first host's reprovision remains reserved in Discovered on the next sweep.
    manager(1).run_single_iteration().await?;
    assert_eq!(pending_state(&pool, changed).await, second);
    let mut txn = pool.txn_begin().await?;
    for id in [empty, changed] {
        db::host_machine_update::clear_host_reprovisioning_request(&mut txn, &id).await?;
    }
    txn.commit().await?;

    // A site edit wins while the old candidate is waiting. Giving it a slot now
    // must not consume the previous profile revision or its status result.
    config.entries[0].firmware.version = "1.2.4".into();
    let mut txn = pool.txn_begin().await?;
    let revised = db::nic_firmware::update(&mut txn, &profile.id, &config, profile.version).await?;
    txn.commit().await?;
    manager(1).run_single_iteration().await?;
    let revised_wait = pending_state(&pool, changed).await;
    assert_eq!(revised_wait.requested_at, requested_at);
    assert_eq!(
        revised_wait.targets[0].resolution.profile_version,
        revised.version
    );
    assert_eq!(revised_wait.targets[0].resolution.entry, config.entries[0]);
    assert_eq!(revised_wait.targets[0].lockdown, None);
    assert_eq!(
        revised_wait.diagnostic,
        Some(Waiting("waiting for correlated NIC lockdown status".into()))
    );
    let mut live = manager(1);
    let absolute = manager(1);
    let manager_for_race = manager(2);
    let withdrawal = manager(1);
    let mut stopped = manager(i32::MIN);
    site.machine_updater.max_concurrent_machine_updates_absolute = None;
    site.machine_updater.max_concurrent_machine_updates_percent = Some(33);
    live.max_concurrent_machine_updates = site.max_concurrent_machine_updates();
    // Keep the live manager fixture off the SQLx test thread's stack.
    Box::pin(check_live_wakeup(
        &pool,
        live,
        manager_for_race,
        changed,
        empty,
        revised_wait.clone(),
        &expected_options,
    ))
    .await?;
    // An absolute-budget wake only loads waiting hosts. It must account for
    // the NIC that is still flashing even though that host's snapshot is absent.
    let peer: HostMachineId =
        MachineId::new(MachineIdSource::Tpm, [1; 32], MachineType::Host).try_into()?;
    let mut waiting = pending_state(&pool, peer).await;
    waiting.diagnostic = None;
    let mut txn = pool.txn_begin().await?;
    store_preparation(&mut txn, peer, waiting).await?;
    txn.commit().await?;
    absolute
        .reconcile_updates(
            &tokio_util::sync::CancellationToken::new(),
            Some(tokio::time::Instant::now() + std::time::Duration::from_secs(10)),
        )
        .await?;
    assert_eq!(
        pending_state(&pool, peer).await.diagnostic,
        Some(Waiting("waiting for shared host update capacity".into()))
    );
    drop(zero);
    // Both hosts reserved reprovision, but the peer still needs inventory. A
    // new pass must lend its one physical slot to the older, checked candidate.
    let mut eligible = revised_wait;
    eligible.targets[0].lockdown = Some(NicFirmwareLockdownStatus::Locked);
    let mut peer_wait = pending_state(&pool, peer).await;
    let mut txn = pool.txn_begin().await?;
    peer_wait.requested_at = db::machine::database_now(&mut *txn).await?;
    store_preparation(&mut txn, changed, eligible).await?;
    store_preparation(&mut txn, peer, peer_wait).await?;
    txn.commit().await?;
    // Release this host's reservation after the first pass but before the manager
    // can spend it. The other Checking host still owns the last slot.
    let mut reader = pool.txn_begin().await?;
    db::nic_firmware_artifact::lock_retention(&mut reader).await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(reader.as_mut())
        .await?;
    let check = tokio::spawn(async move { withdrawal.run_single_iteration().await });
    db::test_support::postgres::wait_for_blocked_query(
        &mut db::db_read::PgPoolReader::from(pool.clone()),
        pid,
        "nic_firmware_artifact_retention",
    )
    .await;
    let mut txn = pool.txn_begin().await?;
    db::host_machine_update::clear_host_reprovisioning_request(&mut txn, &changed).await?;
    txn.commit().await?;
    reader.commit().await?;
    check.await??;
    assert_eq!(
        pending_state(&pool, changed).await.diagnostic,
        Some(Waiting("waiting for shared host update capacity".into()))
    );
    // Restoring the request restores its right to use its own reservation.
    let mut txn = pool.txn_begin().await?;
    assert!(
        db::host_machine_update::try_trigger_host_reprovisioning_request(
            &mut txn, "test", &changed
        )
        .await?
    );
    txn.commit().await?;
    absolute.run_single_iteration().await?;
    let admitted = db::machine::find_one(&pool, &changed, Default::default())
        .await?
        .unwrap();
    assert!(matches!(
        admitted.state.value,
        ManagedHostState::NicFirmwareUpdating { .. }
    ));
    assert_eq!(
        pending_state(&pool, peer).await.diagnostic,
        Some(Waiting("waiting for fresh whole-host NIC inventory".into()))
    );
    // A negative stop limit cannot wrap when both NIC and manual work already occupy slots.
    let probe =
        crate::tests::machine_update_manager::TestUpdateModule::new(Vec::new(), HashSet::new());
    stopped.update_modules.push(Box::new(probe.clone()));
    stopped.run_single_iteration().await?;
    assert_eq!(probe.get_clear_completed_updates_called(), 1);
    assert_eq!(probe.get_start_updates_called(), 0);
    tasks.shutdown().await;
    Ok(())
}

/// Resume the prepared candidate in the production loop. A queued reprovision
/// must survive NIC work, and cache membership appears only after the reader releases its lock.
async fn check_live_wakeup(
    pool: &sqlx::PgPool,
    mut live: MachineUpdateManager,
    mut manager_for_race: MachineUpdateManager,
    changed: HostMachineId,
    other_updating_host: HostMachineId,
    mut pending: NicFirmwarePreparation,
    expected_options: &NicFirmwareExecutionOptions,
) -> Result<(), Box<dyn std::error::Error>> {
    // Start the live loop with a long interval. Its first committed wait signals
    // that the subsequent admission can only come from the notification.
    let mut txn = pool.txn_begin().await?;
    pending.diagnostic = None;
    store_preparation(&mut txn, changed, pending).await?;
    db::machine::set_machine_maintenance_requested(
        &mut txn,
        changed,
        "test",
        model::machine::MachineMaintenanceOperation::PowerOn,
    )
    .await?;
    txn.commit().await?;
    let meter = carbide_utils::test_support::test_meter::TestMeter::default();
    let metrics = carbide_instrument::testing::MetricsCapture::for_registry(meter.registry());
    let starts = || {
        metrics.counter_delta(
            "carbide_firmware_updates_total",
            &[("target", "nic"), ("phase", "started")],
        )
    };
    live.instrumentation = carbide_instrument::Instrumentation::new(meter.meter());
    // One third of four hosts (rounded up) allows two updates. Counting just
    // the three waiting hosts would leave no slot after the ordinary update.
    let ordinary = crate::tests::machine_update_manager::TestUpdateModule::new(
        vec![other_updating_host],
        HashSet::new(),
    );
    live.update_modules.insert(0, Box::new(ordinary.clone()));
    live.run_interval = std::time::Duration::from_secs(600);
    let wake = Arc::new(tokio::sync::Notify::new());
    let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let emitter = state_controller::state_change_emitter::StateChangeEmitterBuilder::default()
        .hook(Box::new(StateEvents(events)))
        .build();
    let live = live.with_firmware_notifications(wake.clone(), Arc::new(emitter));
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut manager_tasks = JoinSet::new();
    live.start(&mut manager_tasks, cancel.clone())?;
    let (id, first) = tokio::time::timeout(std::time::Duration::from_secs(10), observed.recv())
        .await?
        .unwrap();
    // A state notification precedes release of the live pass's manager lease.
    // Wait for completion so the independent pass below can acquire it.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while metrics.counter_delta(
            "carbide_managed_loop_iterations_total",
            &[("manager", "machine_update_manager"), ("outcome", "ok")],
        ) < 1.0
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert_eq!(id, changed);
    let ManagedHostState::CheckingNicFirmware { mut preparation } = first else {
        panic!("first pass must await read-only status");
    };
    assert_eq!(
        preparation.diagnostic,
        Some(Waiting("waiting for correlated NIC lockdown status".into()))
    );

    assert_eq!(ordinary.get_start_updates_called(), 0);
    assert_eq!(ordinary.get_clear_completed_updates_called(), 1);

    let mut txn = pool.txn_begin().await?;
    preparation.targets[0].lockdown = Some(NicFirmwareLockdownStatus::Unlocked);
    // The manager visits the older preparation first, even with a larger machine ID.
    let peer: HostMachineId =
        MachineId::new(MachineIdSource::Tpm, [1; 32], MachineType::Host).try_into()?;
    assert!(peer < changed);
    let mut later = preparation.clone();
    later.requested_at += chrono::Duration::microseconds(1);
    db::machine::create(
        &mut txn,
        None,
        &peer.into(),
        ManagedHostState::CheckingNicFirmware {
            preparation: later.clone(),
        },
        None,
        model::machine::CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    let peer_version = db::machine::find_one(&mut *txn, &peer, Default::default())
        .await?
        .unwrap()
        .version;
    db::nic_firmware::set_machine_config(
        &mut txn,
        &peer,
        Some(&later.targets[0].resolution.profile_id),
        None,
        peer_version,
    )
    .await?;
    sqlx::query("INSERT INTO machine_topologies (machine_id, topology) SELECT $2,topology FROM machine_topologies WHERE machine_id=$1")
        .bind(changed).bind(peer).execute(&mut *txn).await?;
    let inventory = db::machine::find_one(&mut *txn, &changed, Default::default())
        .await?
        .unwrap()
        .status
        .mlx_device_observation
        .unwrap();
    let peer_mac = "02:00:00:00:00:03".parse()?;
    let mut peer_inventory = inventory.clone();
    peer_inventory.devices[0].base_mac = Some(peer_mac);
    later.targets[0].selector = model::nic_firmware::NicFirmwareCardSelector::Mac(peer_mac);
    publish(&mut txn, peer, &peer_inventory).await?;
    later.preflight_inventory_received_at =
        db::machine::find_one(&mut *txn, &peer, Default::default())
            .await?
            .unwrap()
            .status
            .mlx_device_observation
            .unwrap()
            .received_at;
    // The unrelated host still waiting for inventory stays queued through this pass.
    let dormant: HostMachineId =
        MachineId::new(MachineIdSource::Tpm, [2; 32], MachineType::Host).try_into()?;
    let missing_inventory = NicFirmwarePreparation {
        requested_at: later.requested_at + chrono::Duration::microseconds(1),
        targets: vec![],
        preflight_inventory_received_at: None,
        diagnostic: Some(Waiting("waiting for fresh whole-host NIC inventory".into())),
        ..later.clone()
    };
    db::machine::create(
        &mut txn,
        None,
        &dormant.into(),
        ManagedHostState::CheckingNicFirmware {
            preparation: missing_inventory.clone(),
        },
        None,
        model::machine::CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    db::machine::update_state(&mut txn, &peer, &ManagedHostState::Ready).await?;
    // Freeze the version actually enrolled for this MAC. The other candidate
    // stays unlocked and cannot supply the first host's selected key context.
    let mac = inventory.devices[0].base_mac.unwrap();
    db::credential_rotation::record_device_enrolled(
        &mut txn,
        mac,
        db::credential_rotation::CredentialRotationType::LockdownIkm,
        Some(7),
    )
    .await?;
    preparation.targets[0].lockdown = Some(NicFirmwareLockdownStatus::Locked);
    // A second target was deselected before its status arrived. The remaining
    // target can start this pass and must still wait for the reader below.
    let mut deselected = preparation.targets[0].clone();
    deselected.selector =
        model::nic_firmware::NicFirmwareCardSelector::Mac("02:00:00:00:00:02".parse()?);
    deselected.pci_name = "0000:04:00.0".into();
    deselected.lockdown = None;
    preparation.targets.push(deselected);
    store_preparation(&mut txn, changed, preparation).await?;
    // The reprovision has no executable step until Ready. Its one reserved host
    // slot can run NIC preparation first without dropping the actual request.
    assert!(
        db::host_machine_update::try_trigger_host_reprovisioning_request(
            &mut txn, "test", &changed
        )
        .await?
    );
    txn.commit().await?;
    let wait_for_blocked = |blocker: i32| {
        tokio::time::timeout(std::time::Duration::from_secs(10), async move {
            loop {
                let blocked: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))")
                .bind(blocker).fetch_one(pool).await.unwrap();
                if blocked {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
    };
    // A manual reprovision on another Ready host can take the last slot while
    // this automatic update waits for artifact retention. The subsequent pass
    // below exercises the same reservation while that peer is still Checking.
    manager_for_race.update_modules.insert(
        0,
        Box::new(crate::tests::machine_update_manager::TestUpdateModule::new(
            vec![other_updating_host],
            HashSet::new(),
        )),
    );
    let baseline_before = db::machine::find_one(pool, &changed, Default::default())
        .await?
        .unwrap()
        .status
        .nic_firmware_baseline;
    let mut reader = pool.txn_begin().await?;
    db::nic_firmware_artifact::lock_retention(&mut reader).await?;
    let reader_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *reader)
        .await?;
    let reserve_peer = async {
        wait_for_blocked(reader_pid).await?;
        let mut txn = pool.txn_begin().await?;
        assert!(
            db::host_machine_update::try_trigger_host_reprovisioning_request(
                &mut txn, "test", &peer
            )
            .await?
        );
        txn.commit().await?;
        reader.commit().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    // Give the manager its own task, as in production. Polling the manager
    // inline nests both large fixture frames around complete machine decoding.
    let check = tokio::spawn(async move { manager_for_race.run_single_iteration().await });
    let (reserved, checked) = tokio::join!(reserve_peer, check);
    reserved?;
    checked??;
    let waiting = pending_state(pool, changed).await;
    assert_eq!(
        waiting.diagnostic,
        Some(Waiting("waiting for shared host update capacity".into()))
    );
    assert_eq!(
        db::machine::find_one(pool, &changed, Default::default())
            .await?
            .unwrap()
            .status
            .nic_firmware_baseline,
        baseline_before
    );
    let mut txn = pool.txn_begin().await?;
    db::host_machine_update::clear_host_reprovisioning_request(&mut txn, &peer).await?;
    store_preparation(&mut txn, peer, later).await?;
    txn.commit().await?;
    // Keep a real artifact reader open before the final status arrives. The
    // manager must wait before publishing a new active digest membership.
    let mut reader = pool.txn_begin().await?;
    db::nic_firmware_artifact::lock_retention(&mut reader).await?;
    let reader_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *reader)
        .await?;

    // A deferred trigger runs inside COMMIT. Holding it distinguishes an event
    // sent immediately before COMMIT from one sent after the state is visible.
    sqlx::raw_sql(
        "CREATE FUNCTION hold_nic_admission() RETURNS trigger AS $$
         BEGIN PERFORM pg_advisory_xact_lock(7703); RETURN NEW; END;
         $$ LANGUAGE plpgsql;
         CREATE CONSTRAINT TRIGGER hold_nic_admission AFTER UPDATE ON machines
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
         WHEN (NEW.controller_state->>'state' = 'nicfirmwareupdating')
         EXECUTE FUNCTION hold_nic_admission();",
    )
    .execute(pool)
    .await?;
    let mut commit_gate = pool.txn_begin().await?;
    let commit_pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM pg_advisory_xact_lock(7703)")
            .fetch_one(&mut *commit_gate)
            .await?;
    // Stage the peer changes before the wake. The manager's snapshot sees
    // the old inventory and no request until this transaction commits.
    let mut changes = pool.txn_begin().await?;
    assert!(
        db::host_machine_update::try_trigger_host_reprovisioning_request(
            &mut changes,
            "test",
            &peer
        )
        .await?
    );
    let peer_version = db::machine::find_one(&mut *changes, &peer, Default::default())
        .await?
        .unwrap()
        .version;
    db::nic_firmware::set_machine_config(&mut changes, &peer, None, Some(&[]), peer_version)
        .await
        .expect("prepare the peer selection change");
    // Clear the matching site-default evidence as well as the per-host selection.
    let mut empty_inventory = peer_inventory;
    empty_inventory.devices.clear();
    empty_inventory.observed_at = db::machine::database_now(&mut *changes).await?;
    publish(&mut changes, peer, &empty_inventory).await?;
    assert_eq!(
        pending_state(pool, changed).await.targets[0].lockdown,
        Some(NicFirmwareLockdownStatus::Locked)
    );
    wake.notify_one();
    wait_for_blocked(reader_pid).await?;
    reader.commit().await?;
    let (committed, blocked) = tokio::join!(changes.commit(), wait_for_blocked(commit_pid));
    committed?;
    blocked?;
    // No more database work before releasing COMMIT. The event and metric
    // belong to the committed transition.
    assert!(matches!(
        observed.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(starts(), 0.0);
    commit_gate.commit().await?;
    let (id, reported) = tokio::time::timeout(std::time::Duration::from_secs(10), observed.recv())
        .await?
        .unwrap();
    let admitted = db::machine::find_one(pool, &changed, Default::default())
        .await?
        .unwrap();
    assert_eq!(id, changed);
    assert_eq!(reported, admitted.state.value);
    assert!(
        admitted
            .host_reprovision_requested
            .as_ref()
            .is_some_and(|r| r.started_at.is_none())
    );
    let ManagedHostState::NicFirmwareUpdating { operation } = admitted.state.value else {
        panic!("the slot must contain the admitted locked card");
    };
    assert_eq!(&operation.options, expected_options);
    assert_eq!(operation.delivery_mode, FirmwareDeliveryMode::SiteCache);
    assert_eq!(
        operation.targets[0].original_lockdown,
        NicFirmwareLockdownPolicy::Locked {
            mac_address: mac,
            ikm_version: 7
        }
    );
    assert!(admitted.machine_maintenance_requested.is_some());
    let (waiting_id, reported) =
        tokio::time::timeout(std::time::Duration::from_secs(10), observed.recv())
            .await?
            .unwrap();
    assert_eq!(waiting_id, peer);
    let waiting = pending_state(pool, peer).await;
    assert_eq!(
        reported,
        ManagedHostState::CheckingNicFirmware {
            preparation: waiting.clone()
        }
    );
    assert_eq!(
        waiting.diagnostic,
        Some(Waiting("waiting for shared host update capacity".into()))
    );
    assert!(waiting.targets.is_empty());
    let peer_host = db::machine::find_one(pool, &peer, Default::default())
        .await?
        .unwrap();
    assert!(
        peer_host
            .host_reprovision_requested
            .as_ref()
            .is_some_and(|r| r.started_at.is_none())
    );
    assert_eq!(starts(), 1.0);
    assert_eq!(pending_state(pool, dormant).await, missing_inventory);
    // Handling the NIC notification did not rerun periodic host or DPU work.
    assert_eq!(ordinary.get_start_updates_called(), 0);
    assert_eq!(ordinary.get_clear_completed_updates_called(), 1);
    cancel.cancel();
    // The absolute-budget pass must acquire the lease after this manager releases it.
    tokio::time::timeout(std::time::Duration::from_secs(10), manager_tasks.join_all())
        .await
        .expect("live update manager did not exit after cancellation");
    Ok(())
}
