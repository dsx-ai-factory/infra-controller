// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_libmlx_model::firmware::FirmwareDeliveryMode;
use carbide_machine_controller::config::firmware_global::NicFirmwarePlatform;
use carbide_utils::test_support::test_meter::TestMeter;
use model::hardware_info::HardwareInfo;
use model::machine::nic_firmware::NicFirmwareExecutionOptions;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
use model::machine::{MachineValidatingState, ValidationState};
use model::test_support::ManagedHostConfig;
use rpc::forge;

use super::*;
use crate::machine_update_manager::MachineUpdateManager;
use crate::test_support::fixture_config::FixtureDefault as _;
use crate::tests::common::api_fixtures::create_managed_host_with_config;

/// Connect initial discovery, direct update-manager passes and the existing Scout RPCs.
/// Recover the accepted operation in a fresh API context over the same database.
#[crate::sqlx_test]
async fn initial_preparation_applies_selected_firmware_before_ready(pool: sqlx::PgPool) {
    // This integration drives the ordinary host fixture and the whole state processor.
    Box::pin(discover_host_with_selected_firmware(pool)).await;
}

/// A stale scan is invalid. Return the fresh scan's collection time so the
/// caller can retry it after SKU replacement releases the catalog.
///
/// # Arguments
/// * `env` - API and database for the enrolled host.
/// * `id` - Host with an active whole-inventory request.
/// * `cutoff` - A qualifying collection must be strictly later than this time.
async fn reject_unqualified_empty_inventory(
    env: &TestEnv,
    id: HostMachineId,
    cutoff: chrono::DateTime<Utc>,
) -> chrono::DateTime<Utc> {
    let before = machine(env, id).await.status.mlx_device_observation;
    let publish_at = |at| {
        env.api
            .publish_mlx_device_report(empty_inventory_report(id, at))
    };
    assert_eq!(
        publish_at(cutoff).await.unwrap_err().code(),
        Code::InvalidArgument
    );
    assert_eq!(machine(env, id).await.status.mlx_device_observation, before);

    // Replacement takes the catalog before marking assigned hosts. Even a
    // fresh empty report must yield while the snapshot cannot prove eligibility.
    let mut replacing = env.db_txn().await;
    sqlx::query("LOCK TABLE machine_skus IN ACCESS EXCLUSIVE MODE")
        .execute(replacing.as_mut())
        .await
        .unwrap();
    let collected = Utc::now();
    assert_eq!(
        publish_at(collected).await.unwrap_err().code(),
        Code::Unavailable
    );
    db::machine::lock_managed_host_state(&mut replacing, &id)
        .await
        .unwrap();
    replacing.commit().await.unwrap();
    assert_eq!(machine(env, id).await.status.mlx_device_observation, before);
    collected
}

/// Insert a replacement between Scout's initial read and its locked status
/// write. The writer must still be able to lock the host, and the same read
/// must remain available when Scout retries.
///
/// # Arguments
/// * `env` - API and database for the enrolled host.
/// * `id` - Host with an outstanding lockdown status request.
/// * `card` - Physical target of that read.
async fn retry_status_after_sku_replacement(
    env: &TestEnv,
    id: HostMachineId,
    card: &NicFirmwareTarget,
) -> fac::MlxDeviceLockdown {
    let request = lockdown_action(env, id).await;
    let before = machine(env, id).await;
    let mut row = env.db_txn().await;
    db::machine::lock_by_id_for_update(row.as_mut(), &id.into())
        .await
        .unwrap();
    let row_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(row.as_mut())
        .await
        .unwrap();
    let report = publish(
        env,
        id,
        lockdown_observation(&request, card, status(card, false)),
    );
    tokio::pin!(report);
    crate::tests::common::postgres::pending_at(
        report.as_mut(),
        &env.pool,
        row_pid,
        "AND controller_state_version = $2 FOR UPDATE",
    )
    .await;
    let mut replacing = env.db_txn().await;
    sqlx::query("LOCK TABLE machine_skus IN ACCESS EXCLUSIVE MODE NOWAIT")
        .execute(replacing.as_mut())
        .await
        .unwrap();
    row.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), report)
        .await
        .expect("Scout must yield while the catalog is locked");
    db::machine::lock_managed_host_state(&mut replacing, &id)
        .await
        .unwrap();
    replacing.commit().await.unwrap();
    let after = machine(env, id).await;
    assert_eq!(after.state.value, before.state.value);
    assert_eq!(after.state.version, before.state.version);
    let retry = report_lockdown(env, id, card, status(card, false)).await;
    assert_eq!(retry, request);
    retry
}

