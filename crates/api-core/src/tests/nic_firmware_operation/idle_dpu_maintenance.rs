// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use carbide_utils::test_support::test_meter::TestMeter;
use model::dpu_machine_update::OutdatedDpfDpu;
use model::machine::nic_firmware::idle::{IdleFirmwareScout, NicFirmwareIdleUpdate};
use model::machine::{DpfState, InstallDpuOsState, ReprovisionState};
use model::machine_update_module::{DPU_FIRMWARE_UPDATE_TARGET, HOST_UPDATE_HEALTH_REPORT_SOURCE};
use rpc::forge::dpu_reprovisioning_request::Mode;

use super::idle_preparation::manager;
use super::*;
use crate::machine_update_manager::MachineUpdateManager;
use crate::tests::common::api_fixtures::{
    create_managed_host_multi_dpu, create_managed_host_with_dpf_multi,
    network_configured_with_health, update_time_params,
};
use crate::tests::dpf::{dpf_config, provisioning_mock_with_dpu_count};
use crate::tests::dpu_machine_update::update_nic_firmware_version;

/// Report an eligible host card with older installed and running firmware.
///
/// # Arguments
/// * `card` - Fixture supplying the PCI address, physical identity and selected hardware.
fn outdated_device(card: &NicFirmwareTarget) -> pb::MlxDeviceInfo {
    pb::MlxDeviceInfo {
        fw_version_current: "1.0.0".into(),
        fw_version_running: Some("1.0.0".into()),
        ..device(card)
    }
}

