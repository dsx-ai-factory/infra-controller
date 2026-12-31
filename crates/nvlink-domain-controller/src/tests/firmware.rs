/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::collections::BTreeMap;
use std::sync::Arc;

use carbide_rack::test_support::RmsSim;
use carbide_uuid::machine::HostMachineId;
use carbide_uuid::rack::RackId;
use db::TransactionVending as _;
use db::nvlink_domain::lifecycle;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::machine::ManagedHostState;
use model::nvlink_domain::{
    NvLinkDomainSnapshot, NvLinkDomainState, nvlink_domain_maintenance_initiator,
};
use model::rack::{
    FirmwareProgressState, FirmwareUpgradeDeviceStatus, FirmwareUpgradeJob, FirmwareUpgradeState,
    NvosUpdateState, RackFirmwareUpgradeState, RackMaintenanceState,
};
use sqlx::PgPool;
use tokio::task::JoinSet;

use super::power_sequence::{fixture, host, insert_host, member, set_state, snapshot};
use super::{controller_with_services, test_services};

fn wait_for_complete() -> NvLinkDomainState {
    NvLinkDomainState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
        },
    }
}

/// A rack job whose only device already finished, so polling needs no backend call.
fn finished_job(machine_id: HostMachineId) -> FirmwareUpgradeJob {
    FirmwareUpgradeJob {
        job_id: Some("fw-rack-a".into()),
        status: Some(FirmwareProgressState::InProgress),
        machines: vec![FirmwareUpgradeDeviceStatus {
            node_id: machine_id.to_string(),
            mac: String::new(),
            bmc_ip: String::new(),
            status: FirmwareProgressState::Completed,
            job_id: Some("fw-child-1".into()),
            parent_job_id: None,
            error_message: None,
        }],
        ..Default::default()
    }
}

fn submission_failure() -> FirmwareUpgradeJob {
    FirmwareUpgradeJob {
        firmware_id: Some("submission failed: backend rejected".into()),
        status: Some(FirmwareProgressState::Failed),
        ..Default::default()
    }
}

async fn rack_fw_task(
    pool: &PgPool,
    id: HostMachineId,
) -> Option<(String, RackFirmwareUpgradeState)> {
    let mut txn = pool.txn_begin().await.unwrap();
    let machine = db::machine::find_one(txn.as_mut(), &id, Default::default())
        .await
        .unwrap()
        .unwrap();
    machine
        .rack_fw_details
        .map(|details| (details.task_id, details.status))
}

/// Runs one WaitForComplete iteration for a one-host Domain in rack-a.
async fn wait_once(
    pool: &PgPool,
    host_still_requested: bool,
    failed_rack: bool,
) -> (NvLinkDomainSnapshot, HostMachineId) {
    let domain = fixture(pool, vec![member(0, 1)]).await;
    let machine_id = host(1);
    insert_host(pool, machine_id, "rack-a", 1, ManagedHostState::Ready).await;
    set_state(pool, &domain.id, wait_for_complete(), None).await;

    let mut jobs = BTreeMap::from([(RackId::new("rack-a"), finished_job(machine_id))]);
    if failed_rack {
        jobs.insert(RackId::new("rack-b"), submission_failure());
    }
    let mut txn = pool.txn_begin().await.unwrap();
    lifecycle::update_firmware_upgrade_jobs(txn.as_mut(), &domain.id, &jobs)
        .await
        .unwrap();
    if host_still_requested {
        db::host_machine_update::trigger_host_reprovisioning_request(
            txn.as_mut(),
            &nvlink_domain_maintenance_initiator(&domain.id),
            &machine_id,
        )
        .await
        .unwrap();
    }
    txn.commit().await.unwrap();

    let rms = RmsSim::default();
    let mut services = test_services(pool.clone());
    services.rack_firmware_update_manager = Some(Arc::new(
        component_manager::rms::rms_rack_firmware_update_manager(
            rms.as_rms_client().unwrap(),
            carbide_instrument::Instrumentation::noop(),
        ),
    ));
    let mut tasks = JoinSet::new();
    let mut controller = controller_with_services(pool, &mut tasks, services).await;
    controller.run_single_iteration().await;
    drop(controller);
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}

    // The backend result reaches the device whatever the Domain decides.
    assert_eq!(
        rack_fw_task(pool, machine_id).await,
        Some((
            "fw-child-1".to_string(),
            RackFirmwareUpgradeState::Completed
        )),
    );
    (snapshot(pool, &domain.id).await, machine_id)
}

