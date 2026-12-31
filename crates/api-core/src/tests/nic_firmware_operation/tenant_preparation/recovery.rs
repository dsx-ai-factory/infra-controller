// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Exercise release and hardware interruptions before tenant firmware admission.

use model::machine::nic_firmware::initial::NicFirmwarePreparation;
use model::machine::{FailureCause, FailureDetails, FailureSource, StateMachineArea};
use model::power_manager::PowerState;

use super::*;
use crate::tests::common::api_fixtures::test_machine::TestMachineInterface;

/// Release drops the firmware snapshot before assignment can use it. The host
/// must still take the deletion path while its SPX interface is on Admin.
#[crate::sqlx_test]
async fn release_before_firmware_pickup_skips_tenant_provisioning(pool: sqlx::PgPool) {
    let mut config = idle_config();
    config.ewethers_config = get_config().ewethers_config;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let segment = env.create_vpc_and_tenant_segment().await;
    select_tenant_image(&env).await;
    let request = create_spx_allocation_request(&env, &host, segment).await;
    let owner = env
        .api
        .allocate_instance(Request::new(request))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    env.run_machine_state_controller_iteration_until_state_condition_with_requeue(
        &id,
        5,
        false,
        |machine| {
            matches!(
                machine.current_state(),
                ManagedHostState::StartAssignmentCycle
            )
        },
    )
    .await;

    env.api
        .release_instance(Request::new(rpc::forge::InstanceReleaseRequest {
            id: Some(owner),
            ..Default::default()
        }))
        .await
        .unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_eq!(
        machine(&env, id).await.state.value,
        ManagedHostState::Assigned {
            instance_state: InstanceState::HostPlatformConfiguration {
                platform_config_state: HostPlatformConfigurationState::FactoryResetBmc {
                    reset_state: FactoryResetBmcState::CheckPreconditions,
                },
            },
        }
    );
    let interfaces = db::dpa_interface::find_by_machine_id(&env.pool, id, Default::default())
        .await
        .unwrap();
    assert!(matches!(interfaces.as_slice(), [bound] if bound.use_admin_network()));
}

/// Leave the instance on Admin with a lockdown reply for the NIC due to change images.
async fn allocation_with_preflight(env: &TestEnv) -> (TestManagedHost, InstanceId) {
    let segment = env.create_vpc_and_tenant_segment().await;
    let host = create_ready_host(env).await;
    let (_, installed) = select_tenant_image(env).await;
    let request = tenant_firmware_allocation_request(&host, segment, FIXTURE_TENANT_ORG_ID);
    let owner = allocate_for_preparation(env, &host, request).await;
    let id = *host.id;
    let devices = inventory_with_attached_dpu(env, id, device(&installed)).await;
    inventory(env, id, devices).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    report_lockdown(env, id, &installed, status(&installed, false)).await;
    (host, owner)
}

fn preparation(state: &ManagedHostState, owner: InstanceId) -> &NicFirmwarePreparation {
    let ManagedHostState::Assigned {
        instance_state:
            InstanceState::CheckingNicFirmware {
                instance_id,
                preparation,
            },
    } = state
    else {
        panic!("expected tenant NIC firmware preparation, found {state:?}")
    };
    assert_eq!(*instance_id, owner);
    preparation
}

/// A pre-assignment attestation failure keeps the enrolled owner on Scout and blocks tenant power.
#[crate::sqlx_test]
async fn failed_preassignment_attestation_retains_tenant_firmware_gate(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let segment = env.create_vpc_and_tenant_segment().await;
    set_tenant_nic_firmware_profile(&env, Some("tenant-boot")).await;
    let request = tenant_firmware_allocation_request(&host, segment, FIXTURE_TENANT_ORG_ID);
    let owner = env
        .api
        .allocate_instance(Request::new(request))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    let interface_id = host.host().db_machine(&env.pool).await.status.interfaces[0].id;
    env.api
        .set_machine_boot_override(Request::new(rpc::forge::MachineBootOverride {
            machine_interface_id: Some(interface_id),
            custom_pxe: Some("echo operator boot override".into()),
            custom_user_data: None,
        }))
        .await
        .unwrap();

    // Start at the durable failure written by the pre-assignment SPDM poll.
    let failed = ManagedHostState::Failed {
        machine_id: host.id.into(),
        details: FailureDetails {
            cause: FailureCause::SpdmAttestationFailed {
                err: "pre-assignment attestation failed".into(),
            },
            source: FailureSource::StateMachineArea(StateMachineArea::MainFlow),
            failed_at: Utc::now(),
        },
        retry_count: 0,
    };
    let mut txn = env.db_txn().await;
    db::machine::update_state(&mut txn, &host.id, &failed)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    assert_tenant_power_blocked(&env, owner).await;
    let interface = TestMachineInterface::new(interface_id, env.api.clone());
    let boot = interface
        .get_pxe_instructions(rpc::forge::MachineArchitecture::X86)
        .await;
    assert!(
        boot.pxe_script.contains("x86_64/scout.efi"),
        "{}",
        boot.pxe_script
    );
    assert_eq!(
        env.one_instance(owner).await.status().tenant(),
        rpc::forge::TenantState::Invalid
    );
}