/// Publish a complete physical inventory with outdated host NICs and their selected firmware.
///
/// # Arguments
/// * `env` - Core accepting the site selection and Scout's startup report.
/// * `host` - Host whose attached DPUs must be identifiable in the report.
/// * `cards` - Nonempty list of host cards sharing one selected firmware image.
pub(in crate::tests) async fn select_outdated_nics(
    env: &TestEnv,
    host: &TestManagedHost,
    cards: &[NicFirmwareTarget],
) -> Vec<pb::MlxDeviceInfo> {
    let profile = &cards[0].resolution;
    assert!(cards.iter().all(|card| &card.resolution == profile));
    let id = *host.id;
    let mut txn = env.db_txn().await;
    db::nic_firmware::create(
        &mut txn,
        &profile.profile_id,
        &model::nic_firmware::NicFirmwareProfileConfig {
            entries: vec![profile.entry.clone()],
        },
    )
    .await
    .unwrap();
    db::nic_firmware::set_site_selection(
        &mut txn,
        &model::nic_firmware::NicFirmwareHardware {
            part_number: profile.entry.firmware.part_number.clone(),
            psid: profile.entry.firmware.psid.clone(),
        },
        &profile.profile_id,
        None,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let mut devices: Vec<_> = cards.iter().map(outdated_device).collect();
    let machine = machine(env, id).await;
    for (slot, interface) in machine
        .status
        .interfaces
        .iter()
        .filter(|interface| interface.attached_dpu_machine_id.is_some())
        .enumerate()
    {
        devices.push(pb::MlxDeviceInfo {
            pci_name: format!("0000:{:02x}:00.0", 240 + slot),
            base_mac: interface.mac_address.to_string(),
            base_guid: None,
            device_type: "BlueField".into(),
            ..device(&cards[0])
        });
    }
    inventory(env, id, devices.clone()).await;
    devices
}

/// Supply a completed restart in the simulator's shared BMC event log after its power command.
///
/// # Arguments
/// * `env` - The simulator serving the host and both DPU BMCs.
/// * `message` - The firmware's event text for the device that just reset.
fn report_bmc_reset(env: &TestEnv, message: &str) {
    env.redfish_sim.set_bmc_event_log(vec![
        serde_json::from_value(serde_json::json!({
            "@odata.id": "/redfish/v1/Systems/System/LogServices/EventLog/Entries/reset",
            "@odata.type": "#LogEntry.v1_15_0.LogEntry",
            "Created": Utc::now().to_rfc3339(), "EntryType": "Event", "Id": "reset",
            "Message": message, "Name": "Reset", "Severity": "OK"
        }))
        .unwrap(),
    ]);
}

/// Every automatically updated classic DPU must report an approved live NIC version
/// before the host returns to NIC maintenance.
#[crate::sqlx_test]
async fn classic_combined_update_verifies_live_dpu_firmware(pool: sqlx::PgPool) {
    let agent_version = "2.0.0";
    let bmc_version = "32.39.2048";
    let mut config = idle_config();
    config.dpf.enabled = false;
    config.power_manager_options.enabled = false;
    config.firmware_global.nic_firmware_updates_enabled = false;
    config
        .dpu_config
        .dpu_nic_firmware_reprovision_update_enabled = true;
    config.dpu_config.dpu_nic_firmware_update_versions = vec![agent_version.into()];
    let initial =
        create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config.clone())).await;
    let mut host = create_managed_host_multi_dpu(&initial, 2).await;
    // Install the site's host-NIC policy only after ordinary ingestion completes.
    config.firmware_global.nic_firmware_updates_enabled = true;
    let env = initial.restart_with_config(config).await;
    host.api = env.api.clone();
    drop(initial);
    host.network_configured(&env).await;
    let card = fixtures::target();
    let devices = select_outdated_nics(&env, &host, std::slice::from_ref(&card)).await;
    manager(&env).run_single_iteration().await.unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_eq!(
        saved_baseline(&env, *host.id).await.idle_update,
        Some(NicFirmwareIdleUpdate::Started)
    );
    assert!(host.dpu_db_machines(&env.pool).await.iter().all(|dpu| {
        dpu.reprovision_requested.as_ref().is_some_and(|r| {
            r.started_at.is_some()
                && matches!(
                    r.combined_route,
                    Some(ReprovisionState::InstallDpuOs {
                        substate: InstallDpuOsState::InstallingBFB
                    })
                )
                && model::machine_update_module::AutomaticFirmwareUpdateReference::is_initiator(
                    &r.initiator,
                )
        })
    }));

    let first = host.dpu_n(0);
    let second = host.dpu_n(1);
    // Redfish installed the BFB on both classic DPUs. If discovery times out
    // after secure boot is disabled, retry that image without starting a PXE install.
    let discovery =
        host.new_dpus_reprovision_state(&[&ReprovisionState::WaitingForNetworkInstall; 2]);
    report_bmc_reset(&env, "DPU Warm Reset");
    env.run_machine_state_controller_iteration_until_state_matches(&host.id, 10, discovery.clone())
        .await;
    second.discovery_completed().await;
    first.reboot_completed().await;
    let mut config = (*env.config).clone();
    config.dpu_config.dpu_enable_secure_boot = false;
    let env = env.restart_with_config(config).await;
    let assert_installed_boot_on_retry = async |env: &TestEnv, state: &ManagedHostState| {
        let pending = first.db_machine(&env.pool).await;
        update_time_params(&env.pool, &pending, 1, None).await;
        let retry = env.redfish_sim.timepoint();
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        let actions = env
            .redfish_sim
            .actions_since(&retry)
            .for_host(&pending.bmc_addr().unwrap().ip().to_string());
        assert!(actions.contains(&RedfishSimAction::Power(SystemPowerControl::ForceRestart)));
        assert!(!actions.contains(&RedfishSimAction::BootOnce(libredfish::Boot::UefiHttp)));
        let retried = first.db_machine(&env.pool).await;
        assert_eq!(retried.current_state(), state);
        assert_eq!(retried.reprovision_requested, pending.reprovision_requested);
        assert!(
            retried.status.last_reboot_requested.unwrap().time
                > pending.status.last_reboot_requested.unwrap().time
        );
    };
    assert_installed_boot_on_retry(&env, &discovery).await;

    // Both agents registered an approved version during installation. Both BMCs
    // still report a different version when the controller resumes.
    let network = ReprovisionState::WaitingForNetworkConfig;
    let verify = host.new_dpus_reprovision_state(&[&ReprovisionState::VerifyFirmareVersions; 2]);
    let mut txn = env.db_txn().await;
    for id in [first.id, second.id] {
        update_nic_firmware_version(txn.as_mut(), &id, agent_version)
            .await
            .unwrap();
    }
    db::machine::update_state(&mut txn, &host.id, &verify)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    report_bmc_reset(&env, "DPU Warm Reset");
    let blocked = env
        .run_machine_state_controller_iteration_until_state_condition_with_requeue(
            &host.id,
            4,
            false,
            |machine| {
                matches!(&machine.controller_state_outcome,
            Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if [first.id, second.id]
                .iter().any(|id| reason.contains(&id.to_string()))
                && reason.contains(bmc_version) && reason.contains(agent_version))
            },
        )
        .await;
    assert_eq!(blocked, verify);
    for dpu in [&first, &second] {
        assert_eq!(
            dpu.db_machine(&env.pool)
                .await
                .reported_nic_firmware_version(),
            Some(agent_version)
        );
    }

    // After restart only the installed version is approved. Each DPU must
    // advance from its own live read without another agent registration.
    let mut config = (*env.config).clone();
    config.dpu_config.dpu_nic_firmware_update_versions = vec![bmc_version.into()];
    let recovered = env.restart_with_config(config).await;
    let both_verified = host.new_dpus_reprovision_state(&[&network; 2]);
    recovered
        .run_machine_state_controller_iteration_until_state_condition_with_requeue(
            &host.id,
            3,
            false,
            |machine| machine.current_state() == &both_verified,
        )
        .await;
    for dpu in [&first, &second] {
        assert_eq!(
            dpu.db_machine(&recovered.pool)
                .await
                .reported_nic_firmware_version(),
            Some(bmc_version)
        );
    }
    // After verification, only the second agent reports networking. The first
    // DPU's reachability retry must still boot its installed image.
    network_configured_with_health(&recovered, &second.id, None).await;
    assert_installed_boot_on_retry(&recovered, &both_verified).await;
    report_bmc_reset(&recovered, "DPU Warm Reset");
    let discovered = reboot_into_nic_maintenance(&recovered, &host).await;
    report_bmc_reset(&recovered, "Server reset.");
    let after = report_reserved_host_boot(&recovered, &host, &discovered).await;
    assert!(matches!(
        after.managed_state,
        ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { .. }
        }
    ));
    // The classic reservation now owns the NIC handoff. A fresh physical
    // report must let the same slot finish the update and return to allocation.
    let id = *host.id;
    inventory(&recovered, id, devices.clone()).await;
    recovered
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    report_lockdown(&recovered, id, &card, status(&card, false)).await;
    manager(&recovered).run_single_iteration().await.unwrap();
    let admitted = operation(&recovered, id).await;
    assert_eq!(admitted.targets.len(), 1);
    let segment = recovered.create_vpc_and_tenant_segment().await;
    Box::pin(finish_combined_update(
        &recovered,
        &host,
        &admitted,
        &[card],
        devices,
        segment,
    ))
    .await;
}

