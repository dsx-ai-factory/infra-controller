/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use carbide_uuid::machine::{HostMachineId, MachineId, MachineIdSource, MachineType};
use carbide_uuid::nvlink::NvLinkDomainId;
use chrono::{DateTime, Duration, Utc};
use config_version::ConfigVersion;
use db::TransactionVending as _;
use db::nvlink_domain::lifecycle;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::machine::{MachineMaintenanceOperation, MachineMaintenanceRequest, ManagedHostState};
use model::nvlink_domain::{
    NvLinkDomain, NvLinkDomainConfig, NvLinkDomainMember, NvLinkDomainMemberType,
    NvLinkDomainSnapshot, NvLinkDomainState,
};
use model::rack::{
    ConfigureNmxClusterState, MaintenanceActivity, MaintenanceScope, RackMaintenanceState,
    RackPowerState,
};
use sqlx::PgPool;
use sqlx::types::Json;
use tokio::task::JoinSet;

pub(super) fn host(seed: u8) -> HostMachineId {
    MachineId::new(MachineIdSource::Tpm, [seed; 32], MachineType::Host)
        .try_into()
        .unwrap()
}

pub(super) fn member(rack_index: u32, slot_index: u32) -> NvLinkDomainMember {
    NvLinkDomainMember {
        rack_index,
        slot_index,
        component_type: NvLinkDomainMemberType::Compute,
    }
}

fn reset_state(targets: Option<Vec<HostMachineId>>) -> NvLinkDomainState {
    NvLinkDomainState::Maintenance {
        maintenance_state: RackMaintenanceState::PowerSequence {
            rack_power: RackPowerState::PowerReset,
            restart_machine_ids: targets,
        },
    }
}

pub(super) async fn fixture(pool: &PgPool, members: Vec<NvLinkDomainMember>) -> NvLinkDomain {
    sqlx::raw_sql(
        r#"INSERT INTO expected_rack_groups (rack_group_id, topology, racks)
        VALUES ('group', 'topology', '[{"rack_id":"rack-a","members":[]},{"rack_id":"rack-b","members":[]}]');
        INSERT INTO racks (id) VALUES ('rack-a'), ('rack-b');"#,
    )
    .execute(pool)
    .await
    .unwrap();
    let domain = NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        rack_group_id: "group".parse().unwrap(),
        name: None,
        members,
    };
    let mut txn = pool.txn_begin().await.unwrap();
    lifecycle::create(&mut txn, &domain).await.unwrap();
    txn.commit().await.unwrap();
    set_state(pool, &domain.id.clone(), reset_state(None), None).await;
    domain
}

pub(super) async fn set_state(
    pool: &PgPool,
    domain_id: &NvLinkDomainId,
    state: NvLinkDomainState,
    scope: Option<MaintenanceScope>,
) {
    sqlx::query(
        "UPDATE nvlink_domains SET controller_state=$2, controller_state_version=$3,
        config=$4, version=$3 WHERE id=$1",
    )
    .bind(domain_id)
    .bind(Json(state))
    .bind(ConfigVersion::initial())
    .bind(Json(NvLinkDomainConfig {
        maintenance_requested: scope,
        ..Default::default()
    }))
    .execute(pool)
    .await
    .unwrap();
}