async fn discover_host_with_selected_firmware(pool: sqlx::PgPool) {
    let card = fixtures::target();
    let firmware = &card.resolution.entry.firmware;
    let dmi = HardwareInfo::from(&ManagedHostConfig::default())
        .dmi_data
        .unwrap();
    let mut config = get_config();
    config.ewethers_config = None;
    config.firmware_global.autoupdate = false;
    config
        .dpu_config
        .dpu_nic_firmware_reprovision_update_enabled = false;
    config
        .machine_updater
        .max_concurrent_machine_updates_absolute = Some(1);
    config
        .machine_updater
        .max_concurrent_machine_updates_percent = None;
    config.firmware_global.nic_firmware_updates_enabled = true;
    config.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::Direct;
    config.firmware_global.nic_firmware_platforms = vec![NicFirmwarePlatform {
        sys_vendor: dmi.sys_vendor,
        product_name: dmi.product_name,
        part_number: firmware.part_number.clone(),
        psid: firmware.psid.clone(),
        options: NicFirmwareExecutionOptions {
            verify_version: true,
            verify_image: false,
            activation: NicFirmwareActivation::CardReset {
                reset_level: 3,
                post_reset_verify_timeout_seconds: None,
                post_reset_verify_retry_interval_seconds: None,
            },
        },
    }];
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let meter = TestMeter::default();
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    // Persist an ordinary site selection before this host enters initial discovery.
    env.api
        .create_nic_firmware_profile(Request::new(forge::CreateNicFirmwareProfileRequest {
            id: "east-west".into(),
            config: Some(forge::NicFirmwareProfileConfig {
                entries: vec![card.resolution.entry.clone().into()],
            }),
        }))
        .await
        .unwrap();
    env.api
        .set_nic_firmware_site_selection(Request::new(forge::SetNicFirmwareSiteSelectionRequest {
            hardware: Some(forge::NicFirmwareHardware {
                part_number: firmware.part_number.clone(),
                psid: firmware.psid.clone(),
            }),
            action: Some(
                forge::set_nic_firmware_site_selection_request::Action::ProfileId(
                    "east-west".into(),
                ),
            ),
            if_version_match: None,
        }))
        .await
        .unwrap();
    let host = create_managed_host_with_config(
        &env,
        ManagedHostConfig {
            expected_state: ManagedHostState::HostInit {
                machine_state: MachineState::Discovered {
                    skip_reboot_wait: false,
                },
            },
            ..env.managed_host_config()
        },
    )
    .await;
    let id = *host.id;
    let mut updated = device(&card);
    let identity = NicFirmwareCardSelector::Guid(updated.base_guid.clone().unwrap());
    // Normal inventory also includes the host's managed DPU on a different slot.
    let host_before = machine(&env, id).await;
    let dpu = pb::MlxDeviceInfo {
        pci_name: "0000:fe:00.0".into(),
        base_mac: host_before
            .status
            .interfaces
            .iter()
            .find(|i| i.attached_dpu_machine_id.is_some())
            .unwrap()
            .mac_address
            .to_string(),
        base_guid: None,
        device_type: "BlueField".into(),
        ..updated.clone()
    };
    let old = pb::MlxDeviceInfo {
        fw_version_current: "0.9.0".into(),
        fw_version_running: Some("0.9.0".into()),
        ..updated.clone()
    };
    host.host().reboot_completed().await;
    env.run_machine_state_controller_iteration_until_state_condition(&id, 5, |m| {
        matches!(
            m.current_state(),
            ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware { .. }
            }
        )
    })
    .await;
    assert!(matches!(
        action(&env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    // A collection predating enrollment cannot establish that this host has no NICs.
    let checking = machine(&env, id).await;
    let ManagedHostState::HostInit {
        machine_state: MachineState::CheckingNicFirmware { preparation },
    } = checking.current_state()
    else {
        panic!("expected the initial firmware preflight")
    };
    let collected = reject_unqualified_empty_inventory(&env, id, preparation.requested_at).await;
    inventory_at(&env, id, Vec::new(), collected).await;
    assert_eq!(
        stored_inventory(&env.pool, id).await.unwrap().observed_at,
        collected
    );
    inventory(&env, id, vec![old.clone(), dpu.clone()]).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    // Even identical card facts come from a different collection. A delayed
    // status reply must not qualify the replacement collection for admission.
    let stale_request = lockdown_action(&env, id).await;
    let before_recollection = machine(&env, id).await;
    let ManagedHostState::HostInit {
        machine_state:
            MachineState::CheckingNicFirmware {
                preparation: before,
            },
    } = before_recollection.current_state()
    else {
        panic!("expected a saved lockdown preflight")
    };
    inventory(&env, id, vec![old.clone(), dpu.clone()]).await;
    publish(
        &env,
        id,
        lockdown_observation(&stale_request, &card, status(&card, false)),
    )
    .await;
    let rejected = machine(&env, id).await;
    let ManagedHostState::HostInit {
        machine_state: MachineState::CheckingNicFirmware { preparation: after },
    } = rejected.current_state()
    else {
        panic!("a stale status must leave initial checking in place")
    };
    assert_eq!(
        after.preflight_inventory_received_at,
        before.preflight_inventory_received_at
    );
    assert_eq!(after.targets.len(), before.targets.len());
    assert!(after.targets.iter().all(|target| target.lockdown.is_none()));
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let preflight = retry_status_after_sku_replacement(&env, id, &card).await;
    assert!(matches!(
        preflight.request,
        Some(LockdownRequest::Status(_))
    ));

    // Both restart verifiers can issue another reset. Neither a host retry nor
    // an attached DPU retry may overlap an otherwise qualified NIC update.
    for (scenario, rebooting_id) in [
        ("host verification", id.into()),
        ("attached DPU verification", host.dpu().id.into()),
    ] {
        let reboot = MachineLastRebootRequested {
            time: Utc::now(),
            mode: MachineLastRebootRequestedMode::Reboot,
            restart_verified: Some(false),
            verification_attempts: Some(2),
        };
        let mut txn = env.db_txn().await;
        db::machine::record_reboot_request(&rebooting_id, txn.as_mut(), &reboot)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let before_manager = machine(&env, id).await;
        manager.run_single_iteration().await.unwrap();
        let blocked = machine(&env, id).await;
        assert_eq!(
            blocked.state.value, before_manager.state.value,
            "{scenario}"
        );
        assert_eq!(
            blocked.state.version, before_manager.state.version,
            "{scenario}"
        );
        assert_eq!(
            db::machine::find_one(&env.pool, &rebooting_id, Default::default())
                .await
                .unwrap()
                .unwrap()
                .status
                .last_reboot_requested,
            Some(reboot),
            "{scenario}: the manager must not change reboot bookkeeping"
        );

        // Unsupported logs retain the existing None policy. The controller
        // commits that result, then a fresh collection can qualify the NIC again.
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        assert_eq!(
            db::machine::find_one(&env.pool, &rebooting_id, Default::default())
                .await
                .unwrap()
                .unwrap()
                .status
                .last_reboot_requested
                .unwrap()
                .restart_verified,
            None,
            "{scenario}"
        );
        let reconciled = machine(&env, id).await;
        let ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } = reconciled.current_state()
        else {
            panic!("{scenario}: verification must return to NIC preflight")
        };
        assert!(preparation.targets.is_empty(), "{scenario}");
        assert!(
            preparation.current_inventory(&reconciled.status).is_none(),
            "{scenario}: verification must commit a fresh collection requirement"
        );
        inventory(&env, id, vec![old.clone(), dpu.clone()]).await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        report_lockdown(&env, id, &card, status(&card, false)).await;
    }
    // Disablement must stop a fully prepared candidate before admission, even
    // with free capacity. It must leave its saved preflight available for re-enable.
    let mut disabled = (*env.config).clone();
    disabled.firmware_global.nic_firmware_updates_enabled = false;
    let disabled_manager = MachineUpdateManager::new(
        env.pool.clone(),
        disabled.clone().into(),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    let before_disabled_pass = machine(&env, id).await;
    let baseline_before_disabled_pass = saved_baseline(&env, id).await;
    disabled_manager.run_single_iteration().await.unwrap();
    let after_disabled_pass = machine(&env, id).await;
    assert_eq!(
        after_disabled_pass.state.value,
        before_disabled_pass.state.value
    );
    assert_eq!(
        after_disabled_pass.state.version,
        before_disabled_pass.state.version
    );
    assert_eq!(
        saved_baseline(&env, id).await,
        baseline_before_disabled_pass
    );

    manager.run_single_iteration().await.unwrap();
    let admitted = operation(&env, id).await;
    let [target] = admitted.targets.as_slice() else {
        panic!("only the selected host NIC may be flashed")
    };
    assert_eq!(target.selector, identity);
    assert_eq!(target.resolution.entry, card.resolution.entry);
    assert_eq!(admitted.delivery_mode, FirmwareDeliveryMode::Direct);
    assert_eq!(
        admitted.options,
        NicFirmwareExecutionOptions {
            verify_version: true,
            verify_image: false,
            activation: NicFirmwareActivation::CardReset {
                reset_level: 3,
                post_reset_verify_timeout_seconds: None,
                post_reset_verify_retry_interval_seconds: None,
            },
        }
    );
    let deletion = env
        .api
        .admin_force_delete_machine(Request::new(forge::AdminForceDeleteMachineRequest {
            host_query: id.to_string(),
            ..Default::default()
        }))
        .await
        .unwrap_err();
    assert_eq!(deletion.code(), Code::FailedPrecondition);
    assert!(deletion.message().contains("NIC firmware"));

    // Discovery can repeat the current link, but cannot recreate a cleared link
    // while the frozen selection can reach Scout. Reuse the same interface below.
    let attached = host_before
        .status
        .interfaces
        .iter()
        .find(|i| i.attached_dpu_machine_id.is_some())
        .unwrap();
    let dpu_id = MachineId::from(attached.attached_dpu_machine_id.unwrap());
    let mut links = env.pool.txn_begin().await.unwrap();
    db::machine_interface::associate_interface_with_dpu_machine(&attached.id, &dpu_id, &mut links)
        .await
        .unwrap();
    sqlx::query("UPDATE machine_interfaces SET attached_dpu_machine_id=NULL WHERE id=$1")
        .bind(attached.id)
        .execute(links.as_mut())
        .await
        .unwrap();
    assert!(
        matches!(db::machine_interface::associate_interface_with_dpu_machine(&attached.id, &dpu_id, &mut links).await,
        Err(db::DatabaseError::FailedPrecondition(message)) if message.contains("NIC firmware"))
    );
    links.rollback().await.unwrap();

    // The fresh API/controller context shares durable state, but its rollout
    // flag and platform list are disabled. Accepted work still uses its saved policy.
    disabled.firmware_global.nic_firmware_platforms.clear();
    let recovery = create_test_env_with_overrides(
        env.pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(disabled)),
            ..TestEnvOverrides::no_network_segments()
        },
    )
    .await;
    let fac::mlx_device_action::Command::ObserveFirmwareUpdate(observe) =
        command(action(&recovery, id).await)
    else {
        panic!("the fresh API context must locate the original receipt")
    };
    assert_eq!(observe.operation_id, admitted.operation_id);
    publish(&recovery, id, missing(&admitted, target, "helper")).await;
    recovery
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    report_lockdown(&recovery, id, &card, status(&card, false)).await;
    recovery
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    // A historical S-VPC write is still an obligation, but does not prove this
    // operation reached Scout. Missing inventory must remain recoverable here.
    let mut txn = recovery.db_txn().await;
    let NicFirmwareCardSelector::Guid(guid) = &identity else {
        panic!("the fixture reports a stable GUID")
    };
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        baseline
            .cards
            .push(fixtures::verified_card(guid, "ConnectX"));
        baseline.record_svpc_write(firmware);
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let historical = saved_baseline(&recovery, id).await;
    let historical_writes = historical.writes;
    assert_eq!(historical_writes.len(), 1);
    assert_eq!(historical_writes[0].identity, identity);
    let historical_write = serde_json::to_value(&historical_writes[0]).unwrap();
    assert_eq!(
        historical_write["hardware"]["part_number"],
        firmware.part_number
    );
    assert_eq!(historical_write["hardware"]["psid"], firmware.psid);
    assert_eq!(historical_write["submission"], serde_json::Value::Null);
    // A later inventory can lose the selected card without changing the state
    // revision. Recover any lost receipt and recollect before publishing a burn.
    inventory(&recovery, id, vec![dpu.clone()]).await;
    assert!(matches!(command(action(&recovery, id).await),
        fac::mlx_device_action::Command::ObserveFirmwareUpdate(request) if request.operation_id == admitted.operation_id));
    assert!(matches!(
        action(&recovery, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    // An active operation can request replacement inventory. Its saved state
    // cutoff still rejects an old collection, but later polls must not move it.
    let collected_at = reject_unqualified_empty_inventory(
        &recovery,
        id,
        machine(&recovery, id).await.current_version().timestamp(),
    )
    .await;
    assert!(matches!(
        action(&recovery, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    assert!(
        machine(&recovery, id)
            .await
            .status
            .last_scout_contact_time
            .unwrap()
            > collected_at,
        "the empty collection must predate the later poll"
    );
    inventory_at(&recovery, id, Vec::new(), collected_at).await;
    assert!(
        machine(&recovery, id)
            .await
            .status
            .mlx_device_observation
            .unwrap()
            .devices
            .is_empty()
    );
    assert!(matches!(
        command(action(&recovery, id).await),
        fac::mlx_device_action::Command::ObserveFirmwareUpdate(_)
    ));
    assert!(matches!(
        action(&recovery, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    assert_eq!(
        saved_baseline(&recovery, id).await.writes,
        historical_writes
    );
    inventory(&recovery, id, vec![old.clone(), dpu.clone()]).await;
    let fac::mlx_device_action::Command::UpdateFirmware(update) =
        command(action(&recovery, id).await)
    else {
        panic!("Core must submit the frozen firmware selection")
    };
    assert_eq!(
        update.profile.unwrap().flash_spec.unwrap().firmware_url,
        card.resolution.entry.image.url.as_str()
    );
    assert_eq!(update.operation_id, admitted.operation_id);
    let handed_out = saved_baseline(&recovery, id).await;
    assert!(matches!(&handed_out.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying { submitted, .. })
            if submitted == &vec![target.selector.clone()]));
    // After handout the supervisor may own a sticky claim. A lost receipt
    // must stay observable if Scout cannot finish another inventory scan.
    inventory(&recovery, id, vec![dpu.clone()]).await;
    for _ in 0..2 {
        assert!(matches!(command(action(&recovery, id).await),
            fac::mlx_device_action::Command::ObserveFirmwareUpdate(request) if request.operation_id == admitted.operation_id));
    }
    // The same supervisor never received the lost handout. Keep its uncertain
    // submission while Scout recollects the returning card, then resend the same ID.
    let in_flight = operation(&recovery, id).await;
    publish(
        &recovery,
        id,
        missing(&in_flight, &in_flight.targets[0], "helper"),
    )
    .await;
    assert_eq!(saved_baseline(&recovery, id).await, handed_out);
    inventory(&recovery, id, vec![old, dpu.clone()]).await;
    let fac::mlx_device_action::Command::UpdateFirmware(retry) =
        command(action(&recovery, id).await)
    else {
        panic!("the returning card must resume its original operation")
    };
    assert_eq!(retry.operation_id, admitted.operation_id);
    assert_eq!(saved_baseline(&recovery, id).await, handed_out);
    publish(
        &recovery,
        id,
        observation(
            &admitted,
            target,
            FirmwareResult::Receipt(complete(&admitted, target).into()),
        ),
    )
    .await;
    recovery
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    // MFT commonly omits domain zero when reporting the same physical PCI function.
    updated.pci_name = card.pci_name.trim_start_matches("0000:").to_owned();
    inventory(&recovery, id, vec![updated.clone(), dpu.clone()]).await;
    recovery
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    let request = lockdown_action(&recovery, id).await;
    let mut readback = lockdown_observation(&request, &card, status(&card, false));
    readback.device_info = Some(updated.clone());
    publish(&recovery, id, readback).await;
    recovery
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    let saved = saved_baseline(&recovery, id).await;
    assert_eq!(
        saved.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying {
            cards: vec![identity.clone()],
            submitted: vec![target.selector.clone()],
        })
    );
    assert_eq!(saved.cards[0].image, card.resolution.entry.image);
    assert!(saved.writes.is_empty());
    assert!(matches!(
        machine(&recovery, id).await.state.value,
        ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForPlatformConfiguration { .. }
        }
    ));

    // Use the original fixture's simulated BMC throughout ordinary platform preparation.
    env.run_machine_state_controller_iteration_until_state_condition(&id, 20, |m| matches!(
        m.current_state(), ManagedHostState::HostInit { machine_state: MachineState::WaitingForLockdown { lockdown_info } }
            if lockdown_info.state == model::machine::LockdownState::WaitForDPUUp
    )).await;
    host.network_configured(&env).await;
    env.run_machine_state_controller_iteration_until_state_matches(
        &id,
        30,
        ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery,
        },
    )
    .await;
    assert!(matches!(
        action(&recovery, id).await,
        fac::Action::Rediscovery(_)
    ));
    host.host().discovery_completed().await;
    env.run_ib_fabric_monitor_iteration().await;
    crate::tests::common::api_fixtures::host::host_uefi_setup(&env, id).await;
    for _ in 0..40 {
        match machine(&env, id).await.state.value {
            ManagedHostState::HostInit {
                machine_state: MachineState::Discovered { .. },
            } => break,
            ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForLockdown { .. },
            } => host.network_configured(&env).await,
            ManagedHostState::Validation {
                validation_state:
                    ValidationState::MachineValidation {
                        machine_validation: MachineValidatingState::MachineValidating { .. },
                    },
            } => host.machine_validation_completed().await,
            _ => {}
        }
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
    }
    host.host().reboot_completed().await;
    recovery
        .run_machine_state_controller_iteration_until_state_condition(&id, 5, |m| {
            matches!(
                m.current_state(),
                ManagedHostState::HostInit {
                    machine_state: MachineState::CheckingNicFirmware { .. }
                }
            )
        })
        .await;
    assert!(matches!(
        action(&recovery, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    // A bad post-boot read cannot consume the saved qualification. Once Scout
    // reports the running version correctly, the same host can become Ready.
    let before_verification = saved_baseline(&recovery, id).await;
    let incorrect = pb::MlxDeviceInfo {
        fw_version_running: Some("0.9.0".into()),
        ..updated.clone()
    };
    inventory(&recovery, id, vec![incorrect, dpu.clone()]).await;
    recovery
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    let rejected = machine(&recovery, id).await;
    let ManagedHostState::HostInit {
        machine_state: MachineState::CheckingNicFirmware { preparation },
    } = rejected.current_state()
    else {
        panic!("an incorrect running version must retain the post-boot check")
    };
    assert_eq!(
        preparation.diagnostic.as_deref(),
        Some("waiting for verification of previously updated NICs")
    );
    assert_eq!(saved_baseline(&recovery, id).await, before_verification);
    inventory(&recovery, id, vec![updated, dpu]).await;
    recovery
        .run_machine_state_controller_iteration_until_state_matches(&id, 5, ManagedHostState::Ready)
        .await;
    let qualified = saved_baseline(&recovery, id).await;
    assert_eq!(qualified.initial_preparation, None);
    assert_eq!(qualified.cards[0].identity, identity);
    assert_eq!(qualified.cards[0].firmware.version, firmware.version);
}

/// After a DPF claim, discovery must preserve the link to a started DPU while
/// the host is still Ready so a retry can find that DPU.
#[crate::sqlx_test]
async fn reserved_dpf_restart_preserves_its_interface_association(
    pool: sqlx::PgPool,
) -> eyre::Result<()> {
    use model::dpu_machine_update::DpuMachineUpdate;
    use model::machine_interface::InterfaceType;

    use crate::tests::common::api_fixtures::create_managed_host_multi_dpu;

    let env = environment(pool).await;
    let host = create_managed_host_multi_dpu(&env, 2).await;
    let original = host.dpu().id;
    let replacement = host.dpu_n(1).id;
    let snapshot = machine(&env, *host.id).await;
    assert_eq!(snapshot.current_state(), &ManagedHostState::Ready);
    let interface = snapshot
        .status
        .interfaces
        .iter()
        .find(|i| {
            i.interface_type == InterfaceType::Data && i.attached_dpu_machine_id == Some(original)
        })
        .unwrap()
        .id;

    // Only the original DPU is outdated. The other DPU stays idle so checking
    // the replacement's request in place of the original's would allow the rebind.
    let mut claim = env.db_txn().await;
    db::machine::mark_machine_ingestion_done_with_dpf(claim.as_mut(), &host.id.into()).await?;
    let outdated = DpuMachineUpdate {
        host_machine_id: *host.id,
        dpu_machine_id: original,
        firmware_version: "old-bfb".into(),
        dpf_managed: true,
    };
    assert!(
        db::dpu_machine_update::trigger_reprovisioning_for_managed_host(
            claim.as_mut(),
            &[outdated]
        )
        .await?
    );
    db::machine::update_dpu_reprovision_start_time(&original, claim.as_mut()).await?;
    db::nic_firmware::baseline::update(&mut claim, *host.id, |baseline| {
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
        baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
            cards: Vec::new(),
            submitted: Vec::new(),
        });
    })
    .await?;
    claim.commit().await?;

    let associate = async |txn: &mut db::Transaction<'_>, dpu: MachineId| {
        db::machine_interface::associate_interface_with_dpu_machine(&interface, &dpu, txn).await
    };
    let installed = || db::machine_interface::find_one(&env.pool, interface);
    let mut discovery = env.db_txn().await;
    assert_eq!(associate(&mut discovery, original.into()).await?, interface);
    let rejected = associate(&mut discovery, replacement.into())
        .await
        .unwrap_err();
    assert!(
        matches!(rejected, db::DatabaseError::FailedPrecondition(message) if message.contains("NIC firmware"))
    );
    discovery.commit().await?;
    assert_eq!(installed().await?.attached_dpu_machine_id, Some(original));

    // The NIC window can continue after DPU work retires. The host's next
    // discovery may then replace the link without waiting for the NIC flash.
    let mut complete = env.db_txn().await;
    db::machine::clear_dpu_reprovisioning_request(complete.as_mut(), &original, false).await?;
    complete.commit().await?;
    let mut discovery = env.db_txn().await;
    associate(&mut discovery, replacement.into()).await?;
    discovery.commit().await?;
    assert_eq!(
        installed().await?.attached_dpu_machine_id,
        Some(replacement)
    );
    Ok(())
}

/// An update slot is needed only for a flash. Confirmed absence and a selected
/// NIC already running the requested version can both finish at zero capacity.
#[crate::sqlx_test]
async fn initial_preparation_without_updates_needs_no_update_slot(pool: sqlx::PgPool) {
    enum Policy {
        None,
        Site,
        Machine,
    }

    let mut config = get_config();
    config.firmware_global.nic_firmware_updates_enabled = true;
    config
        .machine_updater
        .max_concurrent_machine_updates_percent = None;
    config
        .machine_updater
        .max_concurrent_machine_updates_absolute = Some(0);
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let target = fixtures::target();
    let firmware = &target.resolution.entry.firmware;
    let hardware = model::nic_firmware::NicFirmwareHardware {
        part_number: firmware.part_number.clone(),
        psid: firmware.psid.clone(),
    };
    let mut txn = env.db_txn().await;
    db::nic_firmware::create(
        &mut txn,
        &target.resolution.profile_id,
        &model::nic_firmware::NicFirmwareProfileConfig {
            entries: vec![target.resolution.entry.clone()],
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let mut site_version = None;
    for (scenario, policy, devices, historical_write) in [
        // A profile's existence alone does not select any firmware for this host.
        ("no selected policy", Policy::None, None, false),
        // Re-ingestion preserves an unselected legacy write through boot configuration.
        (
            "unselected historical write with pending boot verification",
            Policy::None,
            None,
            true,
        ),
        // A site selection has nothing to update on a host with no eligible NICs.
        (
            "site policy with empty inventory",
            Policy::Site,
            Some(Vec::new()),
            false,
        ),
        // The public API accepts a machine profile before its empty inventory arrives.
        (
            "machine profile with empty inventory",
            Policy::Machine,
            Some(Vec::new()),
            false,
        ),
        // A selected NIC already at the requested version needs no update slot.
        (
            "selected version is current",
            Policy::Site,
            Some(vec![device(&target)]),
            false,
        ),
    ] {
        let mut txn = env.db_txn().await;
        if let Some(version) = site_version.take() {
            db::nic_firmware::clear_site_selection(&mut txn, &hardware, version)
                .await
                .unwrap();
        }
        if matches!(policy, Policy::Site) {
            site_version = Some(
                db::nic_firmware::set_site_selection(
                    &mut txn,
                    &hardware,
                    &target.resolution.profile_id,
                    None,
                )
                .await
                .unwrap()
                .version,
            );
        }
        txn.commit().await.unwrap();
        let host = create_managed_host_with_config(
            &env,
            ManagedHostConfig {
                expected_state: ManagedHostState::HostInit {
                    machine_state: MachineState::Discovered {
                        skip_reboot_wait: false,
                    },
                },
                ..env.managed_host_config()
            },
        )
        .await;
        let id = *host.id;
        if matches!(policy, Policy::Machine) {
            env.api
                .set_machine_nic_firmware_config(Request::new(
                    forge::SetMachineNicFirmwareConfigRequest {
                        machine_id: Some(id.into()),
                        if_version_match: Some(machine(&env, id).await.version.to_string()),
                        action: Some(
                            forge::set_machine_nic_firmware_config_request::Action::ProfileId(
                                target.resolution.profile_id.to_string(),
                            ),
                        ),
                        card_selections: None,
                    },
                ))
                .await
                .unwrap();
        }
        assert_eq!(
            saved_baseline(&env, id).await.initial_preparation,
            Some(InitialNicFirmwareStage::Discovery),
        );
        let retained_history = if historical_write {
            // A reset can preserve this approval and legacy write while initial
            // discovery creates Discovery. No selected policy makes it due here.
            let prior = fixtures::verified_card("previous-card", "ConnectX-7");
            let mut txn = env.db_txn().await;
            db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
                baseline.cards.push(prior);
                baseline.record_cx7_write();
            })
            .await
            .unwrap();
            let desired = db::machine_desired_boot_interface::get(&mut txn, &id)
                .await
                .unwrap()
                .expect("ingestion selects the host boot interface");
            let pending = db::machine_desired_boot_interface::force_reconcile(
                txn.as_mut(),
                &id,
                &desired.value,
                model::machine_boot_interface::BootInterfaceSelectionAuthority::Existing,
            )
            .await
            .unwrap()
            .desired;
            txn.commit().await.unwrap();
            let before = saved_baseline(&env, id).await;
            assert_eq!(
                before.initial_preparation,
                Some(InitialNicFirmwareStage::Discovery)
            );
            assert_eq!(before.writes.len(), 1);
            Some((before, pending))
        } else {
            None
        };
        host.host().reboot_completed().await;
        if let Some(devices) = devices.as_ref() {
            env.run_machine_state_controller_iteration_until_state_condition(&id, 5, |m| {
                matches!(
                    m.current_state(),
                    ManagedHostState::HostInit {
                        machine_state: MachineState::CheckingNicFirmware { .. }
                    }
                )
            })
            .await;
            env.run_machine_state_controller_iteration_without_requeue()
                .await;
            let waiting = machine(&env, id).await;
            let ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware { preparation },
            } = waiting.current_state()
            else {
                panic!("selected policy must wait for a requested inventory")
            };
            assert_eq!(
                preparation.diagnostic.as_deref(),
                Some("waiting for NIC inventory")
            );
            assert!(matches!(
                action(&env, id).await,
                fac::Action::MlxDeviceInfoReport(_)
            ));

            let mut report_devices = devices.clone();
            if !report_devices.is_empty() {
                // The managed-host fixture has an attached DPU. Identify its
                // separate slot so this row proves the selected NIC is current.
                let attached = waiting
                    .status
                    .interfaces
                    .iter()
                    .find(|interface| interface.attached_dpu_machine_id.is_some())
                    .unwrap();
                report_devices.push(pb::MlxDeviceInfo {
                    pci_name: "0000:fe:00.0".into(),
                    base_mac: attached.mac_address.to_string(),
                    base_guid: None,
                    device_type: "BlueField".into(),
                    ..device(&target)
                });
            }
            let report_count = report_devices.len();
            let observed_at = inventory(&env, id, report_devices).await;
            let report = machine(&env, id)
                .await
                .status
                .mlx_device_observation
                .unwrap();
            assert_eq!(report.devices.len(), report_count, "{scenario}");
            assert_eq!(report.observed_at, observed_at, "{scenario}");
            assert!(report.received_at.is_some(), "{scenario}");
        }
        if let Some((before, pending)) = &retained_history {
            env.run_machine_state_controller_iteration_until_state_condition(&id, 10, |m| {
                matches!(m.current_state(), ManagedHostState::BootConfiguring { .. })
            })
            .await;
            let during_boot = saved_baseline(&env, id).await;
            assert_eq!(during_boot.cards, before.cards, "{scenario}");
            assert_eq!(during_boot.writes, before.writes, "{scenario}");
            assert_eq!(
                during_boot.initial_preparation,
                Some(InitialNicFirmwareStage::Checked { cards: Vec::new() }),
                "{scenario}: a historical write must not become an ingestion obligation"
            );
            // Resume the final boot step rather than replaying vendor setup. The
            // attached DPU must report the current network configuration before
            // the real boot verification can complete this generation.
            host.network_configured(&env).await;
            let mut txn = env.db_txn().await;
            db::machine::update_state(
                &mut txn,
                &id,
                &ManagedHostState::BootConfiguring {
                    desired_version: pending.version,
                    desired_boot_interface: pending.value.clone(),
                    post_lock_verification_retry_count: 0,
                    boot_config_state: model::machine::ReadyBootConfigState::LockHost {
                        post_lock_action: None,
                        recovery: None,
                    },
                },
            )
            .await
            .unwrap();
            txn.commit().await.unwrap();
            env.redfish_sim.set_is_bios_setup(true);
            env.redfish_sim.set_is_boot_order_setup(true);
        }
        env.run_machine_state_controller_iteration_until_state_matches(
            &id,
            10,
            ManagedHostState::Ready,
        )
        .await;
        assert_eq!(
            machine(&env, id)
                .await
                .config
                .nic_firmware_profile_id
                .as_ref(),
            matches!(policy, Policy::Machine).then_some(&target.resolution.profile_id),
            "{scenario}",
        );
        assert!(
            db::machine::find_host_nic_firmware_operations(&env.pool)
                .await
                .unwrap()
                .is_empty(),
            "{scenario}",
        );
        let saved = db::nic_firmware::baseline::find(&env.pool, id)
            .await
            .unwrap();
        if let Some((mut before, pending)) = retained_history {
            before.initial_preparation = None;
            assert_eq!(
                saved,
                Some(before),
                "{scenario}: ingestion must preserve the unselected history without a readiness hold"
            );
            let boot = machine(&env, id)
                .await
                .status
                .boot_interface_status_observation
                .expect("boot verification must be persisted before Ready");
            assert_eq!(boot.config_version, pending.version, "{scenario}");
            assert!(!boot.assumed, "{scenario}");
            continue;
        }
        if devices.as_ref().is_none_or(Vec::is_empty) {
            assert!(saved.is_none(), "{scenario}");
        }
        let baseline = saved.unwrap_or_default();
        assert_eq!(baseline.initial_preparation, None, "{scenario}");
        assert!(baseline.writes.is_empty(), "{scenario}");
        assert_eq!(
            baseline.cards.len(),
            devices.as_ref().map_or(0, Vec::len),
            "{scenario}"
        );
        if let Some(verified) = baseline.cards.first() {
            assert_eq!(
                verified.firmware, target.resolution.entry.firmware,
                "{scenario}"
            );
        }
    }
}

/// A selection that was valid for the previous NIC must explain why replacement
/// hardware cannot use it, through the public host-state response as well as storage.
#[crate::sqlx_test]
async fn initial_preparation_exposes_incompatible_selection(pool: sqlx::PgPool) {
    let (env, [id]) = initial_nic_update_candidates::<1>(pool).await;
    let card = fixtures::target();
    let mut txn = env.db_txn().await;
    let before = machine(&env, id).await;
    db::nic_firmware::set_machine_config(
        txn.as_mut(),
        &id,
        Some(&card.resolution.profile_id),
        None,
        before.version,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    // The selection was saved directly with matching inventory. A complete later
    // collection identifies a different part, so silently skipping it is wrong.
    let replacement = pb::MlxDeviceInfo {
        part_number: "incompatible-replacement".into(),
        ..device(&card)
    };
    let devices = inventory_with_attached_dpu(&env, id, replacement).await;
    inventory(&env, id, devices).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let diagnosed = machine(&env, id).await;
    let ManagedHostState::HostInit {
        machine_state: MachineState::CheckingNicFirmware { preparation },
    } = &diagnosed.state.value
    else {
        panic!("incompatible selection must remain in NIC checking")
    };
    let diagnostic = preparation
        .diagnostic
        .clone()
        .expect("save the invalid selection reason");
    assert!(diagnostic.contains("does not support this part number/PSID"));
    // The next iteration waits on the saved diagnostic rather than admitting
    // firmware or continually rewriting the same state.
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let waiting = machine(&env, id).await;
    assert_eq!(waiting.state.value, diagnosed.state.value);
    assert_eq!(waiting.state.version, diagnosed.state.version);
    assert!(matches!(&waiting.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason == &diagnostic));
    let public = env
        .api
        .find_host_states_by_ids(Request::new(forge::HostStatesByIdsRequest {
            host_ids: vec![id.into()],
        }))
        .await
        .unwrap()
        .into_inner()
        .hosts
        .remove(0);
    assert_eq!(
        public.state_reason,
        waiting.controller_state_outcome.map(Into::into)
    );
    assert_eq!(public.state, waiting.state.value.to_string());
}

/// A blocked combined check can release its slot while preserving historical
/// writes. A new write in that window keeps its card due before allocation.
#[crate::sqlx_test]
async fn combined_check_releases_only_without_a_current_write(pool: sqlx::PgPool) {
    let (env, [historical, current]) = initial_nic_update_candidates::<2>(pool).await;
    let card = fixtures::target();
    let mut txn = env.db_txn().await;
    for id in [historical, current] {
        db::machine::mark_machine_ingestion_done_with_dpf(txn.as_mut(), &id.into())
            .await
            .unwrap();
        let before = machine(&env, id).await;
        db::nic_firmware::set_machine_config(
            txn.as_mut(),
            &id,
            Some(&card.resolution.profile_id),
            None,
            before.version,
        )
        .await
        .unwrap();
        db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
            baseline
                .cards
                .push(fixtures::verified_card("another-card", "ConnectX-7"));
            // Both hosts retain this older write from before their DPU maintenance.
            baseline.record_cx7_write();
            baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
            baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
                cards: Vec::new(),
                submitted: Vec::new(),
            });
            if id == current {
                // The same legacy writer now enrolls an obligation in this window.
                baseline.record_cx7_write();
            }
        })
        .await
        .unwrap();
    }
    txn.commit().await.unwrap();
    let writes = saved_baseline(&env, historical).await.writes;
    assert_eq!(writes.len(), 1);
    let owed = saved_baseline(&env, current).await;
    assert!(matches!(&owed.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying { cards, .. }) if cards.as_slice() == std::slice::from_ref(&writes[0].identity)));
    for id in [historical, current] {
        // Fresh post-DPU inventory identifies a replacement the profile cannot update.
        let replacement = pb::MlxDeviceInfo {
            part_number: "incompatible-replacement".into(),
            ..device(&card)
        };
        let devices = inventory_with_attached_dpu(&env, id, replacement).await;
        inventory(&env, id, devices).await;
    }
    env.run_machine_state_controller_iteration_without_requeue()
        .await;

    let pending = saved_baseline(&env, historical).await;
    assert_eq!(pending.writes, writes);
    assert!(pending.initial_preparation.is_none());
    assert!(matches!(pending.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { preparation, scout: None })
            if preparation.diagnostic.as_deref().is_some_and(|reason| reason.contains("does not support this part number/PSID"))));
    assert_eq!(
        machine(&env, historical).await.state.value,
        ManagedHostState::Ready
    );

    // The other host's new obligation is still visible after the same rejection.
    assert_eq!(saved_baseline(&env, current).await, owed);
    assert!(matches!(machine(&env, current).await.state.value,
        ManagedHostState::HostInit { machine_state: MachineState::CheckingNicFirmware { preparation } }
            if preparation.diagnostic.as_deref().is_some_and(|reason| reason.contains("does not support this part number/PSID"))));
}

