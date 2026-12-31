// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use rpc::forge::dpu_reprovisioning_request::Mode;

use super::idle_allocation::idle_update_candidate;
use super::idle_preflight::idle_config;
use super::idle_preparation::manager;
use super::initial_preparation::inventory_with_attached_dpu;
use super::*;

/// Clearing an unstarted legacy DPU request cannot grant NIC maintenance
/// while the state controller is still sending that DPU's restart.
#[crate::sqlx_test]
async fn idle_reservation_waits_for_a_cancelled_dpu_restart(pool: sqlx::PgPool) {
    let mut config = idle_config();
    config.power_manager_options.enabled = false;
    config.dpf.enabled = false;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let manager = manager(&env);
    let (host, installed) = idle_update_candidate(&env, &fixtures::target()).await;
    let id = *host.id;
    let dpu = host.dpu();
    let bmc = dpu.bmc_ip(&env.pool).await.unwrap().to_string();
    manager.run_single_iteration().await.unwrap();
    assert!(matches!(
        action(&env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    // The first complete scan reports the attached DPU alone. The selected
    // host NIC is absent, so ordinary DPU reprovision remains cancellable.
    let devices = inventory_with_attached_dpu(&env, id, device(&installed)).await;
    let dpu_only = devices
        .iter()
        .filter(|device| device.pci_name != installed.pci_name)
        .cloned()
        .collect();
    inventory(&env, id, dpu_only).await;
    assert!(!machine(&env, id).await.config.dpf.used_for_ingestion);
    host.mark_machine_for_updates().await;
    dpu.trigger_dpu_reprovisioning(Mode::Set, false).await;

    let before = env.redfish_sim.timepoint();
    let restart = SystemPowerControl::ForceRestart;
    let (entered, resume) = env.redfish_sim.pause_next_power_action(&bmc, restart);
    let controller = env.run_machine_state_controller_iteration_without_requeue();
    tokio::pin!(controller);
    tokio::select! {
        _ = &mut controller => panic!("controller finished before sending the DPU restart"),
        result = tokio::time::timeout(Duration::from_secs(15), entered) => {
            result.expect("controller must reach the DPU restart").unwrap();
        }
    }
    // The NIC first qualifies after Redfish received the ordinary DPU reset.
    // That report cannot retroactively reserve the host or prevent public Clear.
    inventory(&env, id, devices).await;
    dpu.trigger_dpu_reprovisioning(Mode::Clear, false).await;
    remove_health_report_entry(&env, &id.into(), "host-update".into()).await;
    assert!(
        dpu.db_machine(&env.pool)
            .await
            .reprovision_requested
            .is_none()
    );
    assert!(
        host.snapshot(&mut env.db_reader())
            .await
            .is_usable_as_instance(false)
            .is_ok()
    );

    // Complete read-only preflight before attempting admission. The in-flight
    // controller is now the only reason the manager cannot reserve the card.
    manager.run_single_iteration().await.unwrap();
    report_lockdown(&env, id, &installed, status(&installed, false)).await;
    manager.run_single_iteration().await.unwrap();
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    let Some(NicFirmwareIdleUpdate::Pending {
        preparation,
        scout: Some(_),
    }) = saved_baseline(&env, id).await.idle_update
    else {
        panic!("the qualified request must remain pending during the DPU reset");
    };
    let [target] = preparation.targets.as_slice() else {
        panic!("expected one prepared host NIC");
    };
    assert_eq!(target.lockdown, Some(NicFirmwareLockdownStatus::Unlocked));

    // Once the DPU restart is rejected, the same evidence can authorize admission.
    env.redfish_sim
        .fail_next_power_action(restart, "DPU restart rejected");
    resume.send(()).unwrap();
    controller.await;
    assert!(
        env.redfish_sim
            .actions_since(&before)
            .for_host(&bmc)
            .contains(&RedfishSimAction::PowerFailed(restart))
    );
    manager.run_single_iteration().await.unwrap();
    let admitted = operation(&env, id).await;
    let [started] = admitted.targets.as_slice() else {
        panic!("expected only the previously qualified NIC to start");
    };
    assert_eq!(started.selector, target.selector);
    assert_eq!(started.resolution, target.resolution);
}

/// A repeat discovery can change the host's DMI without changing its Ready
/// revision. Defer the DPU reset until the topology writer commits.
#[crate::sqlx_test]
async fn classic_dpu_claim_retries_a_qualifying_topology_refresh(
    pool: sqlx::PgPool,
) -> eyre::Result<()> {
    const QUALIFIED_PRODUCT: &str = "rediscovered host model";
    let mut config = idle_config();
    config.dpf.enabled = false;
    config.power_manager_options.enabled = false;
    config.firmware_global.nic_firmware_platforms[0].product_name = QUALIFIED_PRODUCT.into();
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let host = super::idle_preflight::create_ready_host(&env).await;
    host.network_configured(&env).await;
    select_outdated_nics(&env, &host, &[fixtures::target()]).await;
    host.mark_machine_for_updates().await;
    host.dpu()
        .trigger_dpu_reprovisioning(Mode::Set, false)
        .await;
    let queued = host
        .dpu()
        .db_machine(&env.pool)
        .await
        .reprovision_requested
        .unwrap();
    assert!(queued.started_at.is_none());

    // Retain the qualifying NIC report. Only the incoming discovery's DMI
    // matches site policy. Commit the refresh request before discovery writes.
    let id = host.id.into();
    let mut hardware = host
        .host()
        .db_machine(&env.pool)
        .await
        .status
        .hardware_info
        .unwrap();
    let dmi = hardware.dmi_data.as_mut().unwrap();
    assert_ne!(dmi.product_name, QUALIFIED_PRODUCT);
    dmi.product_name = QUALIFIED_PRODUCT.into();
    let mut setup = env.db_txn().await;
    db::machine_topology::set_topology_update_needed(setup.as_mut(), &id, true).await?;
    setup.commit().await?;

    let mut discovery = env.db_txn().await;
    db::machine_topology::create_or_update_with_bom_validation(
        discovery.as_mut(),
        &id,
        &hardware,
        env.config.bom_validation.enabled,
    )
    .await?;
    let before = env.redfish_sim.timepoint();
    tokio::time::timeout(
        Duration::from_secs(5),
        env.run_machine_state_controller_iteration_without_requeue(),
    )
    .await
    .expect("Ready must yield while discovery holds the topology row");
    let host_state = host.host().db_machine(&env.pool).await;
    assert_eq!(host_state.state.value, ManagedHostState::Ready);
    assert!(matches!(host_state.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason.contains("claim inputs changed or were busy")));
    assert_eq!(
        host.dpu()
            .db_machine(&env.pool)
            .await
            .reprovision_requested
            .as_ref(),
        Some(&queued)
    );
    assert!(saved_baseline(&env, *host.id).await.idle_update.is_none());
    assert!(
        env.redfish_sim
            .actions_since(&before)
            .all_hosts()
            .is_empty()
    );

    discovery.commit().await?;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let dpu = host.dpu().db_machine(&env.pool).await;
    let started = dpu.reprovision_requested.as_ref().unwrap();
    assert_eq!(started.requested_at, queued.requested_at);
    assert!(started.started_at.is_some());
    let route = started
        .combined_route
        .clone()
        .expect("the committed DMI must qualify this host NIC");
    assert_eq!(dpu.current_state(), &host.new_dpu_reprovision_state(route));
    assert_eq!(
        saved_baseline(&env, *host.id).await.idle_update,
        Some(NicFirmwareIdleUpdate::Started)
    );
    Ok(())
}

/// Restart operates on physical DPUs even when discovery attaches a second
/// host data link to a DPU already in a reserved classic maintenance window.
#[crate::sqlx_test]
async fn classic_combined_restart_with_two_links_to_one_dpu(pool: sqlx::PgPool) {
    let mut config = idle_config();
    config.dpf.enabled = false;
    config.power_manager_options.enabled = false;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let host = super::idle_preflight::create_ready_host(&env).await;
    host.network_configured(&env).await;
    select_outdated_nics(&env, &host, &[fixtures::target()]).await;
    host.mark_machine_for_updates().await;
    host.host()
        .trigger_dpu_reprovisioning(Mode::Set, false)
        .await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let dpu = host.dpu();
    let saved = dpu.db_machine(&env.pool).await;
    let started = saved.reprovision_requested.unwrap();
    assert!(started.started_at.is_some() && started.combined_route.is_some());
    host.assert_manual_dpu_update_report(&env).await;

    // Settle the first reset so only the operator's new Restart can send a
    // power command. Both links will then load the same persisted DPU request.
    let mut txn = env.db_txn().await;
    assert_eq!(
        db::machine::update_restart_verification_status(
            &dpu.id.into(),
            saved.status.last_reboot_requested.unwrap(),
            Some(true),
            1,
            &mut txn
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    let added = sqlx::query(
        "INSERT INTO machine_interfaces
         (machine_id, attached_dpu_machine_id, association_type, interface_type,
          segment_id, mac_address, primary_interface, hostname)
         SELECT machine_id, attached_dpu_machine_id, association_type, interface_type,
                segment_id, '02:66:83:00:00:02'::macaddr, false, 'second-dpu-link'
         FROM machine_interfaces
         WHERE machine_id=$1 AND attached_dpu_machine_id=$2 AND interface_type != 'Bmc'",
    )
    .bind(*host.id)
    .bind(dpu.id)
    .execute(txn.as_mut())
    .await
    .unwrap();
    assert_eq!(added.rows_affected(), 1);
    txn.commit().await.unwrap();

    host.host()
        .trigger_dpu_reprovisioning(Mode::Restart, false)
        .await;
    let restarted = dpu
        .db_machine(&env.pool)
        .await
        .reprovision_requested
        .unwrap();
    assert!(restarted.restart_reprovision_requested_at > started.restart_reprovision_requested_at);
    assert_eq!(restarted.started_at, started.started_at);
    assert_eq!(restarted.combined_route, started.combined_route);
    let bmc = dpu.bmc_ip(&env.pool).await.unwrap().to_string();
    let before = env.redfish_sim.timepoint();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_eq!(
        env.redfish_sim
            .actions_since(&before)
            .for_host(&bmc)
            .into_iter()
            .filter(|action| *action == RedfishSimAction::Power(SystemPowerControl::ForceRestart))
            .count(),
        1,
    );
}
