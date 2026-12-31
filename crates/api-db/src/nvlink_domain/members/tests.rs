/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use carbide_uuid::machine::{MachineIdSource, MachineType};
use carbide_uuid::rack::RackGroupId;
use carbide_uuid::switch::{SwitchIdSource, SwitchType};

use super::*;
use crate::TransactionVending as _;
use crate::db_read::PgPoolReader;

fn machine(seed: u8, kind: MachineType) -> MachineId {
    MachineId::new(MachineIdSource::Tpm, [seed; 32], kind)
}

fn switch(seed: u8) -> SwitchId {
    SwitchId::new(SwitchIdSource::Tpm, [seed; 32], SwitchType::NvLink)
}

async fn fixture(pool: &sqlx::PgPool) -> NvLinkDomain {
    sqlx::raw_sql(r#"INSERT INTO expected_rack_groups (rack_group_id, topology, racks)
        VALUES ('group', 'topology', '[{"rack_id":"rack-a","members":[]},{"rack_id":"rack-b","members":[]}]');
        INSERT INTO racks (id) VALUES ('rack-a'), ('rack-b');"#)
        .execute(pool).await.unwrap();
    let domain = NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        rack_group_id: RackGroupId::new("group"),
        name: None,
        members: vec![
            NvLinkDomainMember {
                rack_index: 0,
                slot_index: 5,
                component_type: NvLinkDomainMemberType::Compute,
            },
            NvLinkDomainMember {
                rack_index: 0,
                slot_index: 5,
                component_type: NvLinkDomainMemberType::Switch,
            },
            NvLinkDomainMember {
                rack_index: 1,
                slot_index: 3,
                component_type: NvLinkDomainMemberType::Compute,
            },
        ],
    };
    let mut txn = pool.txn_begin().await.unwrap();
    crate::nvlink_domain::create(&mut txn, &domain)
        .await
        .unwrap();
    for (seed, kind) in [
        (1, MachineType::Host),
        (2, MachineType::Dpu),
        (3, MachineType::PredictedHost),
    ] {
        let state = if kind.is_host() {
            serde_json::json!({"state":"ready"})
        } else {
            serde_json::json!({"state":"created"})
        };
        sqlx::query(
            "INSERT INTO machines (id, dpf, rack_id, slot_number, tray_index, controller_state)
            VALUES ($1, '{}', 'rack-a', 5, 4, $2)",
        )
        .bind(machine(seed, kind))
        .bind(Json(state))
        .execute(&mut *txn)
        .await
        .unwrap();
    }
    // An unrelated position must not be included by a cross-product of racks and slots.
    sqlx::query(
        "INSERT INTO machines (id, dpf, rack_id, slot_number, controller_state)
        VALUES ($1, '{}', 'rack-a', 3, '{\"state\":\"invalid\"}')",
    )
    .bind(machine(4, MachineType::Host))
    .execute(&mut *txn)
    .await
    .unwrap();
    for (seed, deleted) in [(1, false), (2, true)] {
        sqlx::query("INSERT INTO switches (id, name, config, rack_id, slot_number, tray_index, controller_state, deleted)
            VALUES ($1, 'switch', '{}', 'rack-a', 5, 4, '{\"state\":\"created\"}', CASE WHEN $2 THEN now() ELSE NULL END)")
            .bind(switch(seed)).bind(deleted).execute(&mut *txn).await.unwrap();
    }
    txn.commit().await.unwrap();
    domain
}

#[crate::sqlx_test]
async fn resolves_actual_inventory_preserving_missing_positions(pool: sqlx::PgPool) {
    let domain = fixture(&pool).await;
    let mut reader = PgPoolReader::from(pool);
    let hosts = compute_ids_by_rack(&mut reader, &domain).await.unwrap();
    assert_eq!(hosts.len(), 1);
    assert_eq!(
        hosts[&RackId::new("rack-a")],
        [HostMachineId::try_from(machine(1, MachineType::Host)).unwrap()]
    );
    let resolved = resolve_domain_members(&mut reader, &domain).await.unwrap();
    assert_eq!(
        resolved
            .iter()
            .map(|member| member.member.clone())
            .collect::<Vec<_>>(),
        domain.members
    );
    assert_eq!(resolved[0].rack_id.as_str(), "rack-a");
    match &resolved[0].tray {
        Some(NvLinkDomainTray::Compute {
            machine_id,
            controller_state,
        }) => {
            assert_eq!(machine_id.as_machine_id(), &machine(1, MachineType::Host));
            assert_eq!(controller_state.value, ManagedHostState::Ready);
        }
        other => panic!("expected actual compute, got {other:?}"),
    }
    match &resolved[1].tray {
        Some(NvLinkDomainTray::Switch {
            switch_id,
            controller_state,
        }) => {
            assert_eq!(*switch_id, switch(1));
            assert_eq!(controller_state.value, SwitchControllerState::Created);
        }
        other => panic!("expected actual switch, got {other:?}"),
    }
    assert_eq!(resolved[2].rack_id.as_str(), "rack-b");
    assert!(resolved[2].tray.is_none());

    let rack: RackId = "rack-a".parse().unwrap();
    for (name, kind, slot, present) in [
        ("compute SlotID", NvLinkDomainMemberType::Compute, 5, true),
        ("switch SlotID", NvLinkDomainMemberType::Switch, 5, true),
        (
            "tray index is not SlotID",
            NvLinkDomainMemberType::Compute,
            4,
            false,
        ),
        (
            "large undiscovered slot",
            NvLinkDomainMemberType::Compute,
            u32::MAX,
            false,
        ),
    ] {
        assert_eq!(
            find_tray(&mut reader, &rack, kind, slot)
                .await
                .unwrap()
                .is_some(),
            present,
            "{name}"
        );
    }
}

#[crate::sqlx_test]
async fn rejects_ambiguous_inventory_and_invalid_rack_indexes(pool: sqlx::PgPool) {
    let domain = fixture(&pool).await;
    let mut txn = pool.txn_begin().await.unwrap();
    sqlx::query(
        "INSERT INTO machines (id, dpf, rack_id, slot_number, controller_state)
        VALUES ($1, '{}', 'rack-a', 5, '{\"state\":\"ready\"}')",
    )
    .bind(machine(5, MachineType::Host))
    .execute(&mut *txn)
    .await
    .unwrap();
    assert!(
        compute_ids_by_rack(&mut txn, &domain)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        resolve_domain_members(&mut txn, &domain).await,
        Err(DatabaseError::FailedPrecondition(_))
    ));
    assert!(matches!(
        find_tray(
            &mut txn,
            &"rack-a".parse().unwrap(),
            NvLinkDomainMemberType::Compute,
            5
        )
        .await,
        Err(DatabaseError::FailedPrecondition(_))
    ));
    txn.rollback().await.unwrap();

    let mut domain = domain;
    domain.members[0].rack_index = 99;
    let mut reader = PgPoolReader::from(pool);
    assert!(matches!(
        resolve_domain_members(&mut reader, &domain).await,
        Err(DatabaseError::FailedPrecondition(reason)) if reason.contains("rack index 99")
    ));
}