/// Initial admission freezes a locked card's confirmed key version and MAC.
/// Disabling new updates must not replace either fact with the current site target.
#[crate::sqlx_test]
async fn initial_preparation_retains_locked_card_policy_after_disable(pool: sqlx::PgPool) {
    use db::credential_rotation::CredentialRotationType;

    let (env, [id, _]) = initial_nic_update_candidates::<2>(pool).await;
    let card = fixtures::target();
    let NicFirmwareCardSelector::Mac(mac_address) = &card.selector else {
        panic!("the fixture supplies the card's base MAC")
    };
    let mac_address = *mac_address;
    let mut txn = env.db_txn().await;
    db::credential_rotation::mark_device_rotating_to_version(
        txn.as_mut(),
        mac_address,
        CredentialRotationType::LockdownIkm,
        7,
    )
    .await
    .unwrap();
    assert!(matches!(
        db::credential_rotation::promote_rotating_to_current(
            txn.as_mut(),
            mac_address,
            CredentialRotationType::LockdownIkm,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    ));
    txn.commit().await.unwrap();
    // Recollect to replace the helper's unlocked preflight with actual locked
    // status for this collection. Admission must read the settled per-card key.
    let old = pb::MlxDeviceInfo {
        fw_version_current: "0.9.0".into(),
        fw_version_running: Some("0.9.0".into()),
        ..device(&card)
    };
    let devices = inventory_with_attached_dpu(&env, id, old).await;
    inventory(&env, id, devices).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    report_lockdown(&env, id, &card, status(&card, true)).await;
    let meter = TestMeter::default();
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    manager.run_single_iteration().await.unwrap();
    let admitted = operation(&env, id).await;
    assert_eq!(
        admitted.targets[0].original_lockdown,
        NicFirmwareLockdownPolicy::Locked {
            ikm_version: 7,
            mac_address
        }
    );
    assert_eq!(
        admitted.targets[0].selector,
        NicFirmwareCardSelector::Guid(device(&card).base_guid.unwrap())
    );

    // A later key rotation and rollout rollback must not rewrite the operation's
    // original policy. A fresh API context retrieves the same operation receipt.
    let mut txn = env.db_txn().await;
    db::credential_rotation::mark_device_rotating_to_version(
        txn.as_mut(),
        mac_address,
        CredentialRotationType::LockdownIkm,
        8,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let mut disabled = (*env.config).clone();
    disabled.firmware_global.nic_firmware_updates_enabled = false;
    disabled.firmware_global.nic_firmware_platforms.clear();
    let recovery = create_test_env_with_overrides(
        env.pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(disabled)),
            ..TestEnvOverrides::no_network_segments()
        },
    )
    .await;
    assert_eq!(operation(&recovery, id).await, admitted);
    assert!(matches!(command(action(&recovery, id).await),
        fac::mlx_device_action::Command::ObserveFirmwareUpdate(request)
            if request.operation_id == admitted.operation_id));
    assert_eq!(
        operation(&recovery, id).await.targets[0].original_lockdown,
        NicFirmwareLockdownPolicy::Locked {
            ikm_version: 7,
            mac_address
        }
    );
}

