/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use model::machine::ManagedHostState;
use model::nvlink_domain::{NvLinkDomainMember, NvLinkDomainMemberType, NvLinkDomainState};
use model::rack::{ConfigureNmxClusterState, RackMaintenanceState};
use sqlx::PgPool;
use tokio::task::JoinSet;

use super::power_sequence::{fixture, host, insert_host, member, set_state, snapshot};
use super::{controller_with_services, test_services};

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

/// The backend configures one rack fabric per request, so a Domain whose
/// switches span racks fails before any backend call.
#[carbide_macros::sqlx_test]
async fn switches_in_two_racks_fail_nmx_configuration(pool: PgPool) {
    let state = start_once(
        &pool,
        &[
            (
                "sw100nsner0op5osl6n85t7772j010jmhafm934n7oej4mlome3okrn9b60",
                "rack-a",
                2,
            ),
            (
                "sw100ntp3cjkejbr97jqsqmmge529nn3eicofll0eud2vipdk7285tk9220",
                "rack-b",
                2,
            ),
        ],
    )
    .await;
    assert!(
        matches!(&state, NvLinkDomainState::Error { cause }
            if cause.contains("member switches span racks [rack-a, rack-b]")),
        "{state:?}"
    );
}
