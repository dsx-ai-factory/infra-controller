/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use model::nvlink_domain::{NvLinkDomainMember, NvLinkDomainMemberType};

use super::*;
use crate::TransactionVending as _;

async fn inventory(pool: &sqlx::PgPool) -> NvLinkDomain {
    sqlx::raw_sql(
        r#"INSERT INTO expected_rack_groups (rack_group_id, topology, racks)
        VALUES ('group', 'topology', '[{"rack_id":"rack","members":[
        {"type":"Compute","manufacturer":"NVIDIA","id":"compute","position":0},
        {"type":"Switch","manufacturer":"NVIDIA","id":"switch","position":0},
        {"type":"Compute","manufacturer":"NVIDIA","id":"compute-2","position":1},
        {"type":"Switch","manufacturer":"NVIDIA","id":"switch-2","position":1}]},
        {"rack_id":"rack-2","members":[
        {"type":"Compute","manufacturer":"NVIDIA","id":"compute-3","position":0},
        {"type":"Switch","manufacturer":"NVIDIA","id":"switch-3","position":0}]}]');"#,
    )
    .execute(pool)
    .await
    .unwrap();
    NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        rack_group_id: RackGroupId::new("group"),
        name: None,
        members: vec![
            NvLinkDomainMember {
                rack_index: 0,
                slot_index: 0,
                component_type: NvLinkDomainMemberType::Compute,
            },
            NvLinkDomainMember {
                rack_index: 0,
                slot_index: 0,
                component_type: NvLinkDomainMemberType::Switch,
            },
        ],
    }
}

#[crate::sqlx_test]
async fn lifecycle_and_group_dependencies(pool: sqlx::PgPool) {
    let domain = inventory(&pool).await;
    let mut txn = pool.txn_begin().await.unwrap();
    // Record the order of the individual inserts before the read query applies its own ordering.
    sqlx::query("ALTER TABLE nvlink_domain_members ADD COLUMN insert_sequence bigint GENERATED ALWAYS AS IDENTITY")
        .execute(&mut *txn)
        .await
        .unwrap();
    let mut reversed = domain.clone();
    reversed.members.reverse();
    create(&mut txn, &reversed).await.unwrap();
    let inserted: Vec<String> = sqlx::query_scalar(
        "SELECT component_type FROM nvlink_domain_members WHERE domain_id = $1 ORDER BY insert_sequence",
    )
    .bind(domain.id.clone())
    .fetch_all(&mut *txn)
    .await
    .unwrap();
    assert_eq!(inserted, ["Compute", "Switch"]);
    txn.commit().await.unwrap();
    assert_eq!(
        find_by_ids(
            &pool,
            &[
                NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
                domain.id.clone(),
                domain.id.clone()
            ]
        )
        .await
        .unwrap()
        .into_iter()
        .map(|record| record.domain)
        .collect::<Vec<_>>(),
        vec![domain.clone()]
    );
    assert_eq!(
        find_ids(&pool, Some(&domain.rack_group_id)).await.unwrap(),
        vec![domain.id.clone()]
    );
    assert!(
        find_ids(&pool, Some(&RackGroupId::new("other")))
            .await
            .unwrap()
            .is_empty()
    );

    // Dependency errors must be classified independently of the constraint name.
    sqlx::query("ALTER TABLE nvlink_domains RENAME CONSTRAINT expected_nvlink_domains_rack_group_id_fkey TO test_domain_parent_reference")
        .execute(&pool)
        .await
        .unwrap();
    for clear in [false, true] {
        let mut txn = pool.txn_begin().await.unwrap();
        let result = if clear {
            crate::expected_rack_group::clear(&mut txn).await
        } else {
            crate::expected_rack_group::delete(&mut txn, &domain.rack_group_id).await
        };
        assert!(matches!(
            result,
            Err(DatabaseError::FailedPrecondition(message))
                if message == "cannot delete or replace rack groups while dependent records exist"
        ));
        txn.rollback().await.unwrap();
    }
    let mut txn = pool.txn_begin().await.unwrap();
    let mut group =
        crate::expected_rack_group::find_by_rack_group_id(&mut txn, &domain.rack_group_id)
            .await
            .unwrap()
            .unwrap();
    group.metadata.name = "renamed".into();
    group.topology = model::expected_rack_group::RackGroupTopology::new("updated-topology");
    group.protocol = Some(model::expected_rack_group::RackGroupProtocol::new(
        "updated-protocol",
    ));
    crate::expected_rack_group::update(&mut txn, &group)
        .await
        .unwrap();
    assert_eq!(
        crate::expected_rack_group::find_by_rack_group_id(&mut txn, &domain.rack_group_id)
            .await
            .unwrap(),
        Some(group.clone())
    );
    group.racks.clear();
    assert!(matches!(
        crate::expected_rack_group::update(&mut txn, &group).await,
        Err(DatabaseError::FailedPrecondition(_))
    ));
    txn.rollback().await.unwrap();

    let mut txn = pool.txn_begin().await.unwrap();
    delete(&mut txn, &domain.id).await.unwrap();
    assert!(matches!(
        delete(&mut txn, &domain.id).await,
        Err(DatabaseError::NotFoundError { .. })
    ));
    let replacement = NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        ..domain
    };
    create(&mut txn, &replacement).await.unwrap();
    txn.commit().await.unwrap();
    assert_eq!(find_ids(&pool, None).await.unwrap(), vec![replacement.id]);
    let peer = NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        members: vec![
            NvLinkDomainMember {
                rack_index: 1,
                slot_index: 0,
                component_type: NvLinkDomainMemberType::Compute,
            },
            NvLinkDomainMember {
                rack_index: 1,
                slot_index: 0,
                component_type: NvLinkDomainMemberType::Switch,
            },
        ],
        ..replacement
    };
    let mut txn = pool.txn_begin().await.unwrap();
    create(&mut txn, &peer).await.unwrap();
    txn.commit().await.unwrap();
    assert_eq!(
        find_ids(&pool, Some(&peer.rack_group_id))
            .await
            .unwrap()
            .len(),
        2
    );
}