/// Force deletion preserves unresolved writes, including a GUID learned for a
/// MAC target. Once safe, retirement releases its idle slot even if external
/// cleanup fails, without removing the saved firmware approvals.
#[crate::sqlx_test]
async fn initial_preparation_force_delete_retains_writes_and_retries_cleanup(pool: sqlx::PgPool) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use carbide_machine_controller::dpf::MockDpfOperations;
    use model::machine::nic_firmware::initial::NicFirmwarePreparation;
    use model::machine::{
        FailureCause, FailureDetails, FailureSource, MachineMaintenanceOperation,
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let mut dpf = MockDpfOperations::new();
    let attempts = calls.clone();
    dpf.expect_force_delete_host()
        .times(14)
        .returning(move |_, _| {
            // Each host commits retirement before external cleanup fails once.
            if attempts.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
                Err(carbide_dpf::DpfError::InvalidState(
                    "injected cleanup failure".into(),
                ))
            } else {
                Ok(())
            }
        });
    dpf.expect_delete_host_bmc_credential_secrets()
        .times(7)
        .returning(|_, _| Ok(true));
    let mut config = get_config();
    config.ewethers_config = None;
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config).with_dpf_sdk(Arc::new(dpf)),
    )
    .await;
    let mut failed = fixtures::operation();
    failed.purpose = NicFirmwarePurpose::Baseline {
        continuation: NicFirmwareBaselineContinuation::InitialPreparation {
            skip_reboot_wait: true,
        },
    };
    failed.phase = NicFirmwarePhase::Failed {
        reason: "tool did not start".into(),
    };
    let card = failed.targets[0].clone();
    let reported = device(&card);
    let observed: carbide_libmlx_model::device::info::MlxDeviceInfo =
        reported.clone().try_into().unwrap();
    let identity = NicFirmwareCardSelector::Guid(reported.base_guid.unwrap());
    let requalifying = InitialNicFirmwareStage::Requalifying {
        cards: vec![card.selector.clone()],
        submitted: vec![card.selector.clone()],
    };
    let unsubmitted = Some(InitialNicFirmwareStage::Requalifying {
        cards: Vec::new(),
        submitted: Vec::new(),
    });
    for (scenario, state, stage, legacy_dpf) in [
        // A terminal NIC failure must explain retained writes; once reconciled,
        // it can be retired without waiting for the failed operation to retry.
        (
            "terminal firmware failure",
            Some(ManagedHostState::NicFirmwareUpdating {
                operation: failed.clone(),
            }),
            Some(requalifying),
            false,
        ),
        // Operator maintenance must not strand otherwise completed NIC checks.
        (
            "maintenance after firmware checks",
            Some(ManagedHostState::Maintenance {
                operation: MachineMaintenanceOperation::Reset { graceful: false },
                request: None,
            }),
            Some(InitialNicFirmwareStage::Checked {
                cards: vec![card.selector.clone()],
            }),
            false,
        ),
        // A later boot failure must still preserve an unresolved write. Its Failed
        // state is constructed below because it contains the newly created host ID.
        (
            "boot configuration failed after firmware checks",
            None,
            Some(InitialNicFirmwareStage::Checked {
                cards: vec![card.selector.clone()],
            }),
            false,
        ),
        // Unreserved Ready work has no initial stage to trigger retirement.
        (
            "pending idle preparation",
            Some(ManagedHostState::Ready),
            None,
            false,
        ),
        // An older DPF reservation can predate the first-write marker.
        (
            "legacy DPF claim before NIC admission",
            Some(ManagedHostState::Ready),
            unsubmitted.clone(),
            true,
        ),
        // A classic claim needs its own marker to retire despite an earlier write.
        (
            "classic claim before NIC admission",
            Some(ManagedHostState::Ready),
            unsubmitted,
            false,
        ),
        // A read-only check can find no host NICs and return from boot configuration
        // with an empty Checked stage while a prior operation's write remains.
        (
            "classic claim after an empty boot check",
            Some(ManagedHostState::HostInit {
                machine_state: MachineState::Discovered {
                    skip_reboot_wait: true,
                },
            }),
            Some(InitialNicFirmwareStage::Checked { cards: Vec::new() }),
            false,
        ),
    ] {
        let host = create_managed_host(&env).await;
        let id = *host.id;
        let state = state.unwrap_or_else(|| ManagedHostState::Failed {
            details: FailureDetails {
                cause: FailureCause::BiosSetupFailed {
                    err: "boot configuration failed after firmware verification".into(),
                },
                failed_at: Utc::now(),
                source: FailureSource::StateMachine,
            },
            machine_id: id.into(),
            retry_count: 0,
        });
        let unresolved = matches!(
            state,
            ManagedHostState::Failed { .. } | ManagedHostState::NicFirmwareUpdating { .. }
        );
        let combined_claim = matches!(
            state,
            ManagedHostState::Ready | ManagedHostState::HostInit { .. }
        ) && stage.is_some();
        // Keep the maintenance case initial-only: retirement must not require
        // an idle reservation to clear an already-completed NIC check.
        let idle_update = match state {
            ManagedHostState::Ready if !combined_claim => Some(NicFirmwareIdleUpdate::Pending {
                preparation: NicFirmwarePreparation {
                    requested_at: Utc::now(),
                    retry_inventory_after: None,
                    preflight_inventory_received_at: None,
                    diagnostic: None,
                    targets: vec![],
                    observed_dispatch: None,
                },
                scout: None,
            }),
            ManagedHostState::Maintenance { .. } => None,
            _ => Some(NicFirmwareIdleUpdate::Started),
        };
        let approved = model::machine::nic_firmware::baseline::VerifiedNicFirmware::from_inventory(
            &card,
            identity.clone(),
            &observed,
            Utc::now(),
            Utc::now(),
        );
        let mut txn = env.db_txn().await;
        if legacy_dpf {
            db::machine::mark_machine_ingestion_done_with_dpf(txn.as_mut(), &id.into())
                .await
                .unwrap();
        }
        db::machine::update_state(&mut txn, &id, &state)
            .await
            .unwrap();
        db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
            if combined_claim {
                baseline.record_submission(
                    "earlier-operation",
                    &NicFirmwareCardSelector::Guid("0011223344556677".into()),
                    &card.resolution.entry.firmware,
                    &[],
                );
            }
            baseline.initial_preparation = stage.clone();
            baseline.idle_update = idle_update;
            baseline.cards.push(approved.clone());
            if unresolved {
                baseline.record_submission(
                    &failed.operation_id,
                    &card.selector,
                    &card.resolution.entry.firmware,
                    std::slice::from_ref(&observed),
                );
            }
        })
        .await
        .unwrap();
        txn.commit().await.unwrap();
        let request = || {
            Request::new(forge::AdminForceDeleteMachineRequest {
                host_query: id.to_string(),
                ..Default::default()
            })
        };
        if combined_claim && !legacy_dpf {
            // On a classic host an empty stage alone cannot retire an older write.
            // Only the matching first-write marker makes this an unsubmitted DPU claim.
            assert!(!machine(&env, id).await.config.dpf.used_for_ingestion);
            let error = env
                .api
                .admin_force_delete_machine(request())
                .await
                .unwrap_err();
            assert_eq!(error.code(), Code::FailedPrecondition);
            assert!(error.message().contains("unresolved firmware writes: 1"));
            let mut txn = env.db_txn().await;
            db::nic_firmware::initial::reserve_after_dpu(&mut txn, id)
                .await
                .unwrap();
            if matches!(stage, Some(InitialNicFirmwareStage::Checked { .. })) {
                // Boot configuration saved its read-only result while retaining this reservation.
                db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
                    baseline.initial_preparation = stage;
                })
                .await
                .unwrap();
            }
            txn.commit().await.unwrap();
        }
        if unresolved {
            let before = saved_baseline(&env, id).await;
            assert_eq!(before.writes.len(), 1, "{scenario}");
            assert_eq!(before.writes[0].identity, identity, "{scenario}");
            assert_ne!(before.writes[0].identity, card.selector, "{scenario}");
            let error = env
                .api
                .admin_force_delete_machine(request())
                .await
                .unwrap_err();
            assert_eq!(error.code(), Code::FailedPrecondition, "{scenario}");
            assert!(
                error
                    .message()
                    .contains("operator reconciliation is required")
                    && error.message().contains("unresolved firmware writes: 1"),
                "{scenario}: {error}"
            );
            assert_eq!(saved_baseline(&env, id).await, before, "{scenario}");
            assert_eq!(machine(&env, id).await.state.value, state, "{scenario}");
            let mut txn = env.db_txn().await;
            db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
                baseline.confirm_no_write(&failed.operation_id, &card.selector);
            })
            .await
            .unwrap();
            txn.commit().await.unwrap();
        }
        if matches!(state, ManagedHostState::NicFirmwareUpdating { .. }) {
            // These independent obligations can outlive the write marker. Each
            // must block deletion by itself, without relying on another guard.
            let mut txn = env.db_txn().await;
            db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
                baseline.restoring = Some(model::machine::nic_firmware::baseline::NicFirmwareVerification {
                    operation_id: failed.operation_id.clone(),
                    cards: vec![model::machine::nic_firmware::baseline::VerifiedNicFirmware::from_inventory(
                        &card, identity.clone(), &observed, Utc::now(), Utc::now(),
                    )],
                    ambiguous_macs: Vec::new(),
                });
            }).await.unwrap();
            txn.commit().await.unwrap();
            let restoring = saved_baseline(&env, id).await;
            assert!(restoring.writes.is_empty());
            assert!(machine(&env, id).await.status.hardware_dispatch.is_none());
            let error = env
                .api
                .admin_force_delete_machine(request())
                .await
                .unwrap_err();
            assert_eq!(error.code(), Code::FailedPrecondition);
            assert!(
                error
                    .message()
                    .contains("lockdown restoration pending: true")
            );
            assert_eq!(saved_baseline(&env, id).await, restoring);
            assert_eq!(machine(&env, id).await.state.value, state);

            // Model a previously accepted hardware command surviving a failed
            // workflow; no new production reservation is allowed in this state.
            let dispatch = model::hardware_dispatch::HardwareDispatch {
                token: uuid::Uuid::new_v4(),
                owner: model::hardware_dispatch::HardwareDispatchOwner::MlxAdmin {
                    machine_id: id.into(),
                    command: model::hardware_dispatch::MlxAdminCommand::ConfigSet,
                },
                started_at: Utc::now(),
                settled_at: None,
            };
            let mut txn = env.db_txn().await;
            db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
                baseline.restoring = None;
            })
            .await
            .unwrap();
            sqlx::query("UPDATE machines SET hardware_dispatch=$2 WHERE id=$1")
                .bind(id)
                .bind(sqlx::types::Json(&dispatch))
                .execute(txn.as_mut())
                .await
                .unwrap();
            txn.commit().await.unwrap();
            let pending = saved_baseline(&env, id).await;
            assert!(pending.writes.is_empty());
            assert!(pending.restoring.is_none());
            let error = env
                .api
                .admin_force_delete_machine(request())
                .await
                .unwrap_err();
            assert_eq!(error.code(), Code::FailedPrecondition);
            assert!(error.message().contains("hardware command pending: true"));
            assert_eq!(saved_baseline(&env, id).await, pending);
            let refused = machine(&env, id).await;
            assert_eq!(refused.state.value, state);
            assert_eq!(refused.status.hardware_dispatch, Some(dispatch.clone()));
            let mut txn = env.db_txn().await;
            assert!(
                db::hardware_dispatch::settle(&mut txn, id, dispatch.token, &dispatch.owner)
                    .await
                    .unwrap()
            );
            txn.commit().await.unwrap();
        }
        let previous_writes = saved_baseline(&env, id).await.writes;
        assert_eq!(
            previous_writes.len(),
            usize::from(combined_claim),
            "{scenario}"
        );
        let error = env
            .api
            .admin_force_delete_machine(request())
            .await
            .unwrap_err();
        assert!(
            error.message().contains("injected cleanup failure"),
            "{scenario}: {error}"
        );
        assert_eq!(
            machine(&env, id).await.state.value,
            ManagedHostState::ForceDeletion,
            "{scenario}"
        );
        let retired = saved_baseline(&env, id).await;
        assert_eq!(retired.initial_preparation, None, "{scenario}");
        assert_eq!(retired.idle_update, None, "{scenario}");
        assert_eq!(retired.cards, vec![approved.clone()], "{scenario}");
        assert_eq!(retired.writes, previous_writes, "{scenario}");
        assert!(
            !db::nic_firmware::idle::in_progress(&env.pool)
                .await
                .unwrap()
                .contains(&id),
            "{scenario}: terminal cleanup must not retain an update slot"
        );
        assert!(
            env.api
                .admin_force_delete_machine(request())
                .await
                .unwrap()
                .into_inner()
                .all_done,
            "{scenario}: committed retirement must remain retryable"
        );
        assert!(
            db::machine::find_one(&env.pool, &id, Default::default())
                .await
                .unwrap()
                .is_none(),
            "{scenario}"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 14);
}

/// Finish the initial check before these tests install a NIC policy. The
/// ordinary Ready fixture expects Discovered to finish in one iteration.
pub(super) async fn create_ready_host_with_initial_nic_checks(env: &TestEnv) -> TestManagedHost {
    let host = create_managed_host_with_config(
        env,
        ManagedHostConfig {
            expected_state: ManagedHostState::HostInit {
                machine_state: MachineState::Discovered {
                    skip_reboot_wait: false,
                },
            },
            ..env.managed_host_config()
        },
    )
    .await;
    host.host().reboot_completed().await;
    env.run_machine_state_controller_iteration_until_state_matches(
        &host.id,
        5,
        ManagedHostState::Ready,
    )
    .await;
    host
}

/// The fixture has a managed DPU. Include its real attachment MAC on another
/// PCI slot so the selected NIC's reset scope can be checked independently.
pub(super) async fn inventory_with_attached_dpu(
    env: &TestEnv,
    id: HostMachineId,
    card: pb::MlxDeviceInfo,
) -> Vec<pb::MlxDeviceInfo> {
    let host = machine(env, id).await;
    let dpu = pb::MlxDeviceInfo {
        pci_name: "0000:fe:00.0".into(),
        base_mac: host
            .status
            .interfaces
            .iter()
            .find(|interface| interface.attached_dpu_machine_id.is_some())
            .expect("managed-host fixture has an attached DPU")
            .mac_address
            .to_string(),
        base_guid: None,
        device_type: "BlueField".into(),
        ..card.clone()
    };
    vec![card, dpu]
}