/// The fleet-wide pass lists every live declaration once: resolvable ones
/// with their trays, invalid or ambiguous ones with the reason, and none that
/// are marked deleted.
#[crate::sqlx_test]
async fn resolves_every_live_declaration_in_one_pass(pool: sqlx::PgPool) {
    let resolvable = fixture(&pool).await;
    let declare = |members: Vec<NvLinkDomainMember>| NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        rack_group_id: RackGroupId::new("group"),
        name: None,
        members,
    };
    let bad_index = declare(vec![NvLinkDomainMember {
        rack_index: 0,
        slot_index: 7,
        component_type: NvLinkDomainMemberType::Compute,
    }]);
    let deleted = declare(vec![NvLinkDomainMember {
        rack_index: 0,
        slot_index: 9,
        component_type: NvLinkDomainMemberType::Switch,
    }]);
    let undiscovered = declare(vec![NvLinkDomainMember {
        rack_index: 1,
        slot_index: 8,
        component_type: NvLinkDomainMemberType::Compute,
    }]);
    let mut txn = pool.txn_begin().await.unwrap();
    for domain in [&bad_index, &deleted, &undiscovered] {
        crate::nvlink_domain::create(&mut txn, domain)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE nvlink_domain_members SET rack_index = 99 WHERE domain_id = $1")
        .bind(bad_index.id.clone())
        .execute(&mut *txn)
        .await
        .unwrap();
    sqlx::query("UPDATE nvlink_domains SET deleted = now() WHERE id = $1")
        .bind(deleted.id)
        .execute(&mut *txn)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let mut reader = PgPoolReader::from(pool.clone());
    let all = resolve_all_domain_members(&mut reader).await.unwrap();
    let resolved_ids: Vec<NvLinkDomainId> = all
        .resolved
        .iter()
        .map(|domain| domain.id.clone())
        .collect();
    let mut expected_ids = vec![resolvable.id.clone(), undiscovered.id.clone()];
    expected_ids.sort();
    assert_eq!(resolved_ids, expected_ids, "resolved in UUID order");
    let first = all
        .resolved
        .iter()
        .find(|domain| domain.id == resolvable.id)
        .unwrap();
    assert_eq!(first.rack_group_id.as_str(), "group");
    assert_eq!(
        first
            .members
            .iter()
            .map(|member| member.member.clone())
            .collect::<Vec<_>>(),
        resolvable.members
    );
    assert_eq!(
        first.host_machine_ids().collect::<Vec<_>>(),
        vec![HostMachineId::try_from(machine(1, MachineType::Host)).unwrap()]
    );
    assert_eq!(first.switch_ids().collect::<Vec<_>>(), vec![switch(1)]);
    let second = all
        .resolved
        .iter()
        .find(|domain| domain.id == undiscovered.id)
        .unwrap();
    assert!(second.members[0].tray.is_none());
    assert_eq!(second.host_machine_ids().count(), 0);
    assert_eq!(all.unresolved.len(), 1);
    assert_eq!(all.unresolved[0].id, bad_index.id);
    assert!(
        all.unresolved[0].reason.contains("rack index 99"),
        "{}",
        all.unresolved[0].reason
    );

    // An ambiguous position moves only the declaration using it to unresolved.
    let mut txn = pool.txn_begin().await.unwrap();
    sqlx::query(
        "INSERT INTO machines (id, dpf, rack_id, slot_number, controller_state)
        VALUES ($1, '{}', 'rack-a', 5, '{\"state\":\"ready\"}')",
    )
    .bind(machine(5, MachineType::Host))
    .execute(&mut *txn)
    .await
    .unwrap();
    let all = resolve_all_domain_members(&mut txn).await.unwrap();
    txn.rollback().await.unwrap();
    assert_eq!(
        all.resolved
            .iter()
            .map(|domain| domain.id.clone())
            .collect::<Vec<_>>(),
        vec![undiscovered.id]
    );
    let mut unresolved: Vec<_> = all
        .unresolved
        .iter()
        .map(|domain| (domain.id.clone(), domain.reason.as_str()))
        .collect();
    unresolved.sort();
    assert_eq!(unresolved.len(), 2);
    assert!(
        unresolved
            .iter()
            .any(|(id, reason)| *id == resolvable.id && reason.contains("rack rack-a slot 5")),
        "{unresolved:?}"
    );
    assert!(
        unresolved
            .iter()
            .any(|(id, reason)| *id == bad_index.id && reason.contains("rack index 99")),
        "{unresolved:?}"
    );
}