fn rack_a_status(after: &NvLinkDomainSnapshot) -> Option<FirmwareProgressState> {
    after.firmware_upgrade_jobs[&RackId::new("rack-a")]
        .status
        .clone()
}

#[carbide_macros::sqlx_test]
async fn requested_host_keeps_firmware_waiting(pool: PgPool) {
    let (after, machine_id) = wait_once(&pool, true, false).await;
    assert_eq!(after.controller_state.value, wait_for_complete());
    assert!(
        matches!(&after.controller_state_outcome,
            Some(PersistentStateHandlerOutcome::Wait { reason, .. })
                if reason.contains(&format!("pending devices: [{machine_id}]"))),
        "{:?}",
        after.controller_state_outcome
    );
}

#[carbide_macros::sqlx_test]
async fn finished_devices_advance_firmware_to_nvos(pool: PgPool) {
    let (after, _) = wait_once(&pool, false, false).await;
    assert_eq!(
        after.controller_state.value,
        NvLinkDomainState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::Start,
            },
        }
    );
    assert_eq!(
        rack_a_status(&after),
        Some(FirmwareProgressState::Completed)
    );
}

#[carbide_macros::sqlx_test]
async fn rejected_rack_fails_firmware_after_submitted_racks_finish(pool: PgPool) {
    let (after, _) = wait_once(&pool, false, true).await;
    assert!(
        matches!(&after.controller_state.value,
            NvLinkDomainState::Error { cause }
                if cause.contains("rack-b") && cause.contains("backend rejected")),
        "{:?}",
        after.controller_state.value
    );
    // Rack A finished; only the rejected rack fails.
    assert_eq!(
        rack_a_status(&after),
        Some(FirmwareProgressState::Completed)
    );
}

/// A host that cannot run firmware work fails in its own rack across
/// iterations, while the Domain keeps following the other rack.
#[carbide_macros::sqlx_test]
async fn power_blocked_host_fails_its_rack_after_other_racks_finish(pool: PgPool) {
    let domain = fixture(&pool, vec![member(0, 1), member(1, 1)]).await;
    let (blocked, running) = (host(1), host(2));
    insert_host(&pool, blocked, "rack-a", 1, ManagedHostState::Ready).await;
    insert_host(&pool, running, "rack-b", 1, ManagedHostState::Ready).await;
    set_state(&pool, &domain.id, wait_for_complete(), None).await;
    let jobs = BTreeMap::from([
        (RackId::new("rack-a"), finished_job(blocked)),
        (RackId::new("rack-b"), finished_job(running)),
    ]);
    let initiator = nvlink_domain_maintenance_initiator(&domain.id);
    let mut txn = pool.txn_begin().await.unwrap();
    lifecycle::update_firmware_upgrade_jobs(txn.as_mut(), &domain.id, &jobs)
        .await
        .unwrap();
    for machine_id in [blocked, running] {
        db::host_machine_update::trigger_host_reprovisioning_request(
            txn.as_mut(),
            &initiator,
            &machine_id,
        )
        .await
        .unwrap();
    }
    txn.commit().await.unwrap();
    sqlx::query("UPDATE power_options SET desired_power_state='off' WHERE host_id=$1")
        .bind(blocked)
        .execute(&pool)
        .await
        .unwrap();

    let rms = RmsSim::default();
    let mut services = test_services(pool.clone());
    services.rack_firmware_update_manager = Some(Arc::new(
        component_manager::rms::rms_rack_firmware_update_manager(
            rms.as_rms_client().unwrap(),
            carbide_instrument::Instrumentation::noop(),
        ),
    ));
    let mut tasks = JoinSet::new();
    let mut controller = controller_with_services(&pool, &mut tasks, services).await;
    let rack_status = |after: &NvLinkDomainSnapshot, rack: &str| {
        after.firmware_upgrade_jobs[&RackId::new(rack)]
            .status
            .clone()
    };

    controller.run_single_iteration().await;
    let after = snapshot(&pool, &domain.id).await;
    assert_eq!(after.controller_state.value, wait_for_complete());
    assert!(
        matches!(&after.controller_state_outcome,
            Some(PersistentStateHandlerOutcome::Wait { reason, .. })
                if reason.contains(&format!("pending devices: [{running}]"))),
        "{:?}",
        after.controller_state_outcome
    );
    assert!(matches!(
        rack_fw_task(&pool, blocked).await,
        Some((_, RackFirmwareUpgradeState::Failed { cause })) if cause.contains("desired power state Off")
    ));

    // The blocked host's request is gone, so only the recorded result can
    // still fail rack A once rack B finishes.
    sqlx::query("UPDATE machines SET host_reprovisioning_requested = NULL WHERE id = $1")
        .bind(running)
        .execute(&pool)
        .await
        .unwrap();
    controller.run_single_iteration().await;
    drop(controller);
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let after = snapshot(&pool, &domain.id).await;
    assert!(
        matches!(&after.controller_state.value,
            NvLinkDomainState::Error { cause } if cause.contains(&blocked.to_string())),
        "{:?}",
        after.controller_state.value
    );
    assert_eq!(
        rack_status(&after, "rack-a"),
        Some(FirmwareProgressState::Failed)
    );
    assert_eq!(
        rack_status(&after, "rack-b"),
        Some(FirmwareProgressState::Completed)
    );
}