/// A successful generic reboot retry makes the earlier NIC collection stale,
/// even when that collection already matches the selected firmware.
#[crate::sqlx_test]
async fn initial_preparation_rechecks_inventory_after_existing_reboot_retry(pool: sqlx::PgPool) {
    let mut config = get_config();
    config.ewethers_config = None;
    config.firmware_global.nic_firmware_updates_enabled = true;
    config.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::Direct;
    let mut env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let committed = create_ready_host_with_initial_nic_checks(&env).await;
    let replaced = create_ready_host_with_initial_nic_checks(&env).await;
    let attached_dpu = create_ready_host_with_initial_nic_checks(&env).await;
    let reserved = create_ready_host_with_initial_nic_checks(&env).await;
    let deselected = create_ready_host_with_initial_nic_checks(&env).await;
    let card = fixtures::target();
    let mut txn = env.db_txn().await;
    db::nic_firmware::create(
        &mut txn,
        &card.resolution.profile_id,
        &model::nic_firmware::NicFirmwareProfileConfig {
            entries: vec![card.resolution.entry.clone()],
        },
    )
    .await
    .unwrap();
    let selection = db::nic_firmware::set_site_selection(
        &mut txn,
        &model::nic_firmware::NicFirmwareHardware {
            part_number: card.resolution.entry.firmware.part_number.clone(),
            psid: card.resolution.entry.firmware.psid.clone(),
        },
        &card.resolution.profile_id,
        None,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    // Host retries have a direct transition; attached DPU retries continue into
    // the NIC checker. Both must preserve fresh inventory across their queued writes.
    let reserved_id = *reserved.id;
    let deselected_id = *deselected.id;
    for (scenario, host, replace_state, reboot_dpu) in [
        ("committed host retry", committed, false, false),
        // A competing state writer must not erase the post-send freshness requirement.
        ("state replaced after host send", replaced, true, false),
        ("attached DPU retry", attached_dpu, false, true),
        // A site can disable new writes while an unsubmitted combined window
        // still owes fresh inventory after its attached DPU retries a reboot.
        ("disabled combined DPU retry", reserved, false, true),
        // Removing the last selection during DPF maintenance leaves an empty
        // plan that could release the host in the same iteration as a reboot.
        ("deselected combined DPU retry", deselected, false, true),
    ] {
        let id = *host.id;
        let combined = id == reserved_id || id == deselected_id;
        if combined {
            let mut config = (*env.config).clone();
            config.firmware_global.nic_firmware_updates_enabled = id == deselected_id;
            env = env.restart_with_config(config).await;
        }
        let rebooting_id: MachineId = if reboot_dpu {
            host.dpu().id.into()
        } else {
            host.host().id.into()
        };
        let rebooting_bmc = db::machine::find_one(&env.pool, &rebooting_id, Default::default())
            .await
            .unwrap()
            .unwrap()
            .status
            .bmc_info
            .ip
            .unwrap()
            .to_string();
        let reported = inventory_with_attached_dpu(&env, id, device(&card)).await;
        let observed_at = inventory(&env, id, reported.clone()).await;
        let before = machine(&env, id).await;
        let received_at = before
            .status
            .mlx_device_observation
            .as_ref()
            .unwrap()
            .received_at
            .unwrap();
        let requested_at = observed_at - chrono::Duration::minutes(2);
        let preparation = model::machine::nic_firmware::initial::NicFirmwarePreparation {
            requested_at,
            retry_inventory_after: Some(requested_at),
            preflight_inventory_received_at: Some(received_at),
            diagnostic: None,
            targets: vec![
                model::machine::nic_firmware::initial::NicFirmwarePreparationTarget {
                    selector: card.selector.clone(),
                    pci_name: card.pci_name.clone(),
                    resolution: card.resolution.clone(),
                    lockdown: Some(NicFirmwareLockdownStatus::Unlocked),
                },
            ],
            observed_dispatch: Some(uuid::Uuid::new_v4()),
        };
        assert!(
            preparation.current_inventory(&before.status).is_some(),
            "the original collection must be usable before the retry"
        );
        let retry = MachineLastRebootRequested {
            time: observed_at - chrono::Duration::minutes(1),
            mode: MachineLastRebootRequestedMode::Reboot,
            restart_verified: Some(false),
            verification_attempts: Some(2),
        };
        let mut txn = env.db_txn().await;
        db::machine::update_state(
            &mut txn,
            &id,
            &ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware { preparation },
            },
        )
        .await
        .unwrap();
        let detached_interface = if id == deselected_id {
            db::nic_firmware::clear_site_selection(
                txn.as_mut(),
                &selection.hardware,
                selection.version,
            )
            .await
            .unwrap();
            // The controller snapshots this host before discovery restores the data link.
            Some(
                sqlx::query_scalar(
                    "UPDATE machine_interfaces SET attached_dpu_machine_id = NULL
                 WHERE machine_id = $1 AND attached_dpu_machine_id = $2
                   AND interface_type != 'Bmc' RETURNING id",
                )
                .bind(id)
                .bind(rebooting_id)
                .fetch_one(txn.as_mut())
                .await
                .unwrap(),
            )
        } else {
            None
        };
        if combined {
            db::machine::mark_machine_ingestion_done_with_dpf(txn.as_mut(), &id.into())
                .await
                .unwrap();
        }
        db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
            baseline.initial_preparation = Some(if combined {
                baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
                InitialNicFirmwareStage::Requalifying {
                    cards: Vec::new(),
                    submitted: Vec::new(),
                }
            } else {
                InitialNicFirmwareStage::Discovery
            });
        })
        .await
        .unwrap();
        db::machine::record_reboot_request(&rebooting_id, txn.as_mut(), &retry)
            .await
            .unwrap();
        txn.commit().await.unwrap();

        // A successful empty log read reaches the existing retry. The simulator's
        // default unsupported response would skip the send and miss this boundary.
        env.redfish_sim.set_bmc_event_log(Vec::new());
        let effects = env.redfish_sim.timepoint();
        let before_retry = db::machine::database_now(&env.pool).await.unwrap();
        let state_before_retry = machine(&env, id).await;
        // The processor must wait for History before its queued reboot write locks
        // Machine. Otherwise a normal History -> Machine writer can deadlock it.
        let mut history = env.db_txn().await;
        db::machine::lock_machine_state_history(history.as_mut(), &id.into())
            .await
            .unwrap();
        let history_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(history.as_mut())
            .await
            .unwrap();
        let iteration = env.run_machine_state_controller_iteration_without_requeue();
        tokio::pin!(iteration);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                () = &mut iteration => panic!("the reboot transition must wait for history"),
                _ = wait_for_blocked_query(&env.pool, history_pid, "machine_state_history") => {},
            }
            assert!(
                db::machine::try_lock_by_id_for_update(history.as_mut(), &id.into())
                    .await
                    .unwrap(),
                "the processor must not hold Machine while waiting for History"
            );
            if replace_state {
                // This writer owns History and Machine after the reset was sent.
                // Its new version makes the original handler discard queued writes.
                db::machine::update_state(&mut history, &id, &state_before_retry.state.value)
                    .await
                    .unwrap();
                history.commit().await.unwrap();
            } else if let Some(interface) = detached_interface {
                // Publish discovery's association after the snapshot but before the NIC check locks it.
                db::machine_interface::associate_interface_with_dpu_machine(
                    &interface,
                    &rebooting_id,
                    history.as_mut(),
                )
                .await
                .unwrap();
                history.commit().await.unwrap();
            } else {
                history.rollback().await.unwrap();
            }
            (&mut iteration).await;
        })
        .await
        .expect("history release must let the reboot transition commit");
        if detached_interface.is_some() {
            let held = machine(&env, id).await;
            let ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware { preparation },
            } = held.current_state()
            else {
                panic!(
                    "the restored DPU link must prevent an empty NIC plan from releasing the host"
                )
            };
            assert_eq!(preparation.retry_inventory_after, Some(requested_at));
            assert_eq!(
                preparation.diagnostic.as_deref(),
                Some("waiting for restart verification before releasing DPU maintenance")
            );
            assert!(saved_baseline(&env, id).await.is_unsubmitted_idle_check());
            // The verifier now sees the DPU and can issue its pending retry.
            env.run_machine_state_controller_iteration_without_requeue()
                .await;
        }
        if replace_state {
            let lost = machine(&env, id).await;
            assert_eq!(
                lost.state.version.version_nr(),
                state_before_retry.state.version.version_nr() + 1
            );
            assert_eq!(lost.state.value, state_before_retry.state.value);
            assert_eq!(lost.status.last_reboot_requested, Some(retry));
            assert_eq!(
                env.redfish_sim
                    .actions_since(&effects)
                    .all_hosts()
                    .iter()
                    .filter(|action| matches!(
                        action,
                        RedfishSimAction::Power(SystemPowerControl::ForceRestart)
                    ))
                    .count(),
                1,
                "the state conflict must happen after the physical reset"
            );

            // The next pass finds the accepted reset in ordinary BMC logs. It
            // must commit fresh-inventory requirements with that verification.
            env.redfish_sim.set_bmc_event_log(vec![
                serde_json::from_value(serde_json::json!({
                    "@odata.id": "/redfish/v1/Systems/System/LogServices/EventLog/Entries/retry",
                    "@odata.type": "#LogEntry.v1_15_0.LogEntry",
                    "Created": Utc::now().to_rfc3339(), "EntryType": "Event", "Id": "retry",
                    "Message": "Server reset.", "Name": "Reset", "Severity": "OK"
                }))
                .unwrap(),
            ]);
            env.run_machine_state_controller_iteration_without_requeue()
                .await;
        }
        let retried = machine(&env, id).await;
        let ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } = retried.current_state()
        else {
            panic!("the retry must keep initial NIC verification pending")
        };
        let cutoff = preparation.retry_inventory_after.unwrap();
        assert!(cutoff >= before_retry);
        assert!(cutoff > observed_at);
        assert!(preparation.current_inventory(&retried.status).is_none());
        assert!(preparation.targets.is_empty());
        assert_eq!(preparation.preflight_inventory_received_at, None);
        assert_eq!(preparation.observed_dispatch, None);
        assert_eq!(
            db::machine::find_one(&env.pool, &rebooting_id, Default::default())
                .await
                .unwrap()
                .unwrap()
                .status
                .last_reboot_requested,
            Some(MachineLastRebootRequested {
                restart_verified: replace_state.then_some(true),
                verification_attempts: Some(0),
                ..retry
            }),
            "{scenario}: the same transition must retain generic reboot bookkeeping"
        );
        assert_eq!(
            env.redfish_sim
                .actions_since(&effects)
                .all_hosts()
                .iter()
                .filter(|action| matches!(
                    action,
                    RedfishSimAction::Power(SystemPowerControl::ForceRestart)
                ))
                .count(),
            1,
            "{scenario}: the generic verifier must issue exactly one restart"
        );
        assert_eq!(
            env.redfish_sim
                .actions_since(&effects)
                .for_host(&rebooting_bmc)
                .iter()
                .filter(|action| matches!(
                    action,
                    RedfishSimAction::Power(SystemPowerControl::ForceRestart)
                ))
                .count(),
            1,
            "{scenario}: the reset must address the machine whose verification was pending"
        );
        let baseline = saved_baseline(&env, id).await;
        assert!(baseline.cards.is_empty());
        if combined {
            assert!(baseline.is_unsubmitted_idle_check(), "{scenario}");
        }
        if id == reserved_id {
            assert_eq!(
                preparation.diagnostic.as_deref(),
                Some("waiting for restart verification before releasing DPU maintenance")
            );
            // An enabled controller sees the settled DPU before Scout replaces the stale report.
            let mut config = (*env.config).clone();
            config.firmware_global.nic_firmware_updates_enabled = true;
            let enabled = env.restart_with_config(config).await;
            enabled
                .run_machine_state_controller_iteration_without_requeue()
                .await;
            let status = super::idle_lifecycle::update_status(&enabled, id).await;
            assert_eq!(
                status.diagnostic.as_deref(),
                Some("waiting for NIC inventory")
            );
        }

        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        let waiting = machine(&env, id).await;
        if id == deselected_id {
            // Verification settled with no applicable policy. No new Scout
            // report or firmware write is needed to release the reservation.
            assert_eq!(waiting.state.value, ManagedHostState::Ready);
            let released = saved_baseline(&env, id).await;
            assert!(released.initial_preparation.is_none() && released.idle_update.is_none());
            assert!(released.cards.is_empty());
            continue;
        }
        // A selected card or disabled window still requires post-retry inventory.
        let ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } = waiting.current_state()
        else {
            panic!("the collection from before the retry must not permit Ready")
        };
        assert_eq!(preparation.retry_inventory_after, Some(cutoff));
        if id == reserved_id {
            assert!(saved_baseline(&env, id).await.is_unsubmitted_idle_check());
        }
        let fresh_at = inventory(&env, id, reported).await;
        assert!(fresh_at > cutoff);
        env.run_machine_state_controller_iteration_until_state_matches(
            &id,
            5,
            ManagedHostState::Ready,
        )
        .await;
        let baseline = saved_baseline(&env, id).await;
        assert_eq!(baseline.initial_preparation, None);
        if id == reserved_id {
            assert!(baseline.idle_update.is_none() && baseline.cards.is_empty());
        } else {
            assert_eq!(baseline.cards.len(), 1);
            assert_eq!(baseline.cards[0].firmware, card.resolution.entry.firmware);
            assert_eq!(baseline.cards[0].observed_at, fresh_at);
        }
        assert_eq!(
            env.redfish_sim
                .actions_since(&effects)
                .all_hosts()
                .iter()
                .filter(|action| matches!(
                    action,
                    RedfishSimAction::Power(SystemPowerControl::ForceRestart)
                ))
                .count(),
            1,
            "fresh inventory must finish verification without another restart"
        );
    }
}

/// Maintenance can finish while initial NIC qualification is still saved.
/// Even with new updates disabled, Ready must wait for those cards again.
#[crate::sqlx_test]
async fn initial_preparation_survives_maintenance_completion(pool: sqlx::PgPool) {
    let env = environment(pool).await;
    let host = create_managed_host(&env).await;
    let id = *host.id;
    let card = fixtures::target();
    let reported = device(&card);
    let devices = inventory_with_attached_dpu(&env, id, reported.clone()).await;
    let observed_at = inventory(&env, id, devices.clone()).await;
    let report = machine(&env, id)
        .await
        .status
        .mlx_device_observation
        .unwrap();
    let identity = NicFirmwareCardSelector::Guid(reported.base_guid.clone().unwrap());
    let approval = model::machine::nic_firmware::baseline::VerifiedNicFirmware::from_inventory(
        &card,
        identity.clone(),
        &reported.clone().try_into().unwrap(),
        observed_at,
        report.received_at.unwrap(),
    );
    let stage = InitialNicFirmwareStage::Requalifying {
        cards: vec![identity],
        submitted: Vec::new(),
    };
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        baseline.cards = vec![approval.clone()];
        baseline.initial_preparation = Some(stage.clone());
    })
    .await
    .unwrap();
    db::machine::set_machine_maintenance_requested(
        txn.as_mut(),
        id,
        "initial NIC preparation test",
        model::machine::MachineMaintenanceOperation::PowerOn,
    )
    .await
    .unwrap();
    let request = db::machine::find_one(&mut *txn, &id, Default::default())
        .await
        .unwrap()
        .unwrap()
        .machine_maintenance_requested;
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::Maintenance {
            operation: model::machine::MachineMaintenanceOperation::PowerOn,
            request,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let resumed = machine(&env, id).await;
    let ManagedHostState::HostInit {
        machine_state: MachineState::CheckingNicFirmware { preparation },
    } = resumed.current_state()
    else {
        panic!("maintenance completion must resume the saved NIC check")
    };
    assert!(preparation.current_inventory(&resumed.status).is_none());
    assert!(resumed.machine_maintenance_requested.is_none());
    assert_eq!(
        saved_baseline(&env, id).await.initial_preparation,
        Some(stage.clone())
    );

    // A fresh report with the wrong version proves we still check the saved
    // card approval, rather than treating any maintenance completion as Ready.
    let mut wrong = devices.clone();
    wrong[0].fw_version_current = "0.0.1".into();
    wrong[0].fw_version_running = Some("0.0.1".into());
    let wrong_at = inventory(&env, id, wrong).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let waiting = machine(&env, id).await;
    let ManagedHostState::HostInit {
        machine_state: MachineState::CheckingNicFirmware { preparation },
    } = waiting.current_state()
    else {
        panic!("a mismatching version must keep initial qualification pending")
    };
    assert_eq!(preparation.retry_inventory_after, Some(wrong_at));
    assert_eq!(
        preparation.diagnostic.as_deref(),
        Some("waiting for verification of previously updated NICs")
    );
    assert_eq!(
        saved_baseline(&env, id).await.initial_preparation,
        Some(stage)
    );

    let observed_at = inventory(&env, id, devices).await;
    let received_at = machine(&env, id)
        .await
        .status
        .mlx_device_observation
        .unwrap()
        .received_at
        .unwrap();
    env.run_machine_state_controller_iteration_until_state_matches(&id, 5, ManagedHostState::Ready)
        .await;
    let baseline = saved_baseline(&env, id).await;
    assert_eq!(baseline.initial_preparation, None);
    assert_eq!(
        baseline.cards,
        vec![
            model::machine::nic_firmware::baseline::VerifiedNicFirmware {
                observed_at,
                received_at,
                ..approval
            }
        ]
    );
}

