/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use model::nvlink_domain::NvLinkDomainMemberType;

use super::*;
use crate::TransactionVending as _;

async fn declaration(pool: &sqlx::PgPool) -> NvLinkDomain {
    sqlx::query("INSERT INTO expected_rack_groups (rack_group_id, topology, racks) VALUES ('group', 'topology', '[]')")
        .execute(pool).await.unwrap();
    NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        rack_group_id: RackGroupId::new("group"),
        name: Some("domain-a".into()),
        members: vec![NvLinkDomainMember {
            rack_index: 0,
            slot_index: 5,
            component_type: NvLinkDomainMemberType::Compute,
        }],
    }
}

#[crate::sqlx_test]
async fn migration_preserves_unadopted_declarations_and_predecessor_writer(pool: sqlx::PgPool) {
    let domain = declaration(&pool).await;
    sqlx::raw_sql(
        "DROP TRIGGER trigger_update_nvlink_domains_timestamp ON nvlink_domains;
        DROP FUNCTION set_nvlink_domain_updated();
        ALTER TABLE nvlink_domains DROP COLUMN created, DROP COLUMN updated,
        DROP COLUMN controller_state, DROP COLUMN controller_state_version,
        DROP COLUMN controller_state_outcome, DROP COLUMN config, DROP COLUMN version,
        DROP COLUMN deleted;
        DROP TABLE nvlink_domain_controller_iteration_ids;
        DROP TABLE nvlink_domain_controller_queued_objects;
        DROP TABLE nvlink_domain_state_history;
        DROP FUNCTION nvlink_domain_state_history_keep_limit();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut txn = pool.txn_begin().await.unwrap();
    super::super::create(&mut txn, &domain).await.unwrap();
    txn.commit().await.unwrap();

    sqlx::raw_sql(include_str!(
        "../../../migrations/20261113203000_nvlink_domain_controller.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261207091500_nvlink_domain_timestamps.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let [record]: [_; 1] = super::super::find_by_ids(&pool, std::slice::from_ref(&domain.id))
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(record.domain, domain);
    assert!(record.controller_state.is_none());
    assert!(record.controller_state_version.is_none());
    assert!(record.deleted.is_none());
    assert!(find_ids(&pool).await.unwrap().is_empty());
    assert!(find_snapshot(&pool, &domain.id).await.unwrap().is_none());

    let fresh = NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        members: vec![],
        ..domain.clone()
    };
    let mut txn = pool.txn_begin().await.unwrap();
    super::super::create(&mut txn, &fresh).await.unwrap();
    super::super::delete(&mut txn, &domain.id).await.unwrap();
    txn.commit().await.unwrap();
    assert_eq!(
        super::super::find_ids(&pool, None).await.unwrap(),
        vec![fresh.id]
    );
    assert!(find_ids(&pool).await.unwrap().is_empty());
}

#[crate::sqlx_test]
async fn versioned_state_and_deletion_preserve_member_ownership(pool: sqlx::PgPool) {
    let domain = declaration(&pool).await;
    let mut txn = pool.txn_begin().await.unwrap();
    create(&mut txn, &domain).await.unwrap();
    txn.commit().await.unwrap();
    let initial = find_snapshot(&pool, &domain.id).await.unwrap().unwrap();
    assert_eq!(initial.domain, domain);
    assert_eq!(initial.controller_state.value, NvLinkDomainState::Created);
    assert_eq!(initial.config.value, NvLinkDomainConfig::default());
    assert_eq!(find_ids(&pool).await.unwrap(), vec![domain.id.clone()]);

    let mut txn = pool.txn_begin().await.unwrap();
    let history = crate::state_history::for_object(
        &mut txn,
        crate::state_history::StateHistoryTableId::NvLinkDomain,
        &domain.id,
    )
    .await
    .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(
        serde_json::from_str::<NvLinkDomainState>(&history[0].state).unwrap(),
        NvLinkDomainState::Created
    );
    let next_version = initial.controller_state.version.increment();
    assert_eq!(
        try_update_controller_state(
            &mut txn,
            &domain.id,
            initial.controller_state.version,
            next_version,
            &NvLinkDomainState::Discovering
        )
        .await
        .unwrap(),
        ConditionalWrite::Applied(())
    );
    assert_eq!(
        try_update_controller_state(
            &mut txn,
            &domain.id,
            initial.controller_state.version,
            next_version,
            &NvLinkDomainState::Ready
        )
        .await
        .unwrap(),
        ConditionalWrite::NotApplied(ControllerStateNotCurrent)
    );
    txn.commit().await.unwrap();
    let discovering = find_snapshot(&pool, &domain.id).await.unwrap().unwrap();

    let mut txn = pool.txn_begin().await.unwrap();
    super::super::delete(&mut txn, &domain.id).await.unwrap();
    txn.commit().await.unwrap();
    let deleting = find_snapshot(&pool, &domain.id).await.unwrap().unwrap();
    assert!(deleting.deleted.is_some());
    assert_ne!(deleting.config.version, discovering.config.version);
    assert_eq!(
        deleting.controller_state.version,
        discovering.controller_state.version
    );
    let mut txn = pool.txn_begin().await.unwrap();
    assert_eq!(
        lock_snapshot(&mut txn, &discovering).await.unwrap(),
        ConditionalWrite::NotApplied(ControllerStateNotCurrent)
    );
    // A step recording what a backend accepted survives a configuration change
    // but not a controller state change.
    assert_eq!(
        lock_controller_state(&mut txn, &discovering).await.unwrap(),
        ConditionalWrite::Applied(())
    );
    assert_eq!(
        lock_controller_state(&mut txn, &initial).await.unwrap(),
        ConditionalWrite::NotApplied(ControllerStateNotCurrent)
    );
    assert_eq!(
        try_update_controller_state(
            &mut txn,
            &domain.id,
            discovering.controller_state.version,
            discovering.controller_state.version.increment(),
            &NvLinkDomainState::Ready
        )
        .await
        .unwrap(),
        ConditionalWrite::NotApplied(ControllerStateNotCurrent)
    );
    super::super::delete(&mut txn, &domain.id).await.unwrap();
    txn.commit().await.unwrap();
    let repeated = find_snapshot(&pool, &domain.id).await.unwrap().unwrap();
    assert_eq!(repeated.deleted, deleting.deleted);
    assert_eq!(repeated.config.version, deleting.config.version);

    let conflict = NvLinkDomain {
        id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
        ..domain.clone()
    };
    let mut txn = pool.txn_begin().await.unwrap();
    assert!(matches!(
        create(&mut txn, &conflict).await,
        Err(DatabaseError::AlreadyFoundError { .. })
    ));
    txn.rollback().await.unwrap();
    let [record]: [_; 1] = super::super::find_by_ids(&pool, std::slice::from_ref(&domain.id))
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(
        record.controller_state,
        Some(NvLinkDomainState::Discovering)
    );
    assert_eq!(
        record.controller_state_version,
        Some(repeated.controller_state.version)
    );
    assert_eq!(record.deleted, repeated.deleted);
    assert_eq!(record.domain, domain);
}

#[crate::sqlx_test]
async fn rejected_creation_rolls_back_state_and_history(pool: sqlx::PgPool) {
    let mut domain = declaration(&pool).await;
    domain.members.push(domain.members[0].clone());
    let mut txn = pool.txn_begin().await.unwrap();
    assert!(create(&mut txn, &domain).await.is_err());
    txn.rollback().await.unwrap();
    assert!(
        super::super::find_ids(&pool, None)
            .await
            .unwrap()
            .is_empty()
    );
    let history_count: i64 = sqlx::query_scalar("SELECT count(*) FROM nvlink_domain_state_history")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(history_count, 0);
}

#[crate::sqlx_test]
async fn maintenance_jobs_round_trip_without_invalidating_the_iteration(pool: sqlx::PgPool) {
    use model::rack::{FirmwareUpgradeJob, NvosUpdateJob};

    let domain = declaration(&pool).await;
    let mut txn = pool.txn_begin().await.unwrap();
    create(&mut txn, &domain).await.unwrap();
    txn.commit().await.unwrap();
    let snapshot = find_snapshot(&pool, &domain.id).await.unwrap().unwrap();
    assert!(snapshot.firmware_upgrade_jobs.is_empty());
    assert!(snapshot.nvos_update_jobs.is_empty());

    let firmware = BTreeMap::from([
        (
            RackId::new("r1"),
            FirmwareUpgradeJob {
                job_id: Some("fw-1".into()),
                ..Default::default()
            },
        ),
        (
            RackId::new("r2"),
            FirmwareUpgradeJob {
                job_id: Some("fw-2".into()),
                ..Default::default()
            },
        ),
    ]);
    let nvos = BTreeMap::from([(
        RackId::new("r1"),
        NvosUpdateJob {
            job_id: Some("nvos-1".into()),
            ..Default::default()
        },
    )]);
    let mut txn = pool.txn_begin().await.unwrap();
    update_firmware_upgrade_jobs(&mut txn, &domain.id, &firmware)
        .await
        .unwrap();
    update_nvos_update_jobs(&mut txn, &domain.id, &nvos)
        .await
        .unwrap();
    // Job writes happen inside a handler iteration and must not invalidate its snapshot lock.
    assert_eq!(
        lock_snapshot(&mut txn, &snapshot).await.unwrap(),
        ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();

    let reloaded = find_snapshot(&pool, &domain.id).await.unwrap().unwrap();
    let job_ids = |jobs: &BTreeMap<RackId, FirmwareUpgradeJob>| {
        jobs.iter()
            .map(|(rack, job)| (rack.clone(), job.job_id.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(job_ids(&reloaded.firmware_upgrade_jobs), job_ids(&firmware));
    assert_eq!(
        reloaded.nvos_update_jobs[&RackId::new("r1")]
            .job_id
            .as_deref(),
        Some("nvos-1")
    );

    let mut txn = pool.txn_begin().await.unwrap();
    update_firmware_upgrade_jobs(&mut txn, &domain.id, &BTreeMap::new())
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let stored: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT firmware_upgrade_jobs FROM nvlink_domains WHERE id=$1")
            .bind(&domain.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, None);
    let cleared = find_snapshot(&pool, &domain.id).await.unwrap().unwrap();
    assert!(cleared.firmware_upgrade_jobs.is_empty());
    assert_eq!(cleared.nvos_update_jobs.len(), 1);
}

#[crate::sqlx_test]
async fn maintenance_initiator_failure_follows_its_domain(pool: sqlx::PgPool) {
    use model::nvlink_domain::nvlink_domain_maintenance_initiator;

    let domain = declaration(&pool).await;
    let mut txn = pool.txn_begin().await.unwrap();
    create(&mut txn, &domain).await.unwrap();
    txn.commit().await.unwrap();
    let failed = |initiator: String| {
        let pool = pool.clone();
        async move {
            maintenance_initiator_failed(
                &mut crate::db_read::PgPoolReader::from(pool),
                &initiator,
                Some(&RackId::new("rack-a")),
            )
            .await
            .unwrap()
        }
    };
    let domain_initiator = nvlink_domain_maintenance_initiator(&domain.id);

    let set_state = |state: NvLinkDomainState| {
        let pool = pool.clone();
        let id = domain.id.clone();
        async move {
            let version = find_snapshot(&pool, &id)
                .await
                .unwrap()
                .unwrap()
                .controller_state
                .version;
            let mut txn = pool.txn_begin().await.unwrap();
            assert_eq!(
                try_update_controller_state(&mut txn, &id, version, version.increment(), &state)
                    .await
                    .unwrap(),
                ConditionalWrite::Applied(())
            );
            txn.commit().await.unwrap();
        }
    };

    // A Domain outside Maintenance, such as one recreated with a deleted
    // Domain's ID, did not post the request.
    assert!(failed(domain_initiator.clone()).await);
    set_state(NvLinkDomainState::Maintenance {
        maintenance_state: model::rack::RackMaintenanceState::Completed,
    })
    .await;
    assert!(!failed(domain_initiator.clone()).await);
    // A Domain pending deletion will not finish the request.
    let mark_deleted = |deleted: bool| {
        sqlx::query("UPDATE nvlink_domains SET deleted = CASE WHEN $2 THEN now() END WHERE id = $1")
            .bind(&domain.id)
            .bind(deleted)
            .execute(&pool)
    };
    mark_deleted(true).await.unwrap();
    assert!(failed(domain_initiator.clone()).await);
    mark_deleted(false).await.unwrap();
    set_state(NvLinkDomainState::Error {
        cause: "domain failed".into(),
    })
    .await;
    assert!(failed(domain_initiator).await);
    // A removed Domain can never finish the request.
    assert!(
        failed(nvlink_domain_maintenance_initiator(&NvLinkDomainId::new(
            "missing"
        )))
        .await
    );

    // Neither can a rack outside Maintenance, since racks no longer run it.
    let rack_id = RackId::new("rack-a");
    let mut txn = pool.txn_begin().await.unwrap();
    let rack = crate::rack::create(
        &mut txn,
        &rack_id,
        None,
        &model::rack::RackConfig::default(),
        None,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    assert!(failed("rack-a".into()).await);
    let mut txn = pool.txn_begin().await.unwrap();
    assert_eq!(
        crate::rack::try_update_controller_state(
            &mut txn,
            &rack_id,
            rack.controller_state.version,
            rack.controller_state.version.increment(),
            &model::rack::RackState::Maintenance {
                maintenance_state: model::rack::RackMaintenanceState::Completed,
            },
        )
        .await
        .unwrap(),
        ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();
    assert!(!failed("rack-a".into()).await);
}