/// A recorded DPU failure must preserve the owner, its read-only evidence and its boot gate.
#[crate::sqlx_test]
async fn dpu_failure_retains_tenant_preflight_until_cleared(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let (host, owner) = allocation_with_preflight(&env).await;
    let id = *host.id;
    let before = host.host().db_machine(&env.pool).await;
    let [candidate] = preparation(before.current_state(), owner)
        .targets
        .as_slice()
    else {
        panic!("one NIC is ready for admission");
    };
    assert_eq!(
        candidate.lockdown,
        Some(NicFirmwareLockdownStatus::Unlocked)
    );
    let interface_id = before.status.interfaces[0].id;
    env.api
        .set_machine_boot_override(Request::new(rpc::forge::MachineBootOverride {
            machine_interface_id: Some(interface_id),
            custom_pxe: Some("echo operator boot override".into()),
            custom_user_data: None,
        }))
        .await
        .unwrap();
    let dpu = host.dpu().id;
    record_cleanup_failure(
        &env,
        dpu.into(),
        "DPU cleanup failed during tenant preparation",
    )
    .await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let manager = manager(&env);
    manager.run_single_iteration().await.unwrap();
    let held = host.host().db_machine(&env.pool).await;
    assert_eq!(held.state.value, before.state.value);
    assert!(matches!(&held.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::Error { err, .. })
            if err.contains(&dpu.to_string()) && err.contains("Scout/nvme_clean_failed")));
    assert!(
        host.snapshot(&mut env.db_reader())
            .await
            .use_admin_network()
    );

    assert_tenant_power_blocked(&env, owner).await;
    let interface = TestMachineInterface::new(interface_id, env.api.clone());
    let boot = interface
        .get_pxe_instructions(rpc::forge::MachineArchitecture::X86)
        .await;
    assert!(
        boot.pxe_script.contains("x86_64/scout.efi"),
        "{}",
        boot.pxe_script
    );
    let instance = db::instance::find_by_id(&env.pool, owner)
        .await
        .unwrap()
        .unwrap();
    assert!(instance.use_custom_pxe_on_boot);

    let mut txn = env.db_txn().await;
    db::machine::clear_failure_details(&dpu.into(), txn.as_mut())
        .await
        .unwrap();
    txn.commit().await.unwrap();
    env.api
        .machine_state_handler_enqueuer
        .enqueue_object(&id)
        .await
        .unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let resumed = host.host().db_machine(&env.pool).await;
    assert_eq!(resumed.state.value, before.state.value);
    assert!(matches!(&resumed.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::Wait { reason, .. })
            if reason.contains("waiting for tenant NIC firmware admission")));
    manager.run_single_iteration().await.unwrap();
    let admitted = operation(&env, id).await;
    assert!(
        matches!(admitted.purpose, NicFirmwarePurpose::Allocation { instance_id, .. } if instance_id == owner)
    );
    assert_eq!(admitted.targets[0].resolution, candidate.resolution);
}