/// A GUID learned after the flash replaces its MAC-only readiness obligation.
/// Later GUID-only inventory must still complete the saved check after boot setup.
/// Reaching the intermediate Checked stage must keep the idle slot occupied.
#[crate::sqlx_test]
async fn initial_preparation_keeps_one_obligation_when_guid_appears(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::machine::nic_firmware::baseline::VerifiedNicFirmware;
    use model::machine::nic_firmware::initial::NicFirmwarePreparation;
    use model::machine_boot_interface::BootInterfaceSelectionAuthority;

    use crate::test_support::network_segment::{
        FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY, FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY,
        create_host_inband_network_segment,
    };

    let mut config = get_config();
    config.ewethers_config = None;
    config.firmware_global.nic_firmware_updates_enabled = true;
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides {
            site_prefixes: Some(
                [
                    *FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY,
                    *FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY,
                ]
                .map(|prefix| ipnetwork::IpNetwork::new(prefix.network(), prefix.prefix()).unwrap())
                .to_vec(),
            ),
            ..TestEnvOverrides::with_config(config)
        },
    )
    .await;
    create_host_inband_network_segment(&env.api, None).await;
    let host = create_managed_host_with_config(
        &env,
        ManagedHostConfig {
            dpus: Vec::new(),
            expected_state: ManagedHostState::HostInit {
                machine_state: MachineState::Discovered {
                    skip_reboot_wait: false,
                },
            },
            ..env.managed_host_config()
        },
    )
    .await;
    let id = *host.id;
    host.host().reboot_completed().await;
    env.run_machine_state_controller_iteration_until_state_matches(&id, 5, ManagedHostState::Ready)
        .await;
    assert!(
        machine(&env, id)
            .await
            .associated_dpu_machine_ids()
            .is_empty()
    );

    let card = fixtures::target();
    let firmware = &card.resolution.entry.firmware;
    let reported = device(&card);
    let guid = NicFirmwareCardSelector::Guid(reported.base_guid.clone().unwrap());
    let mac_only = pb::MlxDeviceInfo {
        base_guid: None,
        ..reported.clone()
    };
    let old_approval = VerifiedNicFirmware::from_inventory(
        &card,
        card.selector.clone(),
        &mac_only.try_into()?,
        Utc::now(),
        Utc::now(),
    );
    let mut txn = env.db_txn().await;
    db::nic_firmware::create(
        &mut txn,
        &card.resolution.profile_id,
        &model::nic_firmware::NicFirmwareProfileConfig {
            entries: vec![card.resolution.entry.clone()],
        },
    )
    .await?;
    let selection = db::nic_firmware::set_site_selection(
        &mut txn,
        &model::nic_firmware::NicFirmwareHardware {
            part_number: firmware.part_number.clone(),
            psid: firmware.psid.clone(),
        },
        &card.resolution.profile_id,
        None,
    )
    .await?;
    txn.commit().await?;
    let mut disabled = (*env.config).clone();
    disabled.firmware_global.nic_firmware_updates_enabled = false;
    let recovery = create_test_env_with_overrides(
        env.pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(disabled)),
            ..TestEnvOverrides::no_network_segments()
        },
    )
    .await;
    for (scenario, env, clear_selection) in [
        // Selected current cards supply their verified identities during assessment.
        ("updates enabled", &env, false),
        // A fresh context must retain new identity evidence without enabling a flash.
        ("updates disabled", &recovery, false),
        // Removing policy does not discard evidence for previously qualified cards.
        ("selection removed", &env, true),
    ] {
        let mut reported = reported.clone();
        let mut txn = env.db_txn().await;
        if clear_selection {
            db::nic_firmware::clear_site_selection(
                txn.as_mut(),
                &model::nic_firmware::NicFirmwareHardware {
                    part_number: firmware.part_number.clone(),
                    psid: firmware.psid.clone(),
                },
                selection.version,
            )
            .await?;
        }
        db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
            baseline.cards = vec![old_approval.clone()];
            // An idle update owns its slot until the final boot and NIC checks finish.
            baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
            baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
                cards: vec![card.selector.clone()],
                submitted: vec![card.selector.clone()],
            });
        })
        .await?;
        let desired = db::machine_desired_boot_interface::get(&mut txn, &id)
            .await?
            .expect("ingestion selects the host boot interface");
        let pending_boot = db::machine_desired_boot_interface::force_reconcile(
            txn.as_mut(),
            &id,
            &desired.value,
            BootInterfaceSelectionAuthority::Existing,
        )
        .await?
        .desired;
        db::machine::update_state(
            &mut txn,
            &id,
            &ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware {
                    preparation: NicFirmwarePreparation {
                        requested_at: Utc::now(),
                        targets: Vec::new(),
                        observed_dispatch: None,
                        diagnostic: None,
                        retry_inventory_after: None,
                        preflight_inventory_received_at: None,
                    },
                },
            },
        )
        .await?;
        txn.commit().await?;

        inventory(env, id, vec![reported.clone()]).await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        assert!(matches!(
            machine(env, id).await.state.value,
            ManagedHostState::BootConfiguring { .. }
        ));
        let checked = saved_baseline(env, id).await;
        // Boot configuration still owns the host, so qualifying the card by GUID
        // cannot make its slot available to the next idle candidate yet.
        assert_eq!(checked.idle_update, Some(NicFirmwareIdleUpdate::Started));
        assert!(
            db::nic_firmware::idle::in_progress(&env.pool)
                .await?
                .contains(&id)
        );
        assert_eq!(
            checked.initial_preparation,
            Some(InitialNicFirmwareStage::Checked {
                cards: vec![guid.clone()],
            }),
            "{scenario}: one observed card must leave one verification obligation"
        );

        // Resume the final boot step against the simulator's already-correct
        // configuration. The actual Ready handoff must commit boot verification
        // and preserve the NIC obligation before requesting fresh discovery.
        let mut txn = env.db_txn().await;
        db::machine::update_state(
            &mut txn,
            &id,
            &ManagedHostState::BootConfiguring {
                desired_version: pending_boot.version,
                desired_boot_interface: pending_boot.value,
                post_lock_verification_retry_count: 0,
                boot_config_state: model::machine::ReadyBootConfigState::LockHost {
                    post_lock_action: None,
                    recovery: None,
                },
            },
        )
        .await?;
        txn.commit().await?;
        env.redfish_sim.set_is_bios_setup(true);
        env.redfish_sim.set_is_boot_order_setup(true);
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        // The existing boot flow first persists its recovery context. Only the
        // following iteration can perform and commit the final verification.
        assert!(
            matches!(
                machine(env, id).await.state.value,
                ManagedHostState::BootConfiguring {
                    boot_config_state: model::machine::ReadyBootConfigState::LockHost {
                        recovery: Some(model::machine::ReadyBootLockdownRecovery {
                            full_policy_required: false,
                            ..
                        }),
                        ..
                    },
                    ..
                }
            ),
            "{scenario}: save boot recovery before completing"
        );
        assert_eq!(saved_baseline(env, id).await, checked, "{scenario}");
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        assert_eq!(
            machine(env, id).await.state.value,
            ManagedHostState::HostInit {
                machine_state: MachineState::Discovered {
                    skip_reboot_wait: true
                },
            },
            "{scenario}: the real boot completion must re-enter discovery"
        );
        assert_eq!(saved_baseline(env, id).await, checked, "{scenario}");
        let verified_boot = machine(env, id)
            .await
            .status
            .boot_interface_status_observation
            .expect("the final boot step must commit its verification");
        assert_eq!(
            verified_boot.config_version, pending_boot.version,
            "{scenario}"
        );
        assert!(
            !verified_boot.assumed,
            "{scenario}: require observed boot verification"
        );
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        assert!(matches!(
            machine(env, id).await.state.value,
            ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware { .. },
            }
        ));
        reported.base_mac.clear();
        inventory(env, id, vec![reported]).await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        assert_eq!(
            machine(env, id).await.state.value,
            ManagedHostState::Ready,
            "{scenario}"
        );
        let verified = saved_baseline(env, id).await;
        assert_eq!(verified.initial_preparation, None);
        assert!(verified.idle_update.is_none());
        assert!(
            !db::nic_firmware::idle::in_progress(&env.pool)
                .await?
                .contains(&id)
        );
        assert!(verified.writes.is_empty());
        assert_eq!(verified.cards.len(), 2);
        assert!(verified.cards.contains(&old_approval));
        assert!(verified.cards.iter().any(|card| card.identity == guid));
        assert!(!matches!(action(env, id).await, fac::Action::MlxAction(_)));
    }
    Ok(())
}

/// The manager must recheck selection and inventory even when a saved preflight
/// was complete. A fresh status read then permits the intended profile revision.
#[crate::sqlx_test]
async fn initial_manager_rechecks_selection_and_inventory_before_starting(pool: sqlx::PgPool) {
    let (env, [policy_id, inventory_id]) = initial_nic_update_candidates::<2>(pool).await;
    let card = fixtures::target();
    let mut changed_entry = card.resolution.entry.clone();
    changed_entry.firmware.version = "2.0.0".into();
    changed_entry.image.sha256 = "ab".repeat(32);
    let policy_before = machine(&env, policy_id).await;
    let mut txn = env.db_txn().await;
    let changed_profile = db::nic_firmware::create(
        txn.as_mut(),
        &"new-initial-selection".parse().unwrap(),
        &model::nic_firmware::NicFirmwareProfileConfig {
            entries: vec![changed_entry.clone()],
        },
    )
    .await
    .unwrap();
    // The machine edit does not replace the controller state. The manager must
    // notice its completed preflight selected an earlier profile.
    db::nic_firmware::set_machine_config(
        txn.as_mut(),
        &policy_id,
        Some(&changed_profile.id),
        None,
        policy_before.version,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    // Identical facts in a later collection still require a new status read.
    let old = pb::MlxDeviceInfo {
        fw_version_current: "0.9.0".into(),
        fw_version_running: Some("0.9.0".into()),
        ..device(&card)
    };
    let devices = inventory_with_attached_dpu(&env, inventory_id, old).await;
    inventory(&env, inventory_id, devices).await;
    let mut before = Vec::new();
    for id in [policy_id, inventory_id] {
        before.push((machine(&env, id).await, saved_baseline(&env, id).await));
    }
    let meter = TestMeter::default();
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    manager.run_single_iteration().await.unwrap();
    for (previous, baseline) in before {
        let current = machine(&env, previous.id).await;
        // A rejected manager candidate rolls back; only the controller stores
        // replacement preflight targets. No operation or baseline is reserved.
        assert_eq!(current.state.value, previous.state.value, "{}", previous.id);
        assert_eq!(
            current.state.version, previous.state.version,
            "{}",
            previous.id
        );
        assert_eq!(
            saved_baseline(&env, previous.id).await,
            baseline,
            "{}",
            previous.id
        );
    }
    assert!(
        db::machine::find_host_nic_firmware_operations(&env.pool)
            .await
            .unwrap()
            .is_empty()
    );

    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    for id in [policy_id, inventory_id] {
        let current = machine(&env, id).await;
        let ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } = &current.state.value
        else {
            panic!("changed inputs must return to the status preflight")
        };
        assert_eq!(preparation.targets.len(), 1);
        assert!(preparation.targets[0].lockdown.is_none());
        report_lockdown(&env, id, &card, status(&card, false)).await;
    }
    manager.run_single_iteration().await.unwrap();
    let changed = operation(&env, policy_id).await;
    assert_eq!(changed.targets[0].resolution.profile_id, changed_profile.id);
    assert_eq!(
        changed.targets[0].resolution.profile_version,
        changed_profile.version
    );
    assert_eq!(changed.targets[0].resolution.entry, changed_entry);
    let recollected = operation(&env, inventory_id).await;
    assert_eq!(
        recollected.targets[0].resolution.profile_id,
        card.resolution.profile_id
    );
    assert_eq!(
        recollected.targets[0].resolution.entry,
        card.resolution.entry
    );
}

/// One busy candidate must roll back without starving another host. A later
/// manager pass retries the original candidate after its row lock is released.
#[crate::sqlx_test]
async fn initial_manager_retries_busy_host_after_starting_peer(pool: sqlx::PgPool) {
    let (env, [busy_id, peer_id]) = initial_nic_update_candidates::<2>(pool).await;
    let card = fixtures::target();
    let firmware = &card.resolution.entry.firmware;
    let before = machine(&env, busy_id).await;
    let baseline_before = saved_baseline(&env, busy_id).await;
    let meter = TestMeter::default();
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );

    for (scenario, history, query_fragment) in [
        // History and machine rows are separate locks; neither may hold up
        // artifact readers or the next eligible host.
        ("busy history", true, "machine_state_history"),
        ("busy machine row", false, "SELECT id FROM machines"),
    ] {
        let peer_before = machine(&env, peer_id).await;
        let peer_baseline_before = saved_baseline(&env, peer_id).await;
        let mut blocker = env.db_txn().await;
        if history {
            db::machine::lock_machine_state_history(blocker.as_mut(), &busy_id.into())
                .await
                .unwrap();
        } else {
            db::machine::lock_by_id_for_update(blocker.as_mut(), &busy_id.into())
                .await
                .unwrap();
        }
        let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(blocker.as_mut())
            .await
            .unwrap();
        tokio::select! {
            result = tokio::time::timeout(std::time::Duration::from_secs(15), manager.run_single_iteration()) => {
                result.expect("the manager pass must finish while the blocker is held")
                    .expect("one busy candidate must not fail the whole manager pass");
            }
            _ = wait_for_blocked_query(&env.pool, blocker_pid, query_fragment) => {
                panic!("{scenario}: the manager must skip a busy candidate without a lock wait");
            }
        }
        let after = machine(&env, busy_id).await;
        assert_eq!(after.state.value, before.state.value, "{scenario}");
        assert_eq!(after.state.version, before.state.version, "{scenario}");
        assert_eq!(
            saved_baseline(&env, busy_id).await,
            baseline_before,
            "{scenario}"
        );
        if history {
            assert_eq!(
                operation(&env, peer_id).await.phase,
                NicFirmwarePhase::ObservingSupervisor { target_index: 0 },
                "the first pass must admit the available peer despite the busy history lock"
            );
            assert!(matches!(
                saved_baseline(&env, peer_id).await.initial_preparation,
                Some(InitialNicFirmwareStage::Requalifying { .. })
            ));
        } else {
            // This peer was admitted by the first pass. The machine-row case
            // must preserve that exact operation and its saved qualification.
            let peer_after = machine(&env, peer_id).await;
            assert_eq!(
                peer_after.state.value, peer_before.state.value,
                "{scenario}"
            );
            assert_eq!(
                peer_after.state.version, peer_before.state.version,
                "{scenario}"
            );
            assert_eq!(
                saved_baseline(&env, peer_id).await,
                peer_baseline_before,
                "{scenario}"
            );
        }

        if !history {
            // The candidate acquired history before trying the busy row. The
            // skipped transaction must release that earlier lock immediately.
            let mut probe = env.db_txn().await;
            assert!(
                db::machine::try_lock_machine_state_history(probe.as_mut(), &busy_id.into())
                    .await
                    .unwrap(),
                "candidate rollback must release its earlier history lock"
            );
            probe.rollback().await.unwrap();
        }
        blocker.rollback().await.unwrap();
    }
    let admitted_peer = operation(&env, peer_id).await;

    manager.run_single_iteration().await.unwrap();
    let retried = operation(&env, busy_id).await;
    assert_eq!(
        retried.phase,
        NicFirmwarePhase::ObservingSupervisor { target_index: 0 }
    );
    assert_eq!(retried.targets[0].resolution.entry.firmware, *firmware);
    assert!(matches!(
        saved_baseline(&env, busy_id).await.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying { .. })
    ));
    assert_eq!(
        operation(&env, peer_id).await,
        admitted_peer,
        "retrying the original host must not replace its peer's operation"
    );
}