#[crate::sqlx_test]
async fn membership_storage_constraints(pool: sqlx::PgPool) {
    let domain = inventory(&pool).await;
    let mut request = domain.clone();
    request.rack_group_id = RackGroupId::new("unknown");
    let mut txn = pool.txn_begin().await.unwrap();
    assert!(matches!(
        create(&mut txn, &request).await,
        Err(DatabaseError::NotFoundError { .. })
    ));
    txn.rollback().await.unwrap();
    assert!(find_ids(&pool, None).await.unwrap().is_empty());

    let mut txn = pool.txn_begin().await.unwrap();
    create(&mut txn, &domain).await.unwrap();
    let error = sqlx::query("INSERT INTO nvlink_domain_members (domain_id, rack_group_id, rack_index, slot_index, component_type) VALUES ($1, $2, 0, 0, 'PowerShelf')")
        .bind(domain.id.clone())
        .bind(&domain.rack_group_id)
        .execute(&mut *txn)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    txn.rollback().await.unwrap();
    assert!(find_ids(&pool, None).await.unwrap().is_empty());

    // Storage accepts declared positions without resolving RackGroup inventory.
    let declaration = NvLinkDomain {
        members: vec![NvLinkDomainMember {
            rack_index: 99,
            slot_index: u32::MAX,
            component_type: NvLinkDomainMemberType::Compute,
        }],
        ..domain
    };
    let mut txn = pool.txn_begin().await.unwrap();
    create(&mut txn, &declaration).await.unwrap();
    txn.commit().await.unwrap();
    assert_eq!(
        find_by_ids(&pool, std::slice::from_ref(&declaration.id))
            .await
            .unwrap()
            .into_iter()
            .map(|record| record.domain)
            .collect::<Vec<_>>(),
        vec![declaration]
    );
}

#[crate::sqlx_test]
async fn concurrent_claims_are_atomic(pool: sqlx::PgPool) {
    let domain = inventory(&pool).await;
    let mut first = pool.txn_begin().await.unwrap();
    create(&mut first, &domain).await.unwrap();
    let mut second = pool.txn_begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *second)
        .await
        .unwrap();
    let competing = NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        ..domain.clone()
    };
    let writer = tokio::spawn(async move {
        let result = create(&mut second, &competing).await;
        second.rollback().await.unwrap();
        result
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE pid=$1 AND NOT granted)",
            )
            .bind(pid)
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            assert!(!writer.is_finished(), "competing claim bypassed uniqueness");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    first.commit().await.unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), writer)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        result,
        Err(DatabaseError::AlreadyFoundError { .. })
    ));
    assert_eq!(
        find_ids(&pool, None).await.unwrap(),
        vec![domain.id.clone()]
    );
    assert_eq!(
        find_by_ids(&pool, std::slice::from_ref(&domain.id))
            .await
            .unwrap()
            .into_iter()
            .map(|record| record.domain)
            .collect::<Vec<_>>(),
        vec![domain]
    );
}

