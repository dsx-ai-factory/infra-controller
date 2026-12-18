// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use rpc::forge::dpu_reprovisioning_request::Mode;

use super::idle_allocation::prepared_idle_update;
use super::idle_preflight::idle_config;
use super::idle_preparation::manager;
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
    let (host, _) = prepared_idle_update(&env, &manager, fixtures::target()).await;
    let id = *host.id;
    let dpu = host.dpu();
    let bmc = dpu.bmc_ip(&env.pool).await.unwrap().to_string();
    let pending = saved_baseline(&env, id).await;
    assert!(!machine(&env, id).await.config.dpf.used_for_ingestion);
    host.mark_machine_for_updates().await;
    dpu.trigger_dpu_reprovisioning(Mode::Set, false).await;

    // The legacy path sends Redfish the restart before it writes started_at,
    // so a public Clear still succeeds while the BMC has the request.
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

    manager.run_single_iteration().await.unwrap();
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    assert_eq!(saved_baseline(&env, id).await, pending);

    // A rejected restart leaves no reprovision state or request. The next
    // manager pass can reserve the same prepared NIC after the handler exits.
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
    assert_eq!(operation(&env, id).await.targets.len(), 1);
}
