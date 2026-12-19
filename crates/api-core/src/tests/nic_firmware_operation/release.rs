// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Instance release checks the current firmware selection after ordinary cleanup.

use carbide_machine_controller::config::firmware_global::NicFirmwarePlatform;
use carbide_utils::test_support::test_meter::TestMeter;
use model::hardware_info::HardwareInfo;
use model::machine::nic_firmware::NicFirmwareExecutionOptions;
use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
use model::machine::{
    AttestationMode, MachineValidatingState, SpdmMeasuringState, ValidationState,
};
use model::test_support::ManagedHostConfig;
use rpc::forge;

use super::*;
use crate::machine_update_manager::MachineUpdateManager;
use crate::test_support::fixture_config::FixtureDefault as _;
use crate::tests::common::api_fixtures::create_managed_host_with_config;

/// Qualify this fixture's NIC independently of the host and DPU firmware updaters.
///
/// # Arguments
/// * `pool` - The test database shared by the API and controller.
/// * `enabled` - Whether new NIC updates may start during ingestion or release.
async fn release_environment(pool: sqlx::PgPool, enabled: bool) -> TestEnv {
    let card = fixtures::target();
    let dmi = HardwareInfo::from(&ManagedHostConfig::default())
        .dmi_data
        .unwrap();
    let mut config = get_config();
    // The instance fixture asserts its ordinary DPA provisioning states. Retain
    // that configuration while excluding managed DPUs from generic NIC updates.
    config.firmware_global.autoupdate = false;
    // Only NIC firmware is selected here. A queued host reprovision must still
    // run its normal no-image check and completion, without uploading a UEFI image.
    config.host_models.clear();
    config
        .dpu_config
        .dpu_nic_firmware_reprovision_update_enabled = false;
    config
        .machine_updater
        .max_concurrent_machine_updates_absolute = Some(1);
    config
        .machine_updater
        .max_concurrent_machine_updates_percent = None;
    config.firmware_global.nic_firmware_updates_enabled = enabled;
    config.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::Direct;
    config.firmware_global.nic_firmware_platforms = vec![NicFirmwarePlatform {
        sys_vendor: dmi.sys_vendor,
        product_name: dmi.product_name,
        part_number: card.resolution.entry.firmware.part_number,
        psid: card.resolution.entry.firmware.psid,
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
    create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await
}

/// Release must finish teardown before the manager selects the live profile revision,
/// then verify that revision again after the existing platform rediscovery flow.
#[crate::sqlx_test]
async fn release_applies_current_selected_firmware_before_ready(pool: sqlx::PgPool) {
    Box::pin(release_with_changed_firmware(pool)).await;
}

/// Keep the large nested fixture futures on the heap to stay within libtest's thread stack.
///
/// # Arguments
/// * `pool` - The test database used throughout allocation, release and firmware work.
async fn release_with_changed_firmware(pool: sqlx::PgPool) {
    let env = release_environment(pool, true).await;
    let mut card = fixtures::target();
    let original = env
        .api
        .create_nic_firmware_profile(Request::new(forge::CreateNicFirmwareProfileRequest {
            id: "release-baseline".into(),
            config: Some(forge::NicFirmwareProfileConfig {
                entries: vec![card.resolution.entry.clone().into()],
            }),
        }))
        .await
        .unwrap()
        .into_inner()
        .profile
        .unwrap();
    env.api
        .set_nic_firmware_site_selection(Request::new(forge::SetNicFirmwareSiteSelectionRequest {
            hardware: Some(forge::NicFirmwareHardware {
                part_number: card.resolution.entry.firmware.part_number.clone(),
                psid: card.resolution.entry.firmware.psid.clone(),
            }),
            action: Some(
                forge::set_nic_firmware_site_selection_request::Action::ProfileId(
                    original.id.clone(),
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
    let installed = device(&card);
    let dpu = pb::MlxDeviceInfo {
        pci_name: "0000:fe:00.0".into(),
        base_mac: machine(&env, id)
            .await
            .status
            .interfaces
            .iter()
            .find(|interface| interface.attached_dpu_machine_id.is_some())
            .unwrap()
            .mac_address
            .to_string(),
        base_guid: None,
        device_type: "BlueField".into(),
        ..installed.clone()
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
    inventory(&env, id, vec![installed.clone(), dpu.clone()]).await;
    env.run_machine_state_controller_iteration_until_state_matches(&id, 5, ManagedHostState::Ready)
        .await;
    let previous = saved_baseline(&env, id).await;
    assert_eq!(previous.cards.len(), 1);
    assert_eq!(previous.cards[0].firmware, card.resolution.entry.firmware);
    assert_eq!(previous.initial_preparation, None);

    // The tenant gets the already-current card before its ordinary release.
    let segment = env.create_vpc_and_tenant_segment().await;
    let instance = host
        .instance_builer(&env)
        .single_interface_network_config(segment)
        .build()
        .await;
    // Release wins before the queued host and DPU updates run. The ordinary
    // Assigned handler still marks both requests started while entering deletion.
    host.mark_machine_for_updates().await;
    host.host()
        .trigger_dpu_reprovisioning(forge::dpu_reprovisioning_request::Mode::Set, false)
        .await;
    assert!(
        host.dpu()
            .db_machine(&env.pool)
            .await
            .reprovision_requested
            .unwrap()
            .started_at
            .is_none()
    );
    env.api
        .trigger_host_reprovisioning(Request::new(forge::HostReprovisioningRequest {
            machine_id: Some(host.id),
            mode: forge::host_reprovisioning_request::Mode::Set.into(),
            initiator: forge::UpdateInitiator::AdminCli.into(),
        }))
        .await
        .unwrap();
    assert!(
        machine(&env, id)
            .await
            .host_reprovision_requested
            .unwrap()
            .started_at
            .is_none()
    );
    env.api
        .release_instance(Request::new(forge::InstanceReleaseRequest {
            id: Some(instance.id),
            ..Default::default()
        }))
        .await
        .unwrap();
    env.run_machine_state_controller_iteration_until_state_matches(
        &id,
        8,
        ManagedHostState::Assigned {
            instance_state: InstanceState::HostPlatformConfiguration {
                platform_config_state:
                    model::machine::HostPlatformConfigurationState::CheckHostConfig,
            },
        },
    )
    .await;
    assert!(
        machine(&env, id)
            .await
            .host_reprovision_requested
            .unwrap()
            .started_at
            .is_some()
    );
    assert!(
        host.dpu()
            .db_machine(&env.pool)
            .await
            .reprovision_requested
            .unwrap()
            .started_at
            .is_some()
    );
    host.network_configured(&env).await;
    env.run_machine_state_controller_iteration_until_state_matches(
        &id,
        2,
        ManagedHostState::Assigned {
            instance_state: InstanceState::WaitingForDpusToUp,
        },
    )
    .await;
    host.network_configured(&env).await;
    env.run_machine_state_controller_iteration_until_state_condition(&id, 2, |m| {
        matches!(
            m.current_state(),
            ManagedHostState::Assigned {
                instance_state: InstanceState::BootingWithDiscoveryImage { .. }
            }
        )
    })
    .await;
    host.host().reboot_completed().await;
    env.run_machine_state_controller_iteration_until_state_matches(
        &id,
        2,
        ManagedHostState::Assigned {
            instance_state: InstanceState::WaitingForNetworkReconfig,
        },
    )
    .await;
    host.network_configured(&env).await;
    env.run_ib_fabric_monitor_iteration().await;
    env.run_ib_fabric_monitor_iteration().await;
    env.run_machine_state_controller_iteration_until_state_matches(
        &id,
        6,
        ManagedHostState::WaitingForCleanup {
            cleanup_state: CleanupState::HostCleanup {
                boss_controller_id: None,
            },
            cleanup_context: CleanupContext::Deprovision,
        },
    )
    .await;
    let enrolled = saved_baseline(&env, id).await;
    assert_eq!(
        enrolled.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying {
            cards: Vec::new(),
            submitted: Vec::new()
        })
    );
    assert_eq!(enrolled.cards, previous.cards);

    // Enrollment does not freeze the image. A policy edit during cleanup must
    // be the revision that the manager selects after fresh inventory.
    card.resolution.entry.firmware.version = "2.0.0".into();
    card.resolution.entry.image.url = "https://firmware.example.test/release.bin".parse().unwrap();
    card.resolution.entry.image.sha256 = "cd".repeat(32);
    let selected = env
        .api
        .update_nic_firmware_profile(Request::new(forge::UpdateNicFirmwareProfileRequest {
            id: original.id,
            config: Some(forge::NicFirmwareProfileConfig {
                entries: vec![card.resolution.entry.clone().into()],
            }),
            if_version_match: Some(original.version),
        }))
        .await
        .unwrap()
        .into_inner()
        .profile
        .unwrap();

    // Cleanup and validation retain their normal order before NIC selection runs.
    host.host().reboot_completed().await;
    env.api
        .cleanup_machine_completed(Request::new(forge::MachineCleanupInfo {
            machine_id: Some(id.into()),
            ..Default::default()
        }))
        .await
        .unwrap();
    env.run_machine_state_controller_iteration_until_state_condition(&id, 3, |m| {
        matches!(
            m.current_state(),
            ManagedHostState::Validation {
                validation_state: ValidationState::MachineValidation {
                    machine_validation: MachineValidatingState::MachineValidating { .. }
                }
            }
        )
    })
    .await;
    host.machine_validation_completed().await;
    env.run_machine_state_controller_iteration_until_state_matches(
        &id,
        3,
        ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: false,
            },
        },
    )
    .await;
    host.host().reboot_completed().await;
    // Resume the already-started host update directly. A temporary Ready state
    // would expose the host for allocation; NIC checking would deadlock on it.
    for _ in 0..5 {
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        let current = machine(&env, id).await;
        assert!(!matches!(
            current.current_state(),
            ManagedHostState::Ready
                | ManagedHostState::HostInit {
                    machine_state: MachineState::CheckingNicFirmware { .. }
                }
        ));
        if matches!(
            current.current_state(),
            ManagedHostState::HostReprovision { .. }
        ) {
            break;
        }
    }
    assert!(matches!(
        machine(&env, id).await.current_state(),
        ManagedHostState::HostReprovision { .. }
    ));
    assert_eq!(
        saved_baseline(&env, id).await.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying {
            cards: Vec::new(),
            submitted: Vec::new()
        })
    );
    // The fixture has no host firmware image to apply. Its normal completion
    // retires that request, leaving Ready to resume the started DPU request.
    env.run_machine_state_controller_iteration_until_state_matches(&id, 5, ManagedHostState::Ready)
        .await;
    assert!(machine(&env, id).await.host_reprovision_requested.is_none());
    let mut txn = env.db_txn().await;
    let ready = host.snapshot(&mut txn).await;
    txn.rollback().await.unwrap();
    assert_eq!(
        ready.is_usable_as_instance(true),
        Err(model::machine::NotAllocatableReason::DpuReprovisioningStarted),
        "even bypassing health alerts must not allocate this Ready host"
    );
    assert_eq!(
        saved_baseline(&env, id).await.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying {
            cards: Vec::new(),
            submitted: Vec::new()
        })
    );
    // Record the selected NIC before the previously started DPU resumes.
    // Release still owns the check when the host returns after reprovision.
    inventory(&env, id, vec![installed.clone(), dpu.clone()]).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_eq!(saved_baseline(&env, id).await.idle_update, None);
    let reprovisioning = machine(&env, id).await;
    let ManagedHostState::DPUReprovision { dpu_states } = reprovisioning.current_state() else {
        panic!("Ready must resume the existing DPU request before NIC checking")
    };
    assert!(
        dpu_states
            .states
            .get(&host.dpu_ids[0])
            .is_some_and(|state| !matches!(
                state,
                model::machine::ReprovisionState::NotUnderReprovision
            ))
    );
    assert!(
        host.dpu()
            .db_machine(&env.pool)
            .await
            .reprovision_requested
            .unwrap()
            .started_at
            .is_some()
    );

    // DPU installation has its own integration tests. Enter its terminal reboot
    // and let the real handler clear the request and return to host discovery.
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        &mut txn,
        &id,
        &host.new_dpu_reprovision_state(model::machine::ReprovisionState::RebootHost),
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(
        host.dpu()
            .db_machine(&env.pool)
            .await
            .reprovision_requested
            .is_none()
    );
    // The operator's allocation hold was required to request reprovisioning.
    // Retire it after that request finishes; the NIC check still keeps the host busy.
    remove_health_report_entry(&env, &id.into(), "host-update".into()).await;
    assert!(matches!(
        machine(&env, id).await.current_state(),
        ManagedHostState::HostInit {
            machine_state: MachineState::Discovered { .. }
        }
    ));
    assert_eq!(
        saved_baseline(&env, id).await.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying {
            cards: Vec::new(),
            submitted: Vec::new()
        })
    );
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
    assert!(
        env.find_instances(vec![instance.id])
            .await
            .instances
            .is_empty()
    );
    inventory(&env, id, vec![installed.clone(), dpu.clone()]).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    // Without an enrolled lockdown key the release check must keep the host unavailable.
    report_lockdown(&env, id, &card, status(&card, true)).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(machine(&env, id).await.current_state(),
        ManagedHostState::HostInit { machine_state: MachineState::CheckingNicFirmware { preparation } }
            if preparation.diagnostic.as_deref() == Some("locked NIC has no enrolled lockdown key version")));
    assert_eq!(saved_baseline(&env, id).await.idle_update, None);

    // A replacement collection and unlocked readback allow release to continue.
    inventory(&env, id, vec![installed, dpu.clone()]).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    report_lockdown(&env, id, &card, status(&card, false)).await;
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
    let [target] = admitted.targets.as_slice() else {
        panic!("only the selected host NIC is updated")
    };
    assert_eq!(target.resolution.profile_id.to_string(), selected.id);
    assert_eq!(
        target.resolution.profile_version.to_string(),
        selected.version
    );
    assert_eq!(target.resolution.entry, card.resolution.entry);
    assert!(matches!(
        admitted.purpose,
        NicFirmwarePurpose::Baseline {
            continuation: NicFirmwareBaselineContinuation::InitialPreparation { .. }
        }
    ));

    // Use one successful supervisor receipt; the generic suite covers the error matrix.
    assert!(matches!(
        command(action(&env, id).await),
        fac::mlx_device_action::Command::ObserveFirmwareUpdate(_)
    ));
    publish(&env, id, missing(&admitted, target, "release-helper")).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    report_lockdown(&env, id, &card, status(&card, false)).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        command(action(&env, id).await),
        fac::mlx_device_action::Command::UpdateFirmware(_)
    ));
    publish(
        &env,
        id,
        observation(
            &admitted,
            target,
            FirmwareResult::Receipt(complete(&admitted, target).into()),
        ),
    )
    .await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    inventory(&env, id, vec![device(&card), dpu.clone()]).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    report_lockdown(&env, id, &card, status(&card, false)).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        machine(&env, id).await.current_state(),
        ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForPlatformConfiguration { .. }
        }
    ));
    let verified = saved_baseline(&env, id).await;
    assert_eq!(verified.cards[0].image, card.resolution.entry.image);
    assert!(verified.writes.is_empty());
    assert!(matches!(
        verified.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying { .. })
    ));

    // Reuse ordinary platform setup and fresh discovery after activation.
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
        action(&env, id).await,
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
    env.run_machine_state_controller_iteration_until_state_condition(&id, 5, |m| {
        matches!(
            m.current_state(),
            ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware { .. }
            }
        )
    })
    .await;
    inventory(&env, id, vec![device(&card), dpu]).await;
    env.run_machine_state_controller_iteration_until_state_matches(&id, 5, ManagedHostState::Ready)
        .await;
    let ready = saved_baseline(&env, id).await;
    assert_eq!(ready.initial_preparation, None);
    assert_eq!(ready.cards.len(), 1);
    assert_eq!(ready.cards[0].firmware, card.resolution.entry.firmware);
    assert_eq!(ready.cards[0].image, card.resolution.entry.image);
    assert!(ready.writes.is_empty());
}