#[crate::sqlx_test]
async fn rack_ownership_follows_declared_positions(pool: sqlx::PgPool) {
    let spans_both = fixture(&pool).await;
    let declare = |members: Vec<(u32, u32)>| NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        rack_group_id: RackGroupId::new("group"),
        name: None,
        members: members
            .into_iter()
            .map(|(rack_index, slot_index)| NvLinkDomainMember {
                rack_index,
                slot_index,
                component_type: NvLinkDomainMemberType::Compute,
            })
            .collect(),
    };
    let partly_placed = declare(vec![(1, 9), (1, 10)]);
    let deleting = declare(vec![(0, 9)]);
    let mut txn = pool.txn_begin().await.unwrap();
    for domain in [&partly_placed, &deleting] {
        crate::nvlink_domain::create(&mut txn, domain)
            .await
            .unwrap();
    }
    sqlx::query(
        "UPDATE nvlink_domain_members SET rack_index = 99 WHERE domain_id = $1 AND slot_index = 10",
    )
    .bind(partly_placed.id.clone())
    .execute(&mut *txn)
    .await
    .unwrap();
    sqlx::query("UPDATE nvlink_domains SET deleted = now() WHERE id = $1")
        .bind(deleting.id.clone())
        .execute(&mut *txn)
        .await
        .unwrap();
    // Ambiguous inventory does not hide the declaration holding the position.
    sqlx::query(
        "INSERT INTO machines (id, dpf, rack_id, slot_number, controller_state)
        VALUES ($1, '{}', 'rack-a', 5, '{\"state\":\"ready\"}')",
    )
    .bind(machine(5, MachineType::Host))
    .execute(&mut *txn)
    .await
    .unwrap();

    let sorted = |mut ids: Vec<NvLinkDomainId>| {
        ids.sort();
        ids
    };
    let owners = domain_ids_by_rack(&mut txn).await.unwrap();
    assert_eq!(
        owners[&RackId::new("rack-a")],
        sorted(vec![spans_both.id.clone(), deleting.id.clone()]),
        "a Domain pending deletion still owns its racks"
    );
    assert_eq!(
        owners[&RackId::new("rack-b")],
        sorted(vec![spans_both.id.clone(), partly_placed.id.clone()]),
        "a position outside the rack group does not hide the Domain's other positions"
    );
    assert_eq!(
        declared_rack_ids(&mut txn, &spans_both).await.unwrap(),
        vec![RackId::new("rack-a"), RackId::new("rack-b")]
    );
    let partly_placed = crate::nvlink_domain::find_all(&mut *txn)
        .await
        .unwrap()
        .into_iter()
        .find(|domain| domain.id == partly_placed.id)
        .unwrap();
    assert_eq!(
        declared_rack_ids(&mut txn, &partly_placed).await.unwrap(),
        vec![RackId::new("rack-b")]
    );
    txn.rollback().await.unwrap();
}