/// Site-wide retention contention consumes one attempt, not one per candidate.
/// Releasing the reader lets the next pass publish both frozen artifact references.
#[crate::sqlx_test]
async fn initial_manager_retries_after_shared_retention_contention(pool: sqlx::PgPool) {
    let (env, ids) = initial_nic_update_candidates::<2>(pool).await;
    let mut before = Vec::new();
    for id in ids {
        before.push((machine(&env, id).await, saved_baseline(&env, id).await));
    }
    // Use the existing shorter site statement limit so this exercises the real
    // timeout and retry path without spending the production five-second budget.
    let writer_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("SET statement_timeout = '1500ms'")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(env.pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let meter = TestMeter::default();
    let manager = MachineUpdateManager::new(
        writer_pool.clone(),
        env.config.clone(),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    let mut reader = env.db_txn().await;
    db::nic_firmware_artifact::lock_retention(reader.as_mut())
        .await
        .unwrap();
    let reader_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(reader.as_mut())
        .await
        .unwrap();
    {
        let pass = manager.run_single_iteration();
        tokio::pin!(pass);
        let writer_pid = tokio::select! {
            result = &mut pass => panic!("the manager must attempt the shared retention lock: {result:?}"),
            pid = wait_for_blocked_query(&env.pool, reader_pid, "nic_firmware_artifact_retention") => pid,
        };
        let first_attempt: chrono::DateTime<Utc> =
            sqlx::query_scalar("SELECT query_start FROM pg_stat_activity WHERE pid = $1")
                .bind(writer_pid)
                .fetch_one(&env.pool)
                .await
                .unwrap();
        // A later query_start behind this same reader is a second candidate
        // retrying the global lock. Observe SQL directly rather than inferring
        // the attempt count from a wall-clock duration.
        let repeated_attempt = async {
            loop {
                let repeated: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                       WHERE wait_event_type = 'Lock' AND $1 = ANY(pg_blocking_pids(pid))
                         AND query_start > $2
                         AND strpos(query, 'nic_firmware_artifact_retention') > 0)",
                )
                .bind(reader_pid)
                .bind(first_attempt)
                .fetch_one(&env.pool)
                .await
                .unwrap();
                if repeated {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            result = tokio::time::timeout(std::time::Duration::from_secs(10), &mut pass) => {
                result.expect("one retention deadline must finish the pass")
                    .expect("retention contention must defer initial updates");
            }
            _ = repeated_attempt => panic!("a site-wide retention timeout must not be repeated for the next host"),
        }
    }
    for (host_before, baseline_before) in before {
        let current = machine(&env, host_before.id).await;
        assert_eq!(current.state.value, host_before.state.value);
        assert_eq!(current.state.version, host_before.state.version);
        assert_eq!(saved_baseline(&env, host_before.id).await, baseline_before);
    }
    assert!(
        db::nic_firmware_artifact::snapshot(reader.as_mut(), ids[0])
            .await
            .unwrap()
            .unwrap()
            .into_host_operations()
            .unwrap()
            .is_empty()
    );
    reader.rollback().await.unwrap();

    manager.run_single_iteration().await.unwrap();
    let mut reader = env.db_txn().await;
    db::nic_firmware_artifact::lock_retention(reader.as_mut())
        .await
        .unwrap();
    let retained = db::nic_firmware_artifact::snapshot(reader.as_mut(), ids[0])
        .await
        .unwrap()
        .unwrap()
        .into_host_operations()
        .unwrap();
    reader.commit().await.unwrap();
    assert_eq!(
        retained.len(),
        2,
        "both committed operations must enter retention membership"
    );
    let expected_digest = fixtures::target().resolution.entry.image.sha256;
    for id in ids {
        let admitted = operation(&env, id).await;
        assert_eq!(
            admitted.phase,
            NicFirmwarePhase::ObservingSupervisor { target_index: 0 }
        );
        assert_eq!(
            admitted.targets[0].resolution.entry.image.sha256,
            expected_digest
        );
        assert!(
            retained
                .iter()
                .any(|(host_id, operation)| *host_id == id && operation == &admitted),
            "the retention reader must see host {id}'s exact committed operation and digest"
        );
    }
    writer_pool.close().await;
}

/// A reset can finish between manager passes, leaving unreserved idle intent
/// beside a new ingestion check. Initial admission must not inherit an idle slot.
#[crate::sqlx_test]
async fn initial_admission_discards_pending_idle_intent(pool: sqlx::PgPool) {
    let (env, [id]) = initial_nic_update_candidates::<1>(pool).await;
    let before = machine(&env, id).await;
    let ManagedHostState::HostInit {
        machine_state: MachineState::CheckingNicFirmware { preparation },
    } = before.current_state()
    else {
        panic!("initial fixture must have completed preflight");
    };
    let mut stale_idle = preparation.clone();
    stale_idle.requested_at -= chrono::Duration::hours(1);
    stale_idle.targets.clear();
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        // The manager missed Reset, so its old request survived into HostInit.
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Pending {
            preparation: stale_idle,
            scout: None,
        });
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let meter = TestMeter::default();
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    manager.run_single_iteration().await.unwrap();
    let admitted = operation(&env, id).await;
    assert_eq!(admitted.targets.len(), 1);
    assert_eq!(
        admitted.targets[0].resolution,
        preparation.targets[0].resolution
    );
    let saved = saved_baseline(&env, id).await;
    assert!(saved.idle_update.is_none());
    assert!(matches!(
        saved.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying { .. })
    ));
}

/// Each available slot goes to the oldest prepared host across idle and ingestion requests.
#[crate::sqlx_test]
async fn manager_admits_idle_and_ingestion_requests_in_fifo_order(pool: sqlx::PgPool) {
    let (env, [first, idle, _last]) = initial_nic_update_candidates::<3>(pool).await;
    let host = machine(&env, idle).await;
    let ManagedHostState::HostInit {
        machine_state: MachineState::CheckingNicFirmware { preparation },
    } = host.current_state()
    else {
        panic!("fixture must have completed preflight");
    };
    // Keep the middle request's original timestamp while giving it the Ready
    // source. An unconditional preference for either source will lose FIFO.
    let mut txn = env.db_txn().await;
    db::machine::update_state(&mut txn, &idle, &ManagedHostState::Ready)
        .await
        .unwrap();
    db::nic_firmware::baseline::update(&mut txn, idle, |baseline| {
        baseline.initial_preparation = None;
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Pending {
            preparation: preparation.clone(),
            scout: None,
        });
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();
    crate::tests::common::api_fixtures::network_configured(
        &env,
        &host.associated_dpu_machine_ids(),
    )
    .await;
    let meter = TestMeter::default();
    let manager = |limit| {
        let mut config = (*env.config).clone();
        config
            .machine_updater
            .max_concurrent_machine_updates_absolute = Some(limit);
        MachineUpdateManager::new(
            env.pool.clone(),
            std::sync::Arc::new(config),
            meter.meter(),
            env.api.work_lock_manager_handle.clone(),
            None,
            env.api.instrumentation.clone(),
        )
    };
    // Finish fresh physical Scout preflight before any candidate can take a slot.
    assert!(matches!(
        action(&env, idle).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    let devices = host.status.mlx_device_observation.unwrap().devices;
    inventory(&env, idle, devices.into_iter().map(Into::into).collect()).await;
    manager(0).run_single_iteration().await.unwrap();
    let card = fixtures::target();
    report_lockdown(&env, idle, &card, status(&card, false)).await;

    for (limit, expected) in [(1, vec![first]), (2, vec![first, idle])] {
        // Each pass has one new slot. The existing operation keeps the first slot.
        manager(limit).run_single_iteration().await.unwrap();
        let started = db::machine::find_host_nic_firmware_operations(&env.pool)
            .await
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(started, expected.into_iter().collect());
    }
}

/// A lower limit stops new hosts, but every previously reserved host must be
/// able to finish another required flash without needing an additional slot.
#[crate::sqlx_test]
async fn idle_continuations_share_the_manager_pass_at_zero_capacity(pool: sqlx::PgPool) {
    let (env, [first, second, peer]) = initial_nic_update_candidates::<3>(pool).await;
    let mut txn = env.db_txn().await;
    for id in [first, second] {
        let host = machine(&env, id).await;
        let ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } = host.current_state()
        else {
            panic!("continuing fixture must have completed preflight");
        };
        db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
            // Rediscovery retained ownership, then found another required flash.
            baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
            baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
                cards: preparation
                    .targets
                    .iter()
                    .map(|target| target.selector.clone())
                    .collect(),
                submitted: Vec::new(),
            });
        })
        .await
        .unwrap();
    }
    txn.commit().await.unwrap();
    let peer_before = machine(&env, peer).await.state;
    let peer_baseline = saved_baseline(&env, peer).await;
    let mut config = (*env.config).clone();
    config
        .machine_updater
        .max_concurrent_machine_updates_absolute = Some(0);
    let meter = TestMeter::default();
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        std::sync::Arc::new(config),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    manager.run_single_iteration().await.unwrap();
    for id in [first, second] {
        let admitted = operation(&env, id).await;
        assert_eq!(
            admitted.targets.len(),
            1,
            "{id}: both reserved hosts must progress"
        );
        assert_eq!(
            saved_baseline(&env, id).await.idle_update,
            Some(NicFirmwareIdleUpdate::Started)
        );
    }
    let peer_after = machine(&env, peer).await;
    assert_eq!(peer_after.state.value, peer_before.value);
    assert_eq!(peer_after.state.version, peer_before.version);
    assert_eq!(saved_baseline(&env, peer).await, peer_baseline);
}

/// Boot verification resumes DPF maintenance in Discovered after the host reboot.
const AFTER_DPF_REBOOT: ManagedHostState = ManagedHostState::HostInit {
    machine_state: MachineState::Discovered {
        skip_reboot_wait: true,
    },
};

/// Reserve the host and require boot verification after the first post-DPU NIC check.
///
/// # Arguments
/// * `env` - API and database serving the DPF host.
/// * `id` - Host whose terminal DPU reboot has completed.
async fn reserve_combined_boot_check(
    env: &TestEnv,
    id: HostMachineId,
) -> Result<config_version::ConfigVersion, Box<dyn std::error::Error>> {
    let mut txn = env.db_txn().await;
    db::machine::mark_machine_ingestion_done_with_dpf(txn.as_mut(), &id.into()).await?;
    db::nic_firmware::initial::reserve_after_dpu(&mut txn, id).await?;
    db::machine::update_state(&mut txn, &id, &AFTER_DPF_REBOOT).await?;
    let desired = db::machine_desired_boot_interface::get(&mut txn, &id)
        .await?
        .unwrap();
    let boot = db::machine_desired_boot_interface::force_reconcile(
        txn.as_mut(),
        &id,
        &desired.value,
        model::machine_boot_interface::BootInterfaceSelectionAuthority::Existing,
    )
    .await?
    .desired;
    txn.commit().await?;
    Ok(boot.version)
}

/// The first post-DPU inventory can find only managed DPUs. When the host NIC
/// returns after boot, the queued DPF sync must get its turn before the first write.
#[crate::sqlx_test]
async fn combined_empty_boot_check_yields_to_queued_dpf_sync(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::machine_pending_action::MachinePendingActionKind::DpuServiceSync;

    let env = super::idle_preflight::idle_environment(pool).await;
    let host = create_ready_host_with_initial_nic_checks(&env).await;
    let id = *host.id;
    let devices = select_outdated_nics(&env, &host, &[fixtures::target()]).await;
    let boot = reserve_combined_boot_check(&env, id).await?;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let [_, dpu] = devices.as_slice() else {
        panic!("fixture must report the host NIC and its attached DPU");
    };
    inventory(&env, id, vec![dpu.clone()]).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        machine(&env, id).await.state.value,
        ManagedHostState::BootConfiguring { .. }
    ));
    let checked = saved_baseline(&env, id).await;
    assert_eq!(
        checked.initial_preparation,
        Some(InitialNicFirmwareStage::Checked { cards: Vec::new() })
    );
    assert_eq!(checked.idle_update, Some(NicFirmwareIdleUpdate::Started));

    // The watcher queues synchronization during boot configuration. Resume at the
    // verified boot handoff before publishing the returned NIC's outdated image.
    let mut txn = env.db_txn().await;
    let sync = db::machine_pending_action::request(txn.as_mut(), &id, DpuServiceSync).await?;
    assert_eq!(
        db::machine_desired_boot_interface::mark_verified(txn.as_mut(), &id, boot, Utc::now())
            .await?,
        db::ConditionalWrite::Applied(())
    );
    db::machine::update_state(&mut txn, &id, &AFTER_DPF_REBOOT).await?;
    txn.commit().await?;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    inventory(&env, id, devices).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;

    assert_eq!(machine(&env, id).await.state.value, ManagedHostState::Ready);
    let released = saved_baseline(&env, id).await;
    assert!(released.initial_preparation.is_none());
    assert!(matches!(released.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { preparation, scout: None })
            if preparation.diagnostic.as_deref() == Some("waiting for DPF service synchronization")
                && preparation.targets.is_empty()));
    assert!(
        !db::nic_firmware::idle::in_progress(&env.pool)
            .await?
            .contains(&id)
    );
    assert_eq!(
        db::machine_pending_action::find_outstanding_by_machine_ids(
            &env.pool,
            DpuServiceSync,
            &[id],
        )
        .await?,
        vec![sync]
    );
    Ok(())
}

