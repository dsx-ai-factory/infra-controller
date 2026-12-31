/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use carbide_uuid::switch::SwitchId;
use model::machine::ManagedHostState;
use model::nvlink_domain::{NvLinkDomainMember, NvLinkDomainMemberType, NvLinkDomainState};
use model::rack::{ConfigureNmxClusterState, RackMaintenanceState};
use sqlx::PgPool;
use tokio::task::JoinSet;

use super::power_sequence::{fixture, host, insert_host, member, set_state, snapshot};
use super::{controller_with_services, test_services};

const A: &str = "sw100nsner0op5osl6n85t7772j010jmhafm934n7oej4mlome3okrn9b60";
const B: &str = "sw100ntp3cjkejbr97jqsqmmge529nn3eicofll0eud2vipdk7285tk9220";

fn switch(rack_index: u32, slot_index: u32) -> NvLinkDomainMember {
    NvLinkDomainMember {
        rack_index,
        slot_index,
        component_type: NvLinkDomainMemberType::Switch,
    }
}

async fn insert_switch(pool: &PgPool, id: &str, rack: &str, slot: i32) {
    sqlx::query(
        "INSERT INTO switches (id, name, config, rack_id, slot_number, controller_state)
        VALUES ($1, $1, '{}', $2, $3, '{\"state\":\"ready\"}')",
    )
    .bind(id)
    .bind(rack)
    .bind(slot)
    .execute(pool)
    .await
    .unwrap();
}

/// Runs one ConfigureNmxCluster(Start) iteration for a Domain with one host in
/// rack-a and the given member switches.
async fn start_once(pool: &PgPool, switches: &[(&str, &str, i32)]) -> NvLinkDomainState {
    let mut members = vec![member(0, 1)];
    members.extend(switches.iter().map(|(_, rack, slot)| {
        switch(u32::from(*rack == "rack-b"), u32::try_from(*slot).unwrap())
    }));
    let domain = fixture(pool, members).await;
    insert_host(pool, host(1), "rack-a", 1, ManagedHostState::Ready).await;
    for (id, rack, slot) in switches {
        insert_switch(pool, id, rack, *slot).await;
    }
    set_state(
        pool,
        &domain.id,
        NvLinkDomainState::Maintenance {
            maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                configure_nmx_cluster: ConfigureNmxClusterState::Start,
            },
        },
        None,
    )
    .await;

    let mut tasks = JoinSet::new();
    let mut controller =
        controller_with_services(pool, &mut tasks, test_services(pool.clone())).await;
    controller.run_single_iteration().await;
    drop(controller);
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    snapshot(pool, &domain.id).await.controller_state.value
}

#[carbide_macros::sqlx_test]
async fn domain_without_switches_completes_nmx_configuration(pool: PgPool) {
    assert_eq!(
        start_once(&pool, &[]).await,
        NvLinkDomainState::Maintenance {
            maintenance_state: RackMaintenanceState::Completed,
        },
    );
}

#[carbide_macros::sqlx_test]
async fn switches_in_two_racks_reach_nmx_backend_selection(pool: PgPool) {
    let state = start_once(&pool, &[(A, "rack-a", 2), (B, "rack-b", 2)]).await;
    assert!(
        matches!(&state, NvLinkDomainState::Error { cause }
            if cause.contains("component manager not configured")),
        "{state:?}"
    );
}

#[carbide_macros::sqlx_test]
async fn fabric_selects_only_declared_switches_across_racks(pool: PgPool) {
    let other = "sw100nshf4ehjeut8iq4c7cs40rcsn87hgntk4m6rmcfq8a4dkq7h2bh6s0";
    let domain = fixture(&pool, vec![member(0, 1), switch(0, 2), switch(1, 2)]).await;
    insert_host(&pool, host(1), "rack-a", 1, ManagedHostState::Ready).await;
    insert_switch(&pool, A, "rack-a", 2).await;
    insert_switch(&pool, other, "rack-a", 3).await;
    let state = snapshot(&pool, &domain.id).await;
    let services = test_services(pool.clone());
    assert!(
        crate::fabric_manager::fabric_switch_ids(&state, &services)
            .await
            .unwrap()
            .is_none()
    );

    insert_switch(&pool, B, "rack-b", 2).await;
    let ids = crate::fabric_manager::fabric_switch_ids(&state, &services)
        .await
        .unwrap()
        .unwrap();
    let a = A.parse::<SwitchId>().unwrap();
    let b = B.parse::<SwitchId>().unwrap();
    assert_eq!(ids, [a, b]);
    let candidates = db::switch::find_switch_certificate_endpoint_candidates_by_ids(&pool, &ids)
        .await
        .unwrap();
    assert_eq!(candidates.len(), 2);
    assert!(
        ids.iter()
            .all(|id| candidates.iter().any(|row| row.switch_id == *id))
    );

    let mut txn = pool.begin().await.unwrap();
    sqlx::query("UPDATE switches SET is_primary = true WHERE rack_id = 'rack-a'")
        .execute(txn.as_mut())
        .await
        .unwrap();
    assert_eq!(
        db::switch::set_primary_switch_for_members(&mut txn, &ids, b)
            .await
            .unwrap(),
        2
    );
    txn.commit().await.unwrap();
    let primaries = sqlx::query_scalar::<_, String>("SELECT id FROM switches WHERE is_primary")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(primaries.len(), 2);
    assert!(primaries.iter().any(|id| id == B));
    assert!(primaries.iter().any(|id| id == other));
}