/// Reboot a reserved host and check that its remaining DPU alert cannot
/// authorize another manual reprovision.
///
/// # Arguments
/// * `env` - Controller and BMC simulator that own the current reprovision.
/// * `host` - Dual-DPU host whose verified peers reached network configuration.
async fn reboot_into_nic_maintenance(
    env: &TestEnv,
    host: &TestManagedHost,
) -> Box<ManagedHostStateSnapshot> {
    let id = *host.id;
    // Host boot repair is exercised independently. Run its actual terminal
    // reboot and check the gap between clearing DPU requests and NIC admission.
    let reboot = host.new_dpus_reprovision_state(&[&ReprovisionState::RebootHost; 2]);
    let mut txn = env.db_txn().await;
    db::machine::update_state(&mut txn, &id, &reboot)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let host_bmc = host.host().bmc_ip(&env.pool).await.unwrap().to_string();
    env.redfish_sim
        .set_power_state(&host_bmc, libredfish::PowerState::On);
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let discovered = host.snapshot(&mut env.db_reader()).await;
    assert_eq!(
        discovered.managed_state,
        ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: false
            },
        }
    );
    assert!(
        discovered
            .dpu_snapshots
            .iter()
            .all(|dpu| dpu.reprovision_requested.is_none())
    );
    assert!(
        db::nic_firmware::idle::in_progress(&env.pool)
            .await
            .unwrap()
            .contains(&id)
    );
    let marker = &discovered.host_snapshot.health_reports.merges[HOST_UPDATE_HEALTH_REPORT_SOURCE];
    assert!(marker.alerts.iter().any(|alert| {
        alert.target.as_deref() == Some(DPU_FIRMWARE_UPDATE_TARGET)
            && alert
                .classifications
                .contains(&health_report::HealthAlertClassification::suppress_external_alerting())
    }));
    // The previous DPU alert expires at NIC handoff. A request relying on
    // that alert alone would become impossible to cancel once Scout boots.
    let rejected = env
        .api
        .trigger_dpu_reprovisioning(Request::new(rpc::forge::DpuReprovisioningRequest {
            machine_id: Some(id.into()),
            mode: Mode::Set as i32,
            ..Default::default()
        }))
        .await
        .unwrap_err();
    assert_eq!(rejected.code(), Code::InvalidArgument);
    assert!(rejected.message().contains("HostUpdateInProgress"));
    assert!(
        host.dpu_db_machines(&env.pool)
            .await
            .iter()
            .all(|dpu| dpu.reprovision_requested.is_none())
    );

    discovered
}

