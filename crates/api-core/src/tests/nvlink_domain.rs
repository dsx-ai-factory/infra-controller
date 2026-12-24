/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::sync::Arc;

use carbide_nvlink_domain_controller::{
    NvLinkDomainStateControllerIO, NvLinkDomainStateHandler, NvLinkDomainStateHandlerServices,
};
use rpc::forge;
use rpc::forge::forge_server::Forge;
use state_controller::controller::StateController;
use tokio_util::sync::CancellationToken;
use tonic::{Code, Request};

use crate::tests::common::api_fixtures::create_test_env;

#[crate::sqlx_test()]
async fn expected_domain_api_lifecycle(pool: sqlx::PgPool) {
    let env = create_test_env(pool.clone()).await;
    sqlx::raw_sql(
        r#"INSERT INTO expected_rack_groups (rack_group_id, topology, racks)
        VALUES ('group', 'topology', '[{"rack_id":"rack","members":[
        {"type":"Compute","manufacturer":"NVIDIA","id":"compute","position":0},
        {"type":"Switch","manufacturer":"NVIDIA","id":"switch","position":0}]}]');"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    let request = forge::CreateNvLinkDomainRequest {
        rack_group_id: Some("group".parse().unwrap()),
        name: Some("mini".into()),
        members: vec![forge::NvLinkDomainMember {
            rack_index: Some(99),
            slot_index: Some(99),
            component_type: "Compute".into(),
        }],
    };
    let domain = env
        .api
        .create_nv_link_domain(Request::new(request.clone()))
        .await
        .unwrap()
        .into_inner();
    let lookup = forge::NvLinkDomainRequest {
        id: domain.id.clone(),
    };
    assert_eq!(
        env.api
            .get_nv_link_domain(Request::new(lookup.clone()))
            .await
            .unwrap()
            .into_inner(),
        domain
    );
    assert_eq!(domain.members, request.members);
    let lifecycle = domain.status.as_ref().unwrap().lifecycle.as_ref().unwrap();
    assert_eq!(lifecycle.state, r#"{"state":"created"}"#);
    assert!(domain.deleted.is_none());
    let id: carbide_uuid::nvlink::NvLinkDomainId =
        domain.id.as_ref().unwrap().value.parse().unwrap();
    let snapshot = db::nvlink_domain::lifecycle::find_snapshot(&pool, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        lifecycle.version,
        snapshot.controller_state.version.version_string()
    );
    assert_eq!(
        snapshot.controller_state.value,
        model::nvlink_domain::NvLinkDomainState::Created
    );
    assert_eq!(
        env.api
            .create_nv_link_domain(Request::new(request.clone()))
            .await
            .unwrap_err()
            .code(),
        Code::AlreadyExists
    );
    assert_eq!(
        env.api
            .find_nv_link_domain_ids(Request::new(forge::NvLinkDomainSearchFilter::default()))
            .await
            .unwrap()
            .into_inner()
            .ids,
        vec![domain.id.clone().unwrap()]
    );
    assert_eq!(
        env.api
            .find_nv_link_domains_by_ids(Request::new(forge::NvLinkDomainsByIdsRequest {
                ids: vec![domain.id.clone().unwrap()]
            }))
            .await
            .unwrap()
            .into_inner()
            .domains,
        vec![domain.clone()]
    );
    for ids in [
        vec![],
        vec![domain.id.clone().unwrap(); env.api.runtime_config.max_find_by_ids as usize + 1],
        vec![rpc::common::Uuid { value: " ".into() }],
    ] {
        assert_eq!(
            env.api
                .find_nv_link_domains_by_ids(Request::new(forge::NvLinkDomainsByIdsRequest { ids }))
                .await
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );
    }
    env.api
        .delete_nv_link_domain(Request::new(lookup.clone()))
        .await
        .unwrap();
    let deleting = db::nvlink_domain::lifecycle::find_snapshot(&pool, &id)
        .await
        .unwrap()
        .unwrap();
    assert!(deleting.deleted.is_some());
    let pending = env
        .api
        .get_nv_link_domain(Request::new(lookup.clone()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(pending.deleted, deleting.deleted.map(Into::into));
    assert_eq!(pending.status, domain.status);
    assert_eq!(
        env.api
            .create_nv_link_domain(Request::new(request.clone()))
            .await
            .unwrap_err()
            .code(),
        Code::AlreadyExists
    );

    let mut controller = StateController::<NvLinkDomainStateControllerIO>::builder()
        .database(
            pool.clone(),
            env.api.work_lock_manager_handle.clone(),
            &env.api.instrumentation,
        )
        .processor_id("domain-api-test".into())
        .services(Arc::new(NvLinkDomainStateHandlerServices {
            db_pool: pool,
            rack_profiles: Default::default(),
            firmware_object_fetcher: Arc::new(reqwest::Client::new()),
            credential_manager: env.test_credential_manager.clone(),
            rack_firmware_update_manager: None,
            nvos_update_manager: None,
            component_manager: None,
            switch_mtls_services: Vec::new(),
            member_source: Default::default(),
        }))
        .state_handler(Arc::new(NvLinkDomainStateHandler))
        .build_for_manual_iterations(CancellationToken::new())
        .unwrap();
    controller.run_single_iteration().await;
    controller.run_single_iteration().await;
    assert_eq!(
        env.api
            .get_nv_link_domain(Request::new(lookup))
            .await
            .unwrap_err()
            .code(),
        Code::NotFound
    );
    let replacement = env
        .api
        .create_nv_link_domain(Request::new(request))
        .await
        .unwrap()
        .into_inner();
    controller.run_single_iteration().await;
    let observed = env
        .api
        .get_nv_link_domain(Request::new(forge::NvLinkDomainRequest {
            id: replacement.id,
        }))
        .await
        .unwrap()
        .into_inner()
        .status
        .unwrap()
        .lifecycle
        .unwrap();
    assert_eq!(observed.state, r#"{"state":"discovering"}"#);
    assert_eq!(
        observed.state_reason.unwrap().outcome,
        forge::ControllerStateOutcome::Transition as i32
    );
}

#[crate::sqlx_test()]
async fn domain_status_reports_discovered_members(pool: sqlx::PgPool) {
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
    use carbide_uuid::switch::{SwitchId, SwitchIdSource, SwitchType};

    let env = create_test_env(pool.clone()).await;
    let host = MachineId::new(MachineIdSource::Tpm, [1; 32], MachineType::Host);
    let switch = SwitchId::new(SwitchIdSource::Tpm, [2; 32], SwitchType::NvLink);
    sqlx::raw_sql(
        r#"INSERT INTO expected_rack_groups (rack_group_id, topology, racks)
        VALUES ('group', 'topology', '[{"rack_id":"rack","members":[]}]');
        INSERT INTO racks (id) VALUES ('rack');"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO machines (id, dpf, rack_id, slot_number, controller_state)
        VALUES ($1, '{}', 'rack', 1, '{\"state\":\"ready\"}')",
    )
    .bind(host)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO switches (id, name, config, rack_id, slot_number, controller_state)
        VALUES ($1, 'switch', '{}', 'rack', 2, '{\"state\":\"created\"}')",
    )
    .bind(switch)
    .execute(&pool)
    .await
    .unwrap();
    let member = |slot, kind: &str| forge::NvLinkDomainMember {
        rack_index: Some(0),
        slot_index: Some(slot),
        component_type: kind.into(),
    };
    let created = env
        .api
        .create_nv_link_domain(Request::new(forge::CreateNvLinkDomainRequest {
            rack_group_id: Some("group".parse().unwrap()),
            name: None,
            // Slot 3 is undiscovered and contributes no ID.
            members: vec![
                member(1, "Compute"),
                member(2, "Switch"),
                member(3, "Compute"),
            ],
        }))
        .await
        .unwrap()
        .into_inner();

    let fetched = env
        .api
        .get_nv_link_domain(Request::new(forge::NvLinkDomainRequest {
            id: created.id.clone(),
        }))
        .await
        .unwrap()
        .into_inner();
    let listed = env
        .api
        .find_nv_link_domains_by_ids(Request::new(forge::NvLinkDomainsByIdsRequest {
            ids: vec![created.id.unwrap()],
        }))
        .await
        .unwrap()
        .into_inner()
        .domains;
    use forge::nv_link_domain_discovered_member::Tray;
    let expected = vec![
        forge::NvLinkDomainDiscoveredMember {
            member: Some(member(1, "Compute")),
            tray: Some(Tray::MachineId(host)),
        },
        forge::NvLinkDomainDiscoveredMember {
            member: Some(member(2, "Switch")),
            tray: Some(Tray::SwitchId(switch)),
        },
    ];
    for domain in [fetched, listed.into_iter().next().unwrap()] {
        assert_eq!(domain.status.unwrap().discovered_members, expected);
    }
}