/// A disabled rollout preserves ordinary release when no earlier NIC write is due.
#[crate::sqlx_test]
async fn release_without_prior_writes_stays_unenrolled_when_disabled(pool: sqlx::PgPool) {
    let env = release_environment(pool, false).await;
    let host = create_managed_host(&env).await;
    let id = *host.id;
    let approved = NicFirmwareBaseline {
        cards: vec![fixtures::verified_card("already-verified", "ConnectX")],
        ..Default::default()
    };
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| *baseline = approved.clone())
        .await
        .unwrap();
    // Enter the final measurement step; SPDM is disabled in this fixture.
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::PostAssignedMeasuring {
            attestation_mode: AttestationMode::SpdmAttestation {
                spdm_measuring_state: SpdmMeasuringState::TriggerMeasurements,
            },
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        machine(&env, id).await.current_state(),
        ManagedHostState::WaitingForCleanup {
            cleanup_context: CleanupContext::Deprovision,
            ..
        }
    ));
    assert_eq!(saved_baseline(&env, id).await, approved);
}

/// Absent policy cannot approve a card whose historical firmware may have changed.
/// Turning off new updates must preserve the same release obligation.
#[crate::sqlx_test]
async fn release_retains_changed_cards_without_a_selected_profile(pool: sqlx::PgPool) {
    let disabled = release_environment(pool, false).await;
    let mut config = (*disabled.config).clone();
    config.firmware_global.nic_firmware_updates_enabled = true;
    let enabled = create_test_env_with_overrides(
        disabled.pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..TestEnvOverrides::no_network_segments()
        },
    )
    .await;
    for (scenario, enrollment, env, has_approval, write_after_enrollment, diagnostic) in [
        // Absent policy must not authorize replay of the old approved image.
        (
            "policy absent",
            &enabled,
            &enabled,
            true,
            false,
            "waiting for fresh inventory of the previously qualified NICs",
        ),
        // An unapproved write must survive release even with updates disabled.
        (
            "policy absent and unapproved write with updates disabled",
            &disabled,
            &disabled,
            false,
            false,
            "waiting for verification of previously updated NICs",
        ),
        // A resumed host update can write a CX7 after release enrolled an empty check.
        (
            "CX7 write after enrollment with policy absent",
            &enabled,
            &enabled,
            true,
            true,
            "waiting for fresh inventory of the previously qualified NICs",
        ),
        // Disablement must retain release enrollment before a resumed update writes a NIC.
        (
            "updates disabled before resumed host reprovision writes a CX7",
            &enabled,
            &disabled,
            true,
            true,
            "waiting for verification of previously updated NICs",
        ),
    ] {
        let host = create_managed_host(&disabled).await;
        let id = *host.id;
        let target = fixtures::target();
        let reported = pb::MlxDeviceInfo {
            device_type: "ConnectX-7".into(),
            ..device(&target)
        };
        let mut approval =
            fixtures::verified_card(reported.base_guid.as_deref().unwrap(), "ConnectX-7");
        approval.base_mac = Some(reported.base_mac.parse().unwrap());
        let mut expected = NicFirmwareBaseline {
            cards: if has_approval {
                vec![approval.clone()]
            } else {
                Vec::new()
            },
            ..Default::default()
        };
        if !write_after_enrollment {
            expected.record_submission("tenant-write", &approval.identity, &approval.firmware, &[]);
        }
        let unselected = machine(env, id).await;
        assert!(
            unselected.config.nic_firmware_profile_id.is_none(),
            "{scenario}"
        );
        assert!(
            unselected.config.nic_firmware_card_selections.is_empty(),
            "{scenario}"
        );
        assert!(
            db::nic_firmware::find_site_selections(&env.pool)
                .await
                .unwrap()
                .is_empty(),
            "{scenario}"
        );
        let mut txn = env.db_txn().await;
        db::nic_firmware::baseline::update(&mut txn, id, |baseline| *baseline = expected.clone())
            .await
            .unwrap();
        db::machine::update_state(
            &mut txn,
            &id,
            &ManagedHostState::PostAssignedMeasuring {
                attestation_mode: AttestationMode::SpdmAttestation {
                    spdm_measuring_state: SpdmMeasuringState::TriggerMeasurements,
                },
            },
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        enrollment
            .run_machine_state_controller_iteration_without_requeue()
            .await;
        expected.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
            cards: if write_after_enrollment {
                Vec::new()
            } else {
                vec![approval.identity.clone()]
            },
            submitted: Vec::new(),
        });
        assert_eq!(
            saved_baseline(env, id).await,
            expected,
            "{scenario}: enrollment must reflect only the writes already recorded"
        );
        assert!(
            matches!(
                machine(env, id).await.current_state(),
                ManagedHostState::WaitingForCleanup {
                    cleanup_context: CleanupContext::Deprovision,
                    ..
                }
            ),
            "{scenario}"
        );

        // Cleanup's BOM refresh still needs ordinary Discovery, even though the
        // earlier write has enrolled this host for a later firmware check.
        let mut txn = env.db_txn().await;
        db::machine::update_state(
            &mut txn,
            &id,
            &ManagedHostState::BomValidating {
                bom_validating_state: model::machine::BomValidating::UpdatingInventory(
                    model::machine::BomValidatingContext {
                        machine_validation_context: Some(
                            model::machine::MachineValidationContext::Cleanup,
                        ),
                        ..Default::default()
                    },
                ),
            },
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        assert!(
            matches!(action(env, id).await, fac::Action::Discovery(_)),
            "{scenario}"
        );
        assert_eq!(
            saved_baseline(env, id).await,
            expected,
            "{scenario}: BOM discovery preserves the NIC obligation"
        );

        let write_during_reprovision =
            write_after_enrollment && !env.config.firmware_global.nic_firmware_updates_enabled;
        if write_during_reprovision {
            // The public release story proves how deletion starts this request.
            // Here the switch is off before any write; exercise the transition
            // that must preserve enrollment while resuming that earlier request.
            let mut txn = env.db_txn().await;
            db::host_machine_update::trigger_host_reprovisioning_request(&mut txn, "AdminCli", &id)
                .await
                .unwrap();
            db::machine::update_host_reprovision_start_time(&id, txn.as_mut())
                .await
                .unwrap();
            db::machine::update_state(
                &mut txn,
                &id,
                &ManagedHostState::HostInit {
                    machine_state: MachineState::Discovered {
                        skip_reboot_wait: true,
                    },
                },
            )
            .await
            .unwrap();
            txn.commit().await.unwrap();
            for _ in 0..5 {
                env.run_machine_state_controller_iteration_without_requeue()
                    .await;
                let resumed = machine(env, id).await;
                assert!(
                    !matches!(resumed.current_state(), ManagedHostState::Ready),
                    "{scenario}: resume before becoming available"
                );
                if matches!(
                    resumed.current_state(),
                    ManagedHostState::HostReprovision { .. }
                ) {
                    break;
                }
            }
            assert!(
                matches!(
                    machine(env, id).await.current_state(),
                    ManagedHostState::HostReprovision { .. }
                ),
                "{scenario}"
            );
            assert_eq!(
                saved_baseline(env, id).await,
                expected,
                "{scenario}: disablement must preserve empty release enrollment before the write"
            );
        }

        if write_after_enrollment {
            // The legacy host-firmware path records its write independently of the
            // earlier release transition. Exercise that same baseline mutation.
            let mut txn = env.db_txn().await;
            db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
                baseline.record_cx7_write()
            })
            .await
            .unwrap();
            txn.commit().await.unwrap();
            expected.record_cx7_write();
            let written = saved_baseline(env, id).await;
            assert_eq!(written.writes, expected.writes, "{scenario}");
            assert_eq!(
                written.writes.len(),
                1,
                "{scenario}: the legacy writer must record the card"
            );
            assert_eq!(written.writes[0].identity, approval.identity, "{scenario}");
            assert_eq!(
                written.initial_preparation,
                Some(InitialNicFirmwareStage::Requalifying {
                    cards: vec![approval.identity.clone()],
                    submitted: Vec::new(),
                }),
                "{scenario}: the writer must attach this card to the saved release check"
            );
        }
        if write_during_reprovision {
            // No host image is selected, so the real completion clears this
            // request and resumes the NIC check without altering the saved write.
            env.run_machine_state_controller_iteration_until_state_condition(&id, 5, |m| {
                matches!(
                    m.current_state(),
                    ManagedHostState::HostInit {
                        machine_state: MachineState::CheckingNicFirmware { .. }
                    }
                )
            })
            .await;
            assert!(
                machine(env, id).await.host_reprovision_requested.is_none(),
                "{scenario}"
            );
        }

        // Skip the cleanup fixture here: the public release test proves its wiring.
        // Even a fresh report of the old version cannot settle the saved write.
        if !write_during_reprovision {
            let mut txn = env.db_txn().await;
            db::machine::update_state(
                &mut txn,
                &id,
                &ManagedHostState::HostInit {
                    machine_state: MachineState::Discovered {
                        skip_reboot_wait: true,
                    },
                },
            )
            .await
            .unwrap();
            txn.commit().await.unwrap();
        }
        env.run_machine_state_controller_iteration_until_state_condition(&id, 5, |m| {
            matches!(
                m.current_state(),
                ManagedHostState::HostInit {
                    machine_state: MachineState::CheckingNicFirmware { .. }
                }
            )
        })
        .await;
        let dpu = pb::MlxDeviceInfo {
            pci_name: "0000:fe:00.0".into(),
            base_mac: machine(env, id)
                .await
                .status
                .interfaces
                .iter()
                .find(|interface| interface.attached_dpu_machine_id.is_some())
                .unwrap()
                .mac_address
                .to_string(),
            base_guid: None,
            device_type: "BlueField".into(),
            ..reported.clone()
        };
        let collected_at = inventory(env, id, vec![reported, dpu]).await;
        let fresh = machine(env, id).await;
        let ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } = fresh.current_state()
        else {
            panic!("{scenario}: the fresh report must answer the saved check")
        };
        let persisted_report = preparation
            .current_inventory(&fresh.status)
            .expect("inventory must meet the saved freshness cutoff");
        assert_eq!(persisted_report.observed_at, collected_at, "{scenario}");
        assert!(
            persisted_report.received_at.unwrap() >= collected_at,
            "{scenario}"
        );
        assert_eq!(
            persisted_report.devices[0].fw_version_current.as_deref(),
            Some(approval.firmware.version.as_str()),
            "{scenario}"
        );
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        let waiting = machine(env, id).await;
        let ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } = waiting.current_state()
        else {
            panic!("{scenario}: the historical image must not become an implicit selection")
        };
        assert!(preparation.targets.is_empty(), "{scenario}");
        assert_eq!(
            preparation.diagnostic.as_deref(),
            Some(diagnostic),
            "{scenario}"
        );
        let retained = saved_baseline(env, id).await;
        assert_eq!(
            retained.cards, expected.cards,
            "{scenario}: checking must not rewrite approvals"
        );
        assert_eq!(
            retained.writes, expected.writes,
            "{scenario}: checking must preserve the unresolved write"
        );
        assert_eq!(retained.restoring, expected.restoring, "{scenario}");
        assert_eq!(
            retained.initial_preparation,
            Some(InitialNicFirmwareStage::Requalifying {
                cards: vec![approval.identity],
                submitted: Vec::new(),
            }),
            "{scenario}: the readiness check must retain this exact card"
        );
    }
}