/// Publish the terminal boot using the host's Scout identity. Check that
/// the controller retires the DPU hold only after that report.
///
/// # Arguments
/// * `env` - API and controller for this maintenance window.
/// * `host` - Host that received the terminal reboot.
/// * `discovered` - Persisted state before the host's authenticated callback.
async fn report_reserved_host_boot(
    env: &TestEnv,
    host: &TestManagedHost,
    discovered: &ManagedHostStateSnapshot,
) -> Box<ManagedHostStateSnapshot> {
    let id = *host.id;
    // Neither the unbound simulator nor another machine can supply the
    // host's callback while its reserved NIC check waits for this reboot.
    let report = rpc::forge::MachineRebootCompletedRequest {
        machine_id: Some(id.into()),
    };
    for (source, request) in [
        ("unbound", Request::new(report.clone())),
        (
            "attached DPU",
            authenticated(report.clone(), host.dpu().id.into()),
        ),
    ] {
        assert_eq!(
            env.api.reboot_completed(request).await.unwrap_err().code(),
            Code::PermissionDenied,
            "{source}"
        );
    }
    let waiting = machine(env, id).await;
    assert_eq!(waiting.current_state(), &discovered.managed_state);
    assert_eq!(
        waiting.status.last_reboot_time,
        discovered.host_snapshot.status.last_reboot_time
    );
    env.api
        .reboot_completed(authenticated(report, id.into()))
        .await
        .unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let after = host.snapshot(&mut env.db_reader()).await;
    let checking = &after.host_snapshot;
    assert!(
        !checking
            .health_reports
            .merges
            .contains_key(HOST_UPDATE_HEALTH_REPORT_SOURCE)
    );
    assert!(
        checking.status.last_reboot_time.unwrap()
            > discovered.host_snapshot.state.version.timestamp()
    );
    after
}