async fn failed_start(pool: &PgPool, machine_ids: Vec<HostMachineId>) -> NvLinkDomainSnapshot {
    use model::rack::{MaintenanceActivity, MaintenanceScope};

    let domain = fixture(pool, vec![member(0, 1), member(1, 1)]).await;
    for (id, rack, slot) in [
        (host(1), "rack-a", 1),
        (host(2), "rack-b", 1),
        (host(3), "rack-a", 2),
    ] {
        insert_host(pool, id, rack, slot, ManagedHostState::Ready).await;
    }
    let rack_id = RackId::new("rack-a");
    set_state(
        pool,
        &domain.id,
        NvLinkDomainState::Maintenance {
            maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                rack_firmware_upgrade: FirmwareUpgradeState::Start,
            },
        },
        Some(MaintenanceScope {
            machine_ids,
            requested_rack_id: Some(rack_id),
            requested_at: Some(chrono::Utc::now()),
            activities: vec![MaintenanceActivity::FirmwareUpgrade {
                firmware_version: Some("{}".into()),
                components: vec![],
                force_update: false,
            }],
            ..Default::default()
        }),
    )
    .await;
    let mut tasks = JoinSet::new();
    let mut controller = super::controller(pool, &mut tasks).await;
    controller.run_single_iteration().await;
    let after = snapshot(pool, &domain.id).await;
    assert!(
        matches!(after.controller_state.value, NvLinkDomainState::Error { ref cause } if cause.contains("rack profile is missing"))
    );
    assert!(after.config.maintenance_requested.is_none());
    after
}

pub(super) fn assert_failed_machine(
    after: &NvLinkDomainSnapshot,
    rack: &str,
    machine_id: HostMachineId,
) {
    let job = &after.firmware_upgrade_jobs[&RackId::new(rack)];
    assert_eq!(job.status, Some(FirmwareProgressState::Failed));
    assert!(job.started_at.is_some() && job.completed_at.is_some());
    assert_eq!(job.machines.len(), 1);
    assert_eq!(job.machines[0].node_id, machine_id.to_string());
    assert_eq!(job.machines[0].status, FirmwareProgressState::Failed);
    assert!(job.job_id.is_none() && job.batch_job_ids.is_empty());
    assert!(job.machines[0].job_id.is_none());
    assert!(job.machines[0].parent_job_id.is_none());
}

#[carbide_macros::sqlx_test]
async fn failed_firmware_start_retains_requested_machine_after_cleanup(pool: PgPool) {
    let after = failed_start(&pool, vec![host(1)]).await;
    assert_eq!(after.firmware_upgrade_jobs.len(), 1);
    assert_failed_machine(&after, "rack-a", host(1));
}

#[carbide_macros::sqlx_test]
async fn failed_full_rack_start_retains_only_domain_members_across_racks(pool: PgPool) {
    let after = failed_start(&pool, vec![]).await;
    assert_eq!(after.firmware_upgrade_jobs.len(), 2);
    assert_failed_machine(&after, "rack-a", host(1));
    assert_failed_machine(&after, "rack-b", host(2));
}