#[crate::sqlx_test]
async fn migration_preserves_existing_inventory(pool: sqlx::PgPool) {
    let domain = inventory(&pool).await;
    sqlx::raw_sql(
        "DROP TABLE nvlink_domain_members, nvlink_domains,
        nvlink_domain_controller_iteration_ids, nvlink_domain_controller_queued_objects,
        nvlink_domain_state_history;
        DROP FUNCTION nvlink_domain_state_history_keep_limit(), set_nvlink_domain_updated();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut txn = pool.txn_begin().await.unwrap();
    sqlx::raw_sql(include_str!(
        "../../migrations/20261014011133_expected_nvlink_domains.sql"
    ))
    .execute(&mut *txn)
    .await
    .unwrap();
    sqlx::raw_sql("INSERT INTO expected_nvlink_domains (id, rack_group_id) VALUES ('12345678-1234-5678-90ab-cdef01234567', 'group');
        INSERT INTO expected_nvlink_domain_members (domain_id, bmc_mac_address) VALUES ('12345678-1234-5678-90ab-cdef01234567', '00:11:22:33:44:55');")
        .execute(&mut *txn).await.unwrap();
    let mut attempt = crate::Transaction::begin_inner(&mut txn).await.unwrap();
    let error = sqlx::raw_sql(include_str!(
        "../../migrations/20261111000712_nvlink_domain_positions.sql"
    ))
    .execute(&mut *attempt)
    .await
    .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("23502")
    );
    attempt.rollback().await.unwrap();
    let retained: String =
        sqlx::query_scalar("SELECT bmc_mac_address::text FROM expected_nvlink_domain_members")
            .fetch_one(&mut *txn)
            .await
            .unwrap();
    assert_eq!(retained, "00:11:22:33:44:55");
    sqlx::query("DELETE FROM expected_nvlink_domains")
        .execute(&mut *txn)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../migrations/20261111000712_nvlink_domain_positions.sql"
    ))
    .execute(&mut *txn)
    .await
    .unwrap();
    // Current code writes string IDs, so seed the UUID-era rows directly.
    sqlx::query("INSERT INTO nvlink_domains (id, rack_group_id) VALUES ($1::uuid, 'group')")
        .bind(domain.id.as_str())
        .execute(&mut *txn)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO nvlink_domain_members
             (domain_id, rack_group_id, rack_index, slot_index, component_type)
         VALUES ($1::uuid, 'group', 0, 0, 'Compute'), ($1::uuid, 'group', 0, 0, 'Switch')",
    )
    .bind(domain.id.as_str())
    .execute(&mut *txn)
    .await
    .unwrap();
    txn.commit().await.unwrap();
    sqlx::raw_sql(include_str!(
        "../../migrations/20261113203000_nvlink_domain_controller.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let historical = NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        members: vec![],
        ..domain.clone()
    };
    sqlx::query(
        r#"INSERT INTO nvlink_domains
               (id, rack_group_id, controller_state, controller_state_version, version)
           VALUES ($1::uuid, 'group', '{"state":"created"}', 'V1-T1', 'V1-T1')"#,
    )
    .bind(historical.id.as_str())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO nvlink_domain_state_history (object_id, state, state_version)
           VALUES ($1, '{"state":"created"}', 'V1-T1')"#,
    )
    .bind(historical.id.as_str())
    .execute(&pool)
    .await
    .unwrap();

    sqlx::raw_sql(include_str!(
        "../../migrations/20261207091500_nvlink_domain_timestamps.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let unknown: bool = sqlx::query_scalar(
        "SELECT created IS NULL AND updated IS NULL FROM nvlink_domains WHERE id::text=$1",
    )
    .bind(domain.id.clone())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(unknown);
    let backfilled: bool = sqlx::query_scalar(
        "SELECT d.created = h.timestamp AND d.updated IS NULL
         FROM nvlink_domains d JOIN nvlink_domain_state_history h ON h.object_id=d.id::text
         WHERE d.id::text=$1",
    )
    .bind(historical.id.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(backfilled);
    sqlx::raw_sql(include_str!(
        "../../migrations/20261215203417_nvlink_domain_string_ids.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let [record]: [_; 1] = find_by_ids(&pool, std::slice::from_ref(&domain.id))
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(record.domain, domain);
    assert!(record.controller_state.is_none());
}

#[crate::sqlx_test]
async fn domain_timestamps_track_row_writes(pool: sqlx::PgPool) {
    let domain = inventory(&pool).await;
    let mut txn = pool.txn_begin().await.unwrap();
    lifecycle::create(&mut txn, &domain).await.unwrap();
    let (created, updated): (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) =
        sqlx::query_as("SELECT created, updated FROM nvlink_domains WHERE id=$1")
            .bind(domain.id.clone())
            .fetch_one(&mut *txn)
            .await
            .unwrap();
    assert_eq!(updated, created);
    txn.commit().await.unwrap();

    let mut txn = pool.txn_begin().await.unwrap();
    delete(&mut txn, &domain.id).await.unwrap();
    let stamped: bool = sqlx::query_scalar(
        "SELECT created=$2 AND updated=now() AND updated=deleted AND updated > $2
         FROM nvlink_domains WHERE id=$1",
    )
    .bind(domain.id)
    .bind(created)
    .fetch_one(&mut *txn)
    .await
    .unwrap();
    assert!(stamped);
}