/// Two outdated DPUs and two outdated cards share one maintenance slot until
/// the host has rebooted, Scout has qualified the cards, and both writes complete.
#[crate::sqlx_test]
async fn automatic_dpf_and_nic_updates_retain_one_host_slot(pool: sqlx::PgPool) {
    Box::pin(async move {
        let outdated = Arc::new(Mutex::new(Vec::<OutdatedDpfDpu>::new()));
        let mut dpf = provisioning_mock_with_dpu_count(Arc::new(AtomicBool::new(true)), 2);
        let expected = Arc::clone(&outdated);
        dpf.expect_find_outdated_dpus_dpf()
            .returning(move || Ok(expected.lock().unwrap().clone()));
        dpf.expect_reprovision_dpu().returning(|_, _| Ok(()));

        let mut config = idle_config();
        config.dpf = dpf_config();
        config.power_manager_options.enabled = false;
        config
            .dpu_config
            .dpu_nic_firmware_reprovision_update_enabled = true;
        // Start with a normally provisioned DPF host and enable idle NIC policy once it is Ready.
        config.firmware_global.nic_firmware_updates_enabled = false;
        let initial = create_test_env_with_overrides(
            pool,
            TestEnvOverrides::with_config(config.clone()).with_dpf_sdk(Arc::new(dpf)),
        )
        .await;
        let mut host = create_managed_host_with_dpf_multi(&initial, 2).await;
        let id = *host.id;
        assert!(machine(&initial, id).await.config.dpf.used_for_ingestion);
        config.firmware_global.nic_firmware_updates_enabled = true;
        let env = initial.restart_with_config(config).await;
        host.api = env.api.clone();
        drop(initial);
        host.network_configured(&env).await;
        let first = fixtures::target();
        let second = NicFirmwareTarget {
            selector: NicFirmwareCardSelector::Mac("02:00:00:00:00:02".parse().unwrap()),
            pci_name: "0000:02:00.0".into(),
            ..first.clone()
        };
        let startup_cards = [first, second];
        let mut devices = select_outdated_nics(&env, &host, &startup_cards).await;
        *outdated.lock().unwrap() = host
            .dpu_ids
            .iter()
            .map(|id| OutdatedDpfDpu {
                dpu_machine_id: *id,
                target_source: "updated-bfb".into(),
            })
            .collect();
        manager(&env).run_single_iteration().await.unwrap();
        for dpu in host.dpu_db_machines(&env.pool).await {
            assert!(dpu.reprovision_requested.unwrap().started_at.is_none());
        }
        let reprovision = host.new_dpus_reprovision_state(
            &[&ReprovisionState::DpfStates {
                substate: DpfState::Reprovisioning,
            }; 2],
        );
        env.run_machine_state_controller_iteration_until_state_condition_with_requeue(
            &id,
            3,
            false,
            |machine| machine.current_state() == &reprovision,
        )
        .await;
        assert_eq!(
            saved_baseline(&env, id).await.idle_update,
            Some(NicFirmwareIdleUpdate::Started)
        );
        assert!(host.dpu_db_machines(&env.pool).await.iter().all(|dpu| {
            dpu.reprovision_requested
                .as_ref()
                .is_some_and(|request| request.started_at.is_some())
        }));

        // DPF reports the new BFB on both DPUs. Keep the manager at zero so any
        // subsequent NIC admission must reuse the host's existing reservation.
        outdated.lock().unwrap().clear();
        let mut config = (*env.config).clone();
        config
            .machine_updater
            .max_concurrent_machine_updates_absolute = Some(0);
        let meter = TestMeter::default();
        let draining = MachineUpdateManager::new(
            env.pool.clone(),
            Arc::new(config),
            meter.meter(),
            env.api.work_lock_manager_handle.clone(),
            env.api.dpf_sdk.clone(),
            env.api.instrumentation.clone(),
        );
        draining.run_single_iteration().await.unwrap();
        assert_eq!(
            meter
                .formatted_metric("carbide_machines_in_maintenance_count")
                .as_deref(),
            Some("1")
        );
        report_bmc_reset(&env, "DPU Warm Reset");
        let network =
            host.new_dpus_reprovision_state(&[&ReprovisionState::WaitingForNetworkConfig; 2]);
        env.run_machine_state_controller_iteration_until_state_condition_with_requeue(
            &id,
            20,
            false,
            |machine| machine.current_state() == &network,
        )
        .await;
        host.network_configured(&env).await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        assert_eq!(
            machine(&env, id).await.state.value,
            host.new_dpus_reprovision_state(&[&ReprovisionState::PrepareHostBootRepair; 2])
        );

        let before_reboot = env.redfish_sim.timepoint();
        let discovered = reboot_into_nic_maintenance(&env, &host).await;
        let segment = env.create_vpc_and_tenant_segment().await;
        let config = InstanceConfig::default_tenant_and_os()
            .network(single_interface_network_config(segment));
        let allocation = env
            .api
            .allocate_instance(
                InstanceAllocationRequest::builder(true)
                    .machine_id(host.host().id)
                    .config(config)
                    .tonic_request(),
            )
            .await
            .unwrap_err();
        assert_eq!(allocation.code(), Code::InvalidArgument);
        assert!(allocation.message().contains("Discovered"));

        // An independent operator hold can authorize a new Set during the reboot
        // and remains available for Clear when the controller retires its own alert.
        let operator_source = "operator-dpu-maintenance";
        let mut operator_hold =
            carbide_machine_controller::health_report::create_host_update_health_report(
                Some("admin-cli".into()),
                "scheduled DPU maintenance".into(),
                false,
            );
        operator_hold.source = operator_source.into();
        send_health_report_entry(
            &env,
            &id.into(),
            (operator_hold, health_report::HealthReportApplyMode::Merge),
        )
        .await;
        host.host()
            .trigger_dpu_reprovisioning(Mode::Set, false)
            .await;
        let queued = host.snapshot(&mut env.db_reader()).await;

        // The host BMC omits the reset event. Let the verifier exhaust both reads
        // before Scout reports the boot through its authenticated callback.
        env.redfish_sim.set_bmc_event_log(Vec::new());
        let terminal_reset = discovered
            .host_snapshot
            .status
            .last_reboot_requested
            .unwrap();
        let exhausted = MachineLastRebootRequested {
            restart_verified: Some(false),
            verification_attempts: Some(2),
            ..terminal_reset
        };
        let waiting_for_scout = env
            .run_machine_state_controller_iteration_until_state_condition_with_requeue(
                &id,
                3,
                false,
                |machine| machine.status.last_reboot_requested == Some(exhausted),
            )
            .await;
        assert_eq!(waiting_for_scout, discovered.managed_state);
        let after = report_reserved_host_boot(&env, &host, &discovered).await;
        let checking = &after.host_snapshot;
        let ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } = checking.current_state()
        else {
            panic!("combined reservation must request post-reboot inventory")
        };
        assert_eq!(
            checking.status.last_reboot_requested,
            Some(MachineLastRebootRequested {
                restart_verified: None,
                verification_attempts: Some(0),
                ..terminal_reset
            })
        );
        let actions = env.redfish_sim.actions_since(&before_reboot).for_host(
            &discovered
                .host_snapshot
                .bmc_addr()
                .unwrap()
                .ip()
                .to_string(),
        );
        let power: Vec<_> = actions
            .into_iter()
            .filter(|action| {
                matches!(
                    action,
                    RedfishSimAction::Power(_) | RedfishSimAction::PowerFailed(_)
                )
            })
            .collect();
        assert_eq!(
            power,
            [RedfishSimAction::Power(SystemPowerControl::ForceRestart)]
        );
        // The handoff leaves the later request and its operator hold intact.
        assert_eq!(
            checking.health_reports.merges[operator_source],
            queued.host_snapshot.health_reports.merges[operator_source]
        );
        assert_eq!(queued.dpu_snapshots.len(), host.dpu_ids.len());
        assert_eq!(after.dpu_snapshots.len(), queued.dpu_snapshots.len());
        for before in &queued.dpu_snapshots {
            let current = after
                .dpu_snapshots
                .iter()
                .find(|dpu| dpu.id == before.id)
                .unwrap();
            assert!(
                before
                    .reprovision_requested
                    .as_ref()
                    .unwrap()
                    .started_at
                    .is_none()
            );
            assert_eq!(current.reprovision_requested, before.reprovision_requested);
        }
        host.host()
            .trigger_dpu_reprovisioning(Mode::Clear, false)
            .await;
        assert!(
            host.dpu_db_machines(&env.pool)
                .await
                .iter()
                .all(|dpu| dpu.reprovision_requested.is_none())
        );
        remove_health_report_entry(&env, &id.into(), operator_source.into()).await;

        assert!(preparation.current_inventory(&checking.status).is_none());
        assert!(matches!(
            action_with_site_cache_support(&env, id, true).await,
            fac::Action::MlxDeviceInfoReport(_)
        ));
        let (scout, contact) =
            sqlx::query_as::<_, (sqlx::types::Json<IdleFirmwareScout>, chrono::DateTime<Utc>)>(
                "SELECT nic_firmware_scout, last_scout_contact_time FROM machines WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
        assert!(scout.site_cache_supported && scout.last_seen > preparation.requested_at);
        assert_eq!(scout.last_seen, contact);
        draining.run_single_iteration().await.unwrap();
        let waiting = machine(&env, id).await.state;
        assert_eq!(waiting.version, checking.state.version);
        assert_eq!(waiting.value, checking.state.value);
        // Scout now sees a different second NIC. The old PCI function must never
        // receive a handout, and the newly reported card must complete its update.
        let [first, previous] = startup_cards;
        let old_device = devices
            .iter_mut()
            .find(|row| row.pci_name == previous.pci_name)
            .unwrap();
        let replacement = NicFirmwareTarget {
            selector: NicFirmwareCardSelector::Mac("02:00:00:00:00:03".parse().unwrap()),
            pci_name: "0000:03:00.0".into(),
            ..previous
        };
        *old_device = outdated_device(&replacement);
        let cards = [first, replacement];
        inventory(&env, id, devices.clone()).await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        for card in &cards {
            report_lockdown(&env, id, card, status(card, false)).await;
        }
        draining.run_single_iteration().await.unwrap();
        let admitted = operation(&env, id).await;
        assert_eq!(admitted.targets.len(), cards.len());
        for card in &cards {
            let guid = NicFirmwareCardSelector::Guid(device(card).base_guid.unwrap());
            assert!(
                admitted
                    .targets
                    .iter()
                    .any(|target| target.pci_name == card.pci_name && target.selector == guid),
                "expected post-reboot target {guid:?} at {}",
                card.pci_name
            );
        }
        assert_eq!(
            meter
                .formatted_metric("carbide_machines_in_maintenance_count")
                .as_deref(),
            Some("1")
        );
        Box::pin(finish_combined_update(
            &env, &host, &admitted, &cards, devices, segment,
        ))
        .await;
    })
    .await;
}