/// A physical restart invalidates inventory and lockdown observations from the preceding boot.
#[crate::sqlx_test]
async fn dpu_restart_requires_new_inventory_before_tenant_handoff(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let (host, owner) = allocation_with_preflight(&env).await;
    let id = *host.id;
    let before = host.host().db_machine(&env.pool).await;
    let qualified = preparation(before.current_state(), owner);
    let prior = qualified.current_inventory(&before.status).unwrap();
    assert!(matches!(qualified.targets.as_slice(), [target] if target.lockdown.is_some()));
    assert_eq!(qualified.preflight_inventory_received_at, prior.received_at);

    // This collection already qualifies for handoff. The pending DPU verification
    // will run before the assignment controller can consume it.
    let current = inventory_with_attached_dpu(&env, id, device(&fixtures::target())).await;
    let collected = inventory(&env, id, current.clone()).await;
    let dpu = host.dpu();
    let bmc = dpu
        .db_machine(&env.pool)
        .await
        .status
        .bmc_info
        .ip
        .unwrap()
        .to_string();
    let retry = MachineLastRebootRequested {
        time: collected - chrono::Duration::minutes(1),
        mode: MachineLastRebootRequestedMode::Reboot,
        restart_verified: Some(false),
        verification_attempts: Some(2),
    };
    let mut txn = env.db_txn().await;
    db::machine::record_reboot_request(&dpu.id.into(), txn.as_mut(), &retry)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    // An empty, successful log read sends the retry through the simulated BMC.
    env.redfish_sim.set_bmc_event_log(Vec::new());
    let effects = env.redfish_sim.timepoint();
    let before_retry = db::machine::database_now(&env.pool).await.unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let retried = host.host().db_machine(&env.pool).await;
    let pending = preparation(retried.current_state(), owner);
    let cutoff = pending.retry_inventory_after.unwrap();
    assert!(cutoff >= before_retry && cutoff > collected);
    assert_eq!(pending.requested_at, qualified.requested_at);
    assert!(pending.targets.is_empty());
    assert_eq!(pending.preflight_inventory_received_at, None);
    assert!(pending.current_inventory(&retried.status).is_none());
    assert_eq!(
        dpu.db_machine(&env.pool).await.status.last_reboot_requested,
        Some(MachineLastRebootRequested {
            restart_verified: None,
            verification_attempts: Some(0),
            ..retry
        })
    );
    assert_eq!(
        env.redfish_sim
            .actions_since(&effects)
            .for_host(&bmc)
            .iter()
            .filter(|action| matches!(
                action,
                RedfishSimAction::Power(SystemPowerControl::ForceRestart)
            ))
            .count(),
        1
    );

    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let waiting = host.host().db_machine(&env.pool).await;
    assert_eq!(
        preparation(waiting.current_state(), owner).retry_inventory_after,
        Some(cutoff)
    );
    assert!(matches!(
        action(&env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    assert!(
        host.snapshot(&mut env.db_reader())
            .await
            .use_admin_network()
    );
    assert!(inventory(&env, id, current).await > cutoff);
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_eq!(
        machine(&env, id).await.state.value,
        ManagedHostState::Assigned {
            instance_state: InstanceState::WaitingForDpaToBeReady,
        }
    );
}

/// A power hold arriving after lockdown preflight defers admission until the host may power on.
#[crate::sqlx_test]
async fn tenant_admission_defers_busy_or_off_power_policy(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = idle_config();
    config.power_manager_options.enabled = true;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let manager = manager(&env);
    let (host, owner) = allocation_with_preflight(&env).await;
    let id = *host.id;
    let prepared = machine(&env, id).await.state;
    let mut txn = env.db_txn().await;
    let options = db::power_options::get_by_ids(&[id], &mut txn).await?;
    let held = db::power_options::update_desired_state(
        &id,
        PowerState::Off,
        &options[0].desired_power_state_version,
        txn.as_mut(),
    )
    .await?;

    // The previous policy is still visible while the power writer holds the row.
    manager.run_single_iteration().await?;
    let busy = machine(&env, id).await.state;
    assert_eq!(busy.value, prepared.value);
    assert_eq!(busy.version, prepared.version);
    txn.commit().await?;

    manager.run_single_iteration().await?;
    let deferred = machine(&env, id).await.state;
    assert_eq!(deferred.value, prepared.value);
    assert_eq!(deferred.version, prepared.version);

    let mut txn = env.db_txn().await;
    db::power_options::update_desired_state(
        &id,
        PowerState::On,
        &held.desired_power_state_version,
        txn.as_mut(),
    )
    .await?;
    txn.commit().await?;
    manager.run_single_iteration().await?;
    assert!(matches!(
        operation(&env, id).await.purpose,
        NicFirmwarePurpose::Allocation { instance_id, .. } if instance_id == owner
    ));
    Ok(())
}