/// A read-only approval survives boot configuration. A change to its selected image
/// still needs idle Scout inventory, SiteCache support and permission to start hardware work.
#[crate::sqlx_test]
async fn combined_checked_card_requires_site_cache_for_its_first_write(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::machine_pending_action::MachinePendingActionKind::DpuServiceSync;
    use model::power_manager::PowerState;

    use super::idle_lifecycle::update_status;

    let mut config = idle_config();
    config.ewethers_config = get_config().ewethers_config;
    config.power_manager_options.enabled = true;
    config.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::SiteCache;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let host = create_ready_host_with_initial_nic_checks(&env).await;
    let id = *host.id;
    let card = fixtures::target();
    select_outdated_nics(&env, &host, std::slice::from_ref(&card)).await;
    let boot = reserve_combined_boot_check(&env, id).await?;
    let reserved_at = update_status(&env, id)
        .await
        .started_at
        .expect("the DPF reservation must have a start time");

    // The first post-DPU report shows the selected image already running.
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let mut devices = inventory_with_attached_dpu(&env, id, device(&card)).await;
    inventory(&env, id, devices.clone()).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        machine(&env, id).await.state.value,
        ManagedHostState::BootConfiguring { .. }
    ));
    let checked = saved_baseline(&env, id).await;
    let guid = NicFirmwareCardSelector::Guid(device(&card).base_guid.unwrap());
    assert_eq!(
        checked.initial_preparation,
        Some(InitialNicFirmwareStage::Checked { cards: vec![guid] })
    );
    assert_eq!(checked.idle_update, Some(NicFirmwareIdleUpdate::Started));
    let [approval] = checked.cards.as_slice() else {
        panic!("expected one read-only approval")
    };

    // Change only the selected digest during boot configuration. Resume at the
    // verified Discovered handoff exercised by the boot completion test above.
    let mut changed = card.resolution.entry.clone();
    changed.image.sha256 = "cd".repeat(32);
    let mut txn = env.db_txn().await;
    let profile = db::nic_firmware::update(
        txn.as_mut(),
        &approval.profile_id,
        &model::nic_firmware::NicFirmwareProfileConfig {
            entries: vec![changed.clone()],
        },
        approval.profile_version,
    )
    .await?;
    assert_eq!(
        db::machine_desired_boot_interface::mark_verified(txn.as_mut(), &id, boot, Utc::now())
            .await?,
        db::ConditionalWrite::Applied(())
    );
    db::machine::update_state(&mut txn, &id, &AFTER_DPF_REBOOT).await?;
    txn.commit().await?;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        action_with_site_cache_support(&env, id, true).await,
        fac::Action::IdleMlxDeviceInfoReport(_)
    ));
    // Scout omits the report's machine ID on an idle collection so S-VPC
    // does not register this SuperNIC while the controller rechecks its image.
    devices[0].device_description = "ConnectX-8 SuperNIC".into();
    env.api
        .publish_mlx_device_report(authenticated(
            pb::PublishMlxDeviceReportRequest {
                report: Some(pb::MlxDeviceReport {
                    machine_id: None,
                    timestamp: Some(Utc::now().into()),
                    devices,
                    ..Default::default()
                }),
                is_partial: false,
            },
            id.into(),
        ))
        .await?;
    assert!(
        db::dpa_interface::find_by_machine_id(&env.pool, id, Default::default())
            .await?
            .is_empty()
    );
    env.run_machine_state_controller_iteration_without_requeue()
        .await;

    // The lockdown poll advertises no SiteCache support. Even with completed
    // preflight the manager must leave the approved card and its reservation intact.
    report_lockdown(&env, id, &card, status(&card, false)).await;
    let manager = super::idle_preparation::manager(&env);
    manager.run_single_iteration().await?;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_eq!(
        update_status(&env, id).await.diagnostic.as_deref(),
        Some("physical Scout does not support NIC firmware SiteCache delivery")
    );
    assert_eq!(saved_baseline(&env, id).await, checked);

    assert_eq!(
        action_with_site_cache_support(&env, id, true).await,
        fac::Action::noop()
    );
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    report_lockdown(&env, id, &card, status(&card, false)).await;
    assert_eq!(
        action_with_site_cache_support(&env, id, true).await,
        fac::Action::noop()
    );
    // A completed preflight lets the controller reopen the checked card before admission.
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let reopened = saved_baseline(&env, id).await;
    assert_eq!(
        reopened.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying {
            cards: vec![approval.identity.clone()],
            submitted: Vec::new(),
        })
    );
    let set_power = async |desired| -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = env.db_txn().await;
        let options = db::power_options::get_by_ids(&[id], &mut txn).await?;
        db::power_options::update_desired_state(
            &id,
            desired,
            &options[0].desired_power_state_version,
            txn.as_mut(),
        )
        .await?;
        txn.commit().await?;
        Ok(())
    };
    // The DPF watcher records a sync and an operator requests a host UEFI rotation.
    // Ready handles both after this reservation. A subsequent power-off must still block the flash.
    let sync =
        db::machine_pending_action::request(&mut *env.pool.acquire().await?, &id, DpuServiceSync)
            .await?;
    env.api
        .trigger_uefi_credential_rotation(Request::new(forge::UefiCredentialRotationRequest {
            machine_id: Some(id.into()),
            bmc_mac: None,
            mode: forge::uefi_credential_rotation_request::Mode::Set.into(),
        }))
        .await?;
    let before_hold = machine(&env, id).await.current_version();
    set_power(PowerState::Off).await?;
    manager.run_single_iteration().await?;
    assert_eq!(machine(&env, id).await.current_version(), before_hold);
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_eq!(saved_baseline(&env, id).await, reopened);
    let held = update_status(&env, id).await;
    assert_eq!(held.started_at, Some(reserved_at));
    assert_eq!(
        held.diagnostic.as_deref(),
        Some("waiting for desired power state to permit maintenance")
    );

    set_power(PowerState::On).await?;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    report_lockdown(&env, id, &card, status(&card, false)).await;
    assert_eq!(
        action_with_site_cache_support(&env, id, true).await,
        fac::Action::noop()
    );
    manager.run_single_iteration().await?;
    let admitted = operation(&env, id).await;
    assert_eq!(admitted.delivery_mode, FirmwareDeliveryMode::SiteCache);
    let [target] = admitted.targets.as_slice() else {
        panic!("expected the reselected card")
    };
    assert_eq!(target.resolution.profile_version, profile.version);
    assert_eq!(target.resolution.entry, changed);
    assert_eq!(saved_baseline(&env, id).await.cards, checked.cards);
    assert_eq!(update_status(&env, id).await.started_at, Some(reserved_at));
    assert!(machine(&env, id).await.uefi_credential_rotation_requested);
    assert_eq!(
        db::machine_pending_action::find_outstanding_by_machine_ids(
            &env.pool,
            DpuServiceSync,
            &[id]
        )
        .await?,
        vec![sync]
    );
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT nic_firmware_first_write_window IS NULL AND nic_firmware_scout IS NULL
             FROM machines WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&env.pool)
        .await?
    );
    Ok(())
}

/// A combined window rechecks the physical Scout under the admission lock,
/// including when another Core replica handed out the last lockdown query.
#[crate::sqlx_test]
async fn combined_nic_admission_requires_current_site_cache_support(pool: sqlx::PgPool) {
    use model::machine::nic_firmware::idle::IdleFirmwareScout;
    use sqlx::types::Json;

    let (direct, [capable, downgraded, unsubmitted, standalone]) =
        initial_nic_update_candidates::<4>(pool).await;
    let card = fixtures::target();
    // Recollect on one host so its lockdown reply is still in flight when the
    // controller first waits for a transport advertisement. The peer already answered.
    let devices = stored_inventory(&direct.pool, downgraded)
        .await
        .unwrap()
        .devices
        .into_iter()
        .map(Into::into)
        .collect();
    inventory(&direct, downgraded, devices).await;
    direct
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    let in_flight = lockdown_action(&direct, downgraded).await;
    let mut txn = direct.db_txn().await;
    for id in [capable, downgraded, unsubmitted, standalone] {
        // Both positive and withdrawn capability samples exercise classic
        // reservations. The zero-timeout DPF and standalone controls stay separate.
        if id == unsubmitted || id == standalone {
            db::machine::mark_machine_ingestion_done_with_dpf(txn.as_mut(), &id.into())
                .await
                .unwrap();
        }
        if id == standalone {
            db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
                baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
                baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
                    submitted: vec![card.selector.clone()],
                    cards: vec![card.selector.clone()],
                });
            })
            .await
            .unwrap();
            // A previous combined reservation can retire without a write. Its
            // leftover marker must not give this standalone reservation ownership.
            sqlx::query(
                "UPDATE machines SET nic_firmware_first_write_window =
                    nic_firmware_idle_started_at - interval '1 second' WHERE id=$1",
            )
            .bind(id)
            .execute(txn.as_mut())
            .await
            .unwrap();
        } else {
            db::nic_firmware::initial::reserve_after_dpu(&mut txn, id)
                .await
                .unwrap();
        }
    }
    txn.commit().await.unwrap();
    let mut config = (*direct.config).clone();
    config.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::SiteCache;
    let cache = direct.restart_with_config(config).await;
    assert!(!machine(&cache, capable).await.config.dpf.used_for_ingestion);
    let manager = super::idle_preparation::manager(&cache);
    cache
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    publish(
        &cache,
        downgraded,
        lockdown_observation(&in_flight, &card, status(&card, false)),
    )
    .await;
    // Standalone follow-up admissions keep their original handout-time
    // capability check. An ordinary poll must not save a combined-window sample.
    assert_eq!(action(&cache, standalone).await, fac::Action::noop());
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT nic_firmware_first_write_window < nic_firmware_idle_started_at
                 AND nic_firmware_scout IS NULL FROM machines WHERE id=$1"
        )
        .bind(standalone)
        .fetch_one(&cache.pool)
        .await
        .unwrap()
    );
    manager.run_single_iteration().await.unwrap();
    assert_eq!(
        operation(&cache, standalone).await.delivery_mode,
        FirmwareDeliveryMode::SiteCache
    );
    for id in [capable, downgraded] {
        assert!(matches!(machine(&cache, id).await.current_state(),
            ManagedHostState::HostInit { machine_state: MachineState::CheckingNicFirmware { preparation } }
            if preparation.targets.iter().any(|target| target.lockdown.is_some())));
        assert_eq!(
            action_with_site_cache_support(&cache, id, true).await,
            fac::Action::noop()
        );
    }

    // A foreign Scout's poll reaches the reserved host's contact write before
    // identity rejection. Both the heartbeat and the positive sample must survive.
    let contact = || {
        sqlx::query_as::<_, (chrono::DateTime<Utc>, Json<IdleFirmwareScout>)>(
            "SELECT last_scout_contact_time, nic_firmware_scout FROM machines WHERE id=$1",
        )
        .bind(capable)
        .fetch_one(&cache.pool)
    };
    let (heartbeat, sample) = contact().await.unwrap();
    assert_eq!(sample.last_seen, heartbeat);
    assert!(sample.site_cache_supported);
    let foreign = authenticated(
        ForgeAgentControlRequest {
            machine_id: Some(capable.into()),
            nic_firmware_site_cache_supported: false,
        },
        downgraded.into(),
    );
    assert_eq!(
        cache
            .api
            .forge_agent_control(foreign)
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(contact().await.unwrap(), (heartbeat, sample));

    // A Direct replica must still withdraw the old capable sample when a
    // replacement Scout polls after preflight and before SiteCache admission.
    assert_eq!(action(&direct, downgraded).await, fac::Action::noop());
    // A pre-upgrade Core can update the heartbeat alone. It cannot renew an
    // earlier physical Scout's positive advertisement on the other host.
    let mut legacy = cache.db_txn().await;
    db::machine::update_scout_contact_time(&capable.into(), legacy.as_mut())
        .await
        .unwrap();
    legacy.commit().await.unwrap();
    manager.run_single_iteration().await.unwrap();
    assert!(matches!(
        machine(&cache, capable).await.current_state(),
        ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { .. }
        }
    ));
    assert_eq!(
        action_with_site_cache_support(&cache, capable, true).await,
        fac::Action::noop()
    );
    manager.run_single_iteration().await.unwrap();
    assert_eq!(
        operation(&cache, capable).await.delivery_mode,
        FirmwareDeliveryMode::SiteCache
    );
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT nic_firmware_first_write_window IS NULL AND nic_firmware_scout IS NULL
             FROM machines WHERE id=$1",
        )
        .bind(capable)
        .fetch_one(&cache.pool)
        .await
        .unwrap(),
        "the admitted classic operation consumes its reservation marker and Scout sample"
    );
    assert_eq!(
        saved_baseline(&cache, downgraded).await.idle_update,
        Some(NicFirmwareIdleUpdate::Started)
    );
    assert!(matches!(
        machine(&cache, downgraded).await.current_state(),
        ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { .. }
        }
    ));

    cache
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_eq!(
        machine(&cache, downgraded).await.current_state(),
        &ManagedHostState::Ready
    );
    assert!(
        matches!(saved_baseline(&cache, downgraded).await.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { preparation, .. })
        if preparation.diagnostic.as_deref().is_some_and(|reason| reason.contains("does not support NIC firmware SiteCache")))
    );

    // A restart can lower the timeout after the reservation. Even a physical
    // Scout polling the new Core cannot make a zero-duration sample usable.
    let mut config = (*cache.config).clone();
    config.machine_state_controller.scout_reporting_timeout = chrono::Duration::zero();
    let zero = cache.restart_with_config(config).await;
    assert_eq!(
        action_with_site_cache_support(&zero, unsubmitted, true).await,
        fac::Action::noop()
    );
    super::idle_preparation::manager(&zero)
        .run_single_iteration()
        .await
        .unwrap();
    zero.run_machine_state_controller_iteration_without_requeue()
        .await;
    let reason = Some("SiteCache admission requires a positive Scout reporting timeout");
    assert_eq!(
        machine(&zero, unsubmitted).await.current_state(),
        &ManagedHostState::Ready
    );
    let released = saved_baseline(&zero, unsubmitted).await;
    assert!(released.initial_preparation.is_none());
    assert!(
        matches!(released.idle_update, Some(NicFirmwareIdleUpdate::Pending { preparation, .. })
        if preparation.diagnostic.as_deref() == reason)
    );
}

/// Build eligible hosts through the real preflight and Scout report handlers.
///
/// # Arguments
/// * `pool` - Isolated database shared by the manager and its contention fixture.
/// * `N` - Candidate count, also used as the fixture's initial update limit.
pub(super) async fn initial_nic_update_candidates<const N: usize>(
    pool: sqlx::PgPool,
) -> (TestEnv, [HostMachineId; N]) {
    let card = fixtures::target();
    let firmware = &card.resolution.entry.firmware;
    let dmi = HardwareInfo::from(&ManagedHostConfig::default())
        .dmi_data
        .unwrap();
    let mut config = get_config();
    config.ewethers_config = None;
    config.firmware_global.autoupdate = false;
    config
        .dpu_config
        .dpu_nic_firmware_reprovision_update_enabled = false;
    config
        .machine_updater
        .max_concurrent_machine_updates_absolute = Some(N as i32);
    config
        .machine_updater
        .max_concurrent_machine_updates_percent = None;
    config.firmware_global.nic_firmware_updates_enabled = true;
    config.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::Direct;
    config.firmware_global.nic_firmware_platforms = vec![NicFirmwarePlatform {
        sys_vendor: dmi.sys_vendor,
        product_name: dmi.product_name,
        part_number: firmware.part_number.clone(),
        psid: firmware.psid.clone(),
        options: NicFirmwareExecutionOptions {
            verify_version: true,
            verify_image: false,
            activation: NicFirmwareActivation::CardReset {
                reset_level: 3,
                post_reset_verify_timeout_seconds: None,
                post_reset_verify_retry_interval_seconds: None,
            },
        },
    }];
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let mut ids = Vec::with_capacity(N);
    for _ in 0..N {
        ids.push(*create_ready_host_with_initial_nic_checks(&env).await.id);
    }
    let ids: [HostMachineId; N] = ids.try_into().unwrap();
    let mut setup = env.db_txn().await;
    db::nic_firmware::create(
        &mut setup,
        &card.resolution.profile_id,
        &model::nic_firmware::NicFirmwareProfileConfig {
            entries: vec![card.resolution.entry.clone()],
        },
    )
    .await
    .unwrap();
    db::nic_firmware::set_site_selection(
        &mut setup,
        &model::nic_firmware::NicFirmwareHardware {
            part_number: firmware.part_number.clone(),
            psid: firmware.psid.clone(),
        },
        &card.resolution.profile_id,
        None,
    )
    .await
    .unwrap();
    setup.commit().await.unwrap();

    // Seed only the lifecycle entry; the real controller and Scout report
    // handlers collect every candidate's preflight evidence. Return their FIFO order.
    for (index, id) in ids.into_iter().enumerate() {
        let mut txn = env.db_txn().await;
        db::machine::update_state(
            &mut txn,
            &id,
            &ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware {
                    preparation: model::machine::nic_firmware::initial::NicFirmwarePreparation {
                        requested_at: Utc::now() - chrono::Duration::minutes((N - index) as i64),
                        retry_inventory_after: None,
                        preflight_inventory_received_at: None,
                        diagnostic: None,
                        targets: Vec::new(),
                        observed_dispatch: None,
                    },
                },
            },
        )
        .await
        .unwrap();
        db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
            baseline.initial_preparation = Some(InitialNicFirmwareStage::Discovery);
        })
        .await
        .unwrap();
        txn.commit().await.unwrap();
        let old = pb::MlxDeviceInfo {
            fw_version_current: "0.9.0".into(),
            fw_version_running: Some("0.9.0".into()),
            ..device(&card)
        };
        let devices = inventory_with_attached_dpu(&env, id, old).await;
        inventory(&env, id, devices).await;
    }
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    for id in ids {
        report_lockdown(&env, id, &card, status(&card, false)).await;
    }
    (env, ids)
}