/// Complete the admitted cards and allocate the host after a normal updater pass.
///
/// # Arguments
/// * `env` - The running Core that serves Scout reports for the reserved host.
/// * `host` - The same dual-DPU host whose terminal reboot cleared both requests.
/// * `admitted` - The manager's saved operation, in its actual execution order.
/// * `cards` - Physical card identities used for the Scout reports.
/// * `devices` - The complete pre-update inventory, including the attached DPUs.
/// * `segment` - Tenant network used to allocate the host after maintenance.
async fn finish_combined_update(
    env: &TestEnv,
    host: &TestManagedHost,
    admitted: &NicFirmwareOperation,
    cards: &[NicFirmwareTarget],
    mut devices: Vec<pb::MlxDeviceInfo>,
    segment: NetworkSegmentId,
) {
    let id = *host.id;
    let cards_in_order = admitted.targets.iter().map(|target| {
        cards
            .iter()
            .find(|card| card.pci_name == target.pci_name)
            .unwrap()
    });
    for (target, card) in admitted.targets.iter().zip(cards_in_order.clone()) {
        publish(
            env,
            id,
            missing(admitted, target, "combined-update-supervisor"),
        )
        .await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        report_lockdown(env, id, card, status(card, false)).await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        let fac::Action::MlxAction(handout) = action(env, id).await else {
            panic!("expected a firmware handout for {}", target.pci_name);
        };
        let [handed_out] = handout.device_actions.as_slice() else {
            panic!("expected one device per firmware handout");
        };
        assert_eq!(handed_out.pci_name, target.pci_name);
        assert!(matches!(
            &handed_out.command,
            Some(fac::mlx_device_action::Command::UpdateFirmware(update))
                if update.operation_id == admitted.operation_id
        ));
        publish(
            env,
            id,
            observation(
                admitted,
                target,
                FirmwareResult::Receipt(complete(admitted, target).into()),
            ),
        )
        .await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        let row = devices
            .iter_mut()
            .find(|row| row.pci_name == card.pci_name)
            .unwrap();
        *row = device(card);
    }
    inventory(env, id, devices.clone()).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    for card in cards_in_order {
        report_lockdown(env, id, card, status(card, false)).await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
    }
    assert!(matches!(
        machine(env, id).await.state.value,
        ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForPlatformConfiguration { .. }
        }
    ));
    assert_eq!(
        saved_baseline(env, id).await.idle_update,
        Some(NicFirmwareIdleUpdate::Started)
    );

    // idle_lifecycle drives platform setup and rediscovery. Resume at its Discovered
    // exit with both approvals still saved, then let this controller release the slot.
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: false,
            },
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    host.host().reboot_completed().await;
    env.run_machine_state_controller_iteration_until_state_condition(&id, 5, |machine| {
        matches!(
            machine.current_state(),
            ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware { .. }
            }
        )
    })
    .await;
    inventory(env, id, devices).await;
    env.run_machine_state_controller_iteration_until_state_matches(&id, 5, ManagedHostState::Ready)
        .await;
    let saved = saved_baseline(env, id).await;
    assert!(saved.idle_update.is_none());
    assert_eq!(saved.cards.len(), cards.len());

    // Allocation is possible only after the reservation and DPU maintenance alert clear.
    assert_eq!(
        env.config
            .machine_updater
            .max_concurrent_machine_updates_absolute,
        Some(1)
    );
    manager(env).run_single_iteration().await.unwrap();
    assert!(
        db::nic_firmware::idle::in_progress(&env.pool)
            .await
            .unwrap()
            .is_empty()
    );
    let ready = host.snapshot(&mut env.db_reader()).await;
    assert!(
        ready
            .dpu_snapshots
            .iter()
            .all(|dpu| dpu.reprovision_requested.is_none())
    );
    assert!(
        !ready
            .host_snapshot
            .health_reports
            .merges
            .contains_key(HOST_UPDATE_HEALTH_REPORT_SOURCE)
    );
    let tenant = allocate_owner(env, host, segment).await;
    assert_eq!(
        db::instance::find_id_by_machine_id(&env.pool, &id.into())
            .await
            .unwrap(),
        Some(tenant.id())
    );
}