pub(super) async fn insert_host(
    pool: &PgPool,
    id: HostMachineId,
    rack: &str,
    slot: i32,
    state: ManagedHostState,
) {
    let mut txn = pool.txn_begin().await.unwrap();
    db::machine::create(
        &mut txn,
        None,
        &id.into(),
        state,
        None,
        model::machine::CURRENT_STATE_MODEL_VERSION,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE machines SET rack_id=$2, slot_number=$3 WHERE id=$1")
        .bind(id)
        .bind(rack)
        .bind(slot)
        .execute(txn.as_mut())
        .await
        .unwrap();
    txn.commit().await.unwrap();
}

pub(super) async fn snapshot(pool: &PgPool, id: &NvLinkDomainId) -> NvLinkDomainSnapshot {
    lifecycle::find_snapshot(pool, id).await.unwrap().unwrap()
}

async fn pending(pool: &PgPool, id: HostMachineId) -> Option<MachineMaintenanceRequest> {
    sqlx::query_scalar::<_, Option<Json<MachineMaintenanceRequest>>>(
        "SELECT machine_maintenance_requested FROM machines WHERE id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
    .map(|request| request.0)
}

async fn action_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM cm_actions WHERE machine_id IS NOT NULL")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn report_reboot(pool: &PgPool, id: HostMachineId, time: Option<DateTime<Utc>>) {
    sqlx::query("UPDATE machines SET last_reboot_time=$2 WHERE id=$1")
        .bind(id)
        .bind(time)
        .execute(pool)
        .await
        .unwrap();
}

async fn clear_request(pool: &PgPool, id: HostMachineId) {
    let request = pending(pool, id).await.unwrap();
    let mut txn = pool.txn_begin().await.unwrap();
    assert_eq!(
        db::machine::clear_machine_maintenance_requested(&mut txn, id, &request)
            .await
            .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();
}

fn assert_waiting(
    actual: &NvLinkDomainSnapshot,
    before: &NvLinkDomainSnapshot,
    expected_reason: &str,
) {
    assert_eq!(actual.controller_state.value, before.controller_state.value);
    assert_eq!(
        actual.controller_state.version,
        before.controller_state.version
    );
    assert!(
        matches!(
            &actual.controller_state_outcome,
            Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason.contains(expected_reason)
        ),
        "expected {expected_reason:?}, got {:?}",
        actual.controller_state_outcome
    );
}

async fn stop(tasks: &mut JoinSet<()>) {
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}

#[carbide_macros::sqlx_test]
async fn declared_cross_rack_batch_resumes_until_fresh_reboot_reports(pool: PgPool) {
    let domain = fixture(
        &pool,
        vec![
            member(0, 3),
            member(1, 5),
            NvLinkDomainMember {
                component_type: NvLinkDomainMemberType::Switch,
                ..member(0, 3)
            },
        ],
    )
    .await;
    let targets = [host(1), host(2)];
    // Declaration order differs from the sorted machine claim order.
    insert_host(&pool, targets[1], "rack-a", 3, ManagedHostState::Ready).await;
    insert_host(&pool, targets[0], "rack-b", 5, ManagedHostState::Ready).await;
    let neighbors = [host(3), host(4)];
    for (id, rack, slot) in [(neighbors[0], "rack-a", 5), (neighbors[1], "rack-b", 3)] {
        insert_host(&pool, id, rack, slot, ManagedHostState::Ready).await;
    }
    let mut tasks = JoinSet::new();
    let mut controller = super::controller(&pool, &mut tasks).await;
    controller.run_single_iteration().await;
    let submitted = snapshot(&pool, &domain.id.clone()).await;
    assert_eq!(
        submitted.controller_state.value,
        reset_state(Some(targets.to_vec()))
    );
    assert_eq!(action_count(&pool).await, 2);
    let mut requests = Vec::new();
    for id in targets {
        let request = pending(&pool, id).await.unwrap();
        assert_eq!(request.initiator, format!("nvlink-domain-{}", domain.id));
        assert_eq!(request.operation, MachineMaintenanceOperation::Reboot);
        requests.push(request);
    }
    for id in neighbors {
        assert!(pending(&pool, id).await.is_none());
    }

    drop(controller);
    stop(&mut tasks).await;
    let mut controller = super::controller(&pool, &mut tasks).await;
    let fresh = submitted.controller_state.version.timestamp() + Duration::seconds(1);
    for id in targets {
        report_reboot(&pool, id, Some(fresh)).await;
    }
    // Even a new boot report cannot complete a request still owned by the machine controller.
    controller.run_single_iteration().await;
    assert_waiting(
        &snapshot(&pool, &domain.id.clone()).await,
        &submitted,
        "waiting for compute host",
    );
    for (id, request) in targets.into_iter().zip(requests) {
        assert_eq!(pending(&pool, id).await.unwrap(), request);
        clear_request(&pool, id).await;
    }
    assert_eq!(action_count(&pool).await, 2);
    for time in [
        None,
        Some(submitted.controller_state.version.timestamp() - Duration::seconds(1)),
        Some(submitted.controller_state.version.timestamp()),
    ] {
        report_reboot(&pool, targets[1], time).await;
        controller.run_single_iteration().await;
        assert_waiting(
            &snapshot(&pool, &domain.id.clone()).await,
            &submitted,
            "waiting for compute host",
        );
    }
    report_reboot(&pool, targets[1], Some(fresh)).await;
    controller.run_single_iteration().await;
    assert_eq!(
        snapshot(&pool, &domain.id).await.controller_state.value,
        NvLinkDomainState::Maintenance {
            maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                configure_nmx_cluster: ConfigureNmxClusterState::Start,
            },
        }
    );
    assert_eq!(action_count(&pool).await, 2);
    stop(&mut tasks).await;
}

#[carbide_macros::sqlx_test]
async fn rejected_later_claim_rolls_back_requests_and_actions_before_retry(pool: PgPool) {
    let domain = fixture(&pool, vec![member(0, 1), member(1, 2)]).await;
    let targets = [host(1), host(2)];
    insert_host(&pool, targets[0], "rack-a", 1, ManagedHostState::Ready).await;
    insert_host(&pool, targets[1], "rack-b", 2, ManagedHostState::Created).await;
    let before = snapshot(&pool, &domain.id.clone()).await;
    let mut tasks = JoinSet::new();
    let mut controller = super::controller(&pool, &mut tasks).await;
    controller.run_single_iteration().await;
    assert_waiting(
        &snapshot(&pool, &domain.id.clone()).await,
        &before,
        "is not eligible for the domain restart request",
    );
    for id in targets {
        assert!(pending(&pool, id).await.is_none());
    }
    assert_eq!(action_count(&pool).await, 0);

    sqlx::query("UPDATE machines SET controller_state=$2 WHERE id=$1")
        .bind(targets[1])
        .bind(Json(ManagedHostState::Ready))
        .execute(&pool)
        .await
        .unwrap();
    controller.run_single_iteration().await;
    assert_eq!(
        snapshot(&pool, &domain.id).await.controller_state.value,
        reset_state(Some(targets.to_vec()))
    );
    for id in targets {
        assert_eq!(
            pending(&pool, id).await.unwrap().operation,
            MachineMaintenanceOperation::Reboot
        );
    }
    assert_eq!(action_count(&pool).await, 2);
    stop(&mut tasks).await;
}

#[carbide_macros::sqlx_test]
async fn desired_off_and_replaced_requests_fail_without_overwriting_work(pool: PgPool) {
    let domain = fixture(&pool, vec![member(0, 1), member(0, 2), member(0, 3)]).await;
    for seed in 1..=3 {
        insert_host(
            &pool,
            host(seed),
            "rack-a",
            i32::from(seed),
            ManagedHostState::Ready,
        )
        .await;
    }
    let mut tasks = JoinSet::new();
    let mut controller = super::controller(&pool, &mut tasks).await;
    let cases = [
        (
            "desired Off",
            host(1),
            None,
            None,
            "desired power state is Off",
        ),
        (
            "foreign owner",
            host(2),
            Some(vec![host(2)]),
            Some(("operator".to_string(), MachineMaintenanceOperation::Reboot)),
            "replaced by another maintenance request",
        ),
        (
            "different operation",
            host(3),
            Some(vec![host(3)]),
            Some((
                format!("nvlink-domain-{}", domain.id),
                MachineMaintenanceOperation::PowerOn,
            )),
            "replaced by another maintenance request",
        ),
    ];
    for (name, id, saved, competing, expected_cause) in cases {
        let request = competing.map(|(initiator, operation)| MachineMaintenanceRequest {
            action_id: None,
            requested_at: Utc::now(),
            initiator,
            operation,
        });
        sqlx::query("UPDATE machines SET machine_maintenance_requested=$2 WHERE id=$1")
            .bind(id)
            .bind(request.as_ref().map(Json))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE power_options SET desired_power_state=CASE WHEN host_id=$1 AND $2 THEN 'off'::host_power_state_t ELSE 'on'::host_power_state_t END")
            .bind(id).bind(saved.is_none()).execute(&pool).await.unwrap();
        set_state(&pool, &domain.id.clone(), reset_state(saved), None).await;
        controller.run_single_iteration().await;
        let after = snapshot(&pool, &domain.id.clone()).await;
        assert!(
            matches!(&after.controller_state.value, NvLinkDomainState::Error { cause } if cause.contains(expected_cause)),
            "{name}: {after:?}"
        );
        assert_eq!(pending(&pool, id).await, request, "{name}");
        assert_eq!(action_count(&pool).await, 0, "{name}");
    }
    stop(&mut tasks).await;
}

#[carbide_macros::sqlx_test]
async fn missing_members_wait_and_replacement_does_not_change_saved_batch(pool: PgPool) {
    let domain = fixture(&pool, vec![member(0, 1), member(1, 2)]).await;
    let targets = [host(1), host(2)];
    insert_host(&pool, targets[0], "rack-a", 1, ManagedHostState::Ready).await;
    let initial = snapshot(&pool, &domain.id.clone()).await;
    let mut tasks = JoinSet::new();
    let mut controller = super::controller(&pool, &mut tasks).await;
    controller.run_single_iteration().await;
    assert_waiting(
        &snapshot(&pool, &domain.id.clone()).await,
        &initial,
        "waiting for declared domain compute members",
    );
    assert!(pending(&pool, targets[0]).await.is_none());
    assert_eq!(action_count(&pool).await, 0);

    insert_host(&pool, targets[1], "rack-b", 2, ManagedHostState::Ready).await;
    controller.run_single_iteration().await;
    let submitted = snapshot(&pool, &domain.id.clone()).await;
    assert_eq!(
        submitted.controller_state.value,
        reset_state(Some(targets.to_vec()))
    );
    clear_request(&pool, targets[0]).await;
    let fresh = submitted.controller_state.version.timestamp() + Duration::seconds(1);
    report_reboot(&pool, targets[0], Some(fresh)).await;
    sqlx::query("DELETE FROM machines WHERE id=$1")
        .bind(targets[1])
        .execute(&pool)
        .await
        .unwrap();
    let replacement = host(3);
    insert_host(&pool, replacement, "rack-b", 2, ManagedHostState::Ready).await;
    report_reboot(&pool, replacement, Some(fresh)).await;
    controller.run_single_iteration().await;
    assert_waiting(
        &snapshot(&pool, &domain.id).await,
        &submitted,
        "waiting for saved domain restart targets",
    );
    assert!(pending(&pool, replacement).await.is_none());
    assert_eq!(action_count(&pool).await, 1);
    stop(&mut tasks).await;
}

#[carbide_macros::sqlx_test]
async fn empty_batches_resume_without_claiming_new_members_and_select_next_activity(pool: PgPool) {
    let domain = fixture(
        &pool,
        vec![NvLinkDomainMember {
            component_type: NvLinkDomainMemberType::Switch,
            ..member(0, 1)
        }],
    )
    .await;
    let mut tasks = JoinSet::new();
    let mut controller = super::controller(&pool, &mut tasks).await;
    controller.run_single_iteration().await;
    assert_eq!(
        snapshot(&pool, &domain.id.clone())
            .await
            .controller_state
            .value,
        reset_state(Some(vec![]))
    );
    controller.run_single_iteration().await;
    assert_eq!(
        snapshot(&pool, &domain.id).await.controller_state.value,
        NvLinkDomainState::Maintenance {
            maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                configure_nmx_cluster: ConfigureNmxClusterState::Start,
            },
        }
    );

    let saved_empty = NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        members: vec![member(0, 2)],
        ..domain
    };
    let mut txn = pool.txn_begin().await.unwrap();
    lifecycle::create(&mut txn, &saved_empty).await.unwrap();
    txn.commit().await.unwrap();
    insert_host(&pool, host(1), "rack-a", 2, ManagedHostState::Ready).await;
    set_state(
        &pool,
        &saved_empty.id.clone(),
        reset_state(Some(vec![])),
        Some(MaintenanceScope {
            activities: vec![MaintenanceActivity::PowerSequence],
            ..Default::default()
        }),
    )
    .await;
    controller.run_single_iteration().await;
    assert_eq!(
        snapshot(&pool, &saved_empty.id)
            .await
            .controller_state
            .value,
        NvLinkDomainState::Maintenance {
            maintenance_state: RackMaintenanceState::Completed,
        }
    );
    assert!(pending(&pool, host(1)).await.is_none());
    assert_eq!(action_count(&pool).await, 0);
    stop(&mut tasks).await;
}