/// A waived release attestation resumes cleanup with the same NIC enrollment as success.
#[crate::sqlx_test]
async fn release_enrolls_firmware_after_spdm_failure_is_waived(pool: sqlx::PgPool) {
    let original = release_environment(pool, false).await;
    let host = create_managed_host(&original).await;
    let id = *host.id;
    let mut config = (*original.config).clone();
    config.spdm.enabled = true;
    config.firmware_global.nic_firmware_updates_enabled = true;
    let env = create_test_env_with_overrides(
        original.pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..TestEnvOverrides::no_network_segments()
        },
    )
    .await;
    let response = env
        .api
        .trigger_machine_attestation(Request::new(forge::SpdmMachineAttestationTriggerRequest {
            machine_id: Some(id.into()),
            redfish_timeout_secs: u32::MAX,
            attester_id_regex: None,
        }))
        .await
        .unwrap()
        .into_inner();
    let job_id = uuid::Uuid::try_from(response.job_id.unwrap()).unwrap();
    // The attestation suite covers appraisal. Seed its terminal failure so this
    // test isolates the release recovery transition and its persisted enrollment.
    let failed = sqlx::query(
        "UPDATE spdm_machine_devices_attestation SET state=$2, completed_at=now() WHERE job_id=$1",
    )
    .bind(job_id)
    .bind(sqlx::types::Json(
        model::attestation::spdm::SpdmAttestationState::Failed(
            model::attestation::spdm::SpdmFailure::unknown("release attestation failed"),
        ),
    ))
    .execute(&env.pool)
    .await
    .unwrap();
    assert!(failed.rows_affected() > 0);
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::Failed {
            retry_count: 0,
            machine_id: id.into(),
            details: model::machine::FailureDetails {
                cause: model::machine::FailureCause::SpdmAttestationFailed {
                    err: "release attestation failed".into(),
                },
                failed_at: Utc::now(),
                source: model::machine::FailureSource::StateMachineArea(
                    model::machine::StateMachineArea::AssignedInstance,
                ),
            },
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        machine(&env, id).await.current_state(),
        ManagedHostState::Failed { .. }
    ));
    assert_eq!(saved_baseline(&env, id).await.initial_preparation, None);

    env.api
        .waive_attestation(Request::new(job_id.into()))
        .await
        .unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_eq!(
        machine(&env, id).await.state.value,
        ManagedHostState::WaitingForCleanup {
            cleanup_state: CleanupState::Init,
            cleanup_context: CleanupContext::Deprovision,
        }
    );
    assert_eq!(
        machine(&env, id).await.status.failure_details.cause,
        model::machine::FailureCause::NoError
    );
    assert_eq!(
        saved_baseline(&env, id).await.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying {
            cards: Vec::new(),
            submitted: Vec::new()
        })
    );
}
