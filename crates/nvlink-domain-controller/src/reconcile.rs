/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::time::Duration;

use db::TransactionVending;
use db::nvlink_domain::lifecycle;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

/// Create missing defaults independently of inventory discovery and Domain lifecycle scheduling.
pub async fn reconcile_default_domains(pool: PgPool, interval: Duration, stop: CancellationToken) {
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            result = reconcile_once(&pool) => {
                if let Err(error) = result {
                    tracing::error!(%error, "Failed to list rack groups for default Domain creation");
                }
            }
        }
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

async fn reconcile_once(pool: &PgPool) -> Result<(), db::DatabaseError> {
    for group in lifecycle::groups_without_domains(pool).await? {
        let result: Result<(), db::DatabaseError> = async {
            let mut txn = pool.txn_begin().await?;
            lifecycle::create_default_if_missing(&mut txn, &group).await?;
            txn.commit().await
        }
        .await;
        match result {
            Ok(()) => {}
            // The declaration cannot yield a Domain until an operator corrects it; later passes retry.
            Err(error @ db::DatabaseError::InvalidArgument(_)) => {
                tracing::warn!(%group, %error, "Skipping default NVLink Domain for undeclarable rack group");
            }
            Err(error) => {
                tracing::error!(%group, %error, "Failed to create default NVLink Domain");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use carbide_uuid::nvlink::NvLinkDomainId;
    use carbide_uuid::rack::RackGroupId;
    use model::nvlink_domain::NvLinkDomain;

    use super::*;

    #[carbide_macros::sqlx_test]
    async fn unresolvable_group_can_be_corrected_before_default_creation(pool: PgPool) {
        let group = RackGroupId::new("legacy");
        sqlx::query(r#"INSERT INTO expected_rack_groups (rack_group_id, topology, racks)
            VALUES ('legacy','NVL72','[{"rack_id":"rack-a","members":[{"id":"c1","type":"Compute","manufacturer":"NVIDIA"}]}]')"#)
            .execute(&pool).await.unwrap();
        reconcile_once(&pool).await.unwrap();
        assert!(
            db::nvlink_domain::find_ids(&pool, Some(&group))
                .await
                .unwrap()
                .is_empty()
        );
        let mut txn = pool.txn_begin().await.unwrap();
        let mut corrected = db::expected_rack_group::find_by_rack_group_id(&mut txn, &group)
            .await
            .unwrap()
            .unwrap();
        corrected.racks[0].members[0].position = Some(6);
        db::expected_rack_group::update(&mut txn, &corrected)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        reconcile_once(&pool).await.unwrap();
        let ids = db::nvlink_domain::find_ids(&pool, Some(&group))
            .await
            .unwrap();
        assert_eq!(ids.len(), 1);
        assert!(
            lifecycle::find_snapshot(&pool, &ids[0])
                .await
                .unwrap()
                .unwrap()
                .config
                .value
                .managed
        );
    }

    #[carbide_macros::sqlx_test]
    async fn legacy_rack_overlap_blocks_only_affected_defaults_until_corrected(pool: PgPool) {
        let a = RackGroupId::new("a");
        let b = RackGroupId::new("b");
        sqlx::query(
            r#"INSERT INTO expected_rack_groups (rack_group_id, topology, racks) VALUES
            ('a','NVL72','[{"rack_id":"rack-01","members":[{"id":"c1","type":"Compute","manufacturer":"NVIDIA","position":6}]}]'),
            ('b','NVL72','[{"rack_id":"rack-01","members":[{"id":"c1","type":"Compute","manufacturer":"NVIDIA","position":6}]}]'),
            ('c','NVL72','[{"rack_id":"rack-02","members":[{"id":"c1","type":"Compute","manufacturer":"NVIDIA","position":6}]}]')"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        reconcile_once(&pool).await.unwrap();
        assert_eq!(
            lifecycle::groups_without_domains(&pool).await.unwrap(),
            [a, b.clone()]
        );

        let mut txn = pool.txn_begin().await.unwrap();
        let mut corrected = db::expected_rack_group::find_by_rack_group_id(&mut txn, &b)
            .await
            .unwrap()
            .unwrap();
        corrected.racks[0].rack_id = carbide_uuid::rack::RackId::new("rack-03");
        db::expected_rack_group::update(&mut txn, &corrected)
            .await
            .unwrap();
        txn.commit().await.unwrap();

        reconcile_once(&pool).await.unwrap();
        assert!(
            lifecycle::groups_without_domains(&pool)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(lifecycle::find_ids(&pool).await.unwrap().len(), 3);
    }

    #[carbide_macros::sqlx_test]
    async fn reconcile_respects_concurrent_manual_creation_and_recreates_after_deletion(
        pool: PgPool,
    ) {
        let group = RackGroupId::new("manual");
        sqlx::query(r#"INSERT INTO expected_rack_groups (rack_group_id, topology, racks) VALUES ('manual','NVL72','[{"rack_id":"rack-m","members":[{"id":"c1","type":"Compute","manufacturer":"NVIDIA","position":6}]}]'), ('fresh','NVL72','[{"rack_id":"rack-f","members":[{"id":"c1","type":"Compute","manufacturer":"NVIDIA","position":6}]}]')"#)
            .execute(&pool).await.unwrap();
        let manual = NvLinkDomain {
            id: NvLinkDomainId::new(uuid::Uuid::new_v4().to_string()),
            rack_group_id: group.clone(),
            name: None,
            members: vec![],
        };
        let mut txn = pool.txn_begin().await.unwrap();
        lifecycle::create(&mut txn, &manual).await.unwrap();
        reconcile_once(&pool).await.unwrap();
        txn.commit().await.unwrap();
        let active = db::nvlink_domain::find_ids(&pool, None).await.unwrap();
        assert_eq!(active.len(), 2);
        assert_eq!(
            db::nvlink_domain::find_ids(&pool, Some(&group))
                .await
                .unwrap(),
            std::slice::from_ref(&manual.id)
        );

        let mut txn = pool.txn_begin().await.unwrap();
        db::nvlink_domain::delete(&mut txn, &manual.id)
            .await
            .unwrap();
        assert!(
            lifecycle::delete_pre_hardware(&mut txn, &manual.id)
                .await
                .unwrap()
        );
        txn.commit().await.unwrap();
        assert_eq!(
            lifecycle::groups_without_domains(&pool).await.unwrap(),
            std::slice::from_ref(&group)
        );
        reconcile_once(&pool).await.unwrap();
        let recreated = db::nvlink_domain::find_ids(&pool, Some(&group))
            .await
            .unwrap();
        assert_eq!(recreated.len(), 1);
        assert_ne!(recreated[0], manual.id);
        assert_eq!(lifecycle::find_ids(&pool).await.unwrap().len(), 2);
    }

    #[carbide_macros::sqlx_test]
    async fn group_without_trays_waits_for_its_first_tray(pool: PgPool) {
        let group = RackGroupId::new("empty");
        sqlx::query("INSERT INTO expected_rack_groups (rack_group_id, topology, racks) VALUES ('empty','NVL72','[]')")
            .execute(&pool).await.unwrap();
        reconcile_once(&pool).await.unwrap();
        assert!(
            db::nvlink_domain::find_ids(&pool, Some(&group))
                .await
                .unwrap()
                .is_empty()
        );

        let mut txn = pool.txn_begin().await.unwrap();
        let mut updated = db::expected_rack_group::find_by_rack_group_id(&mut txn, &group)
            .await
            .unwrap()
            .unwrap();
        updated.racks = vec![model::expected_rack_group::ExpectedRackGroupRack {
            rack_id: carbide_uuid::rack::RackId::new("rack-a"),
            members: vec![model::expected_rack_group::ExpectedRackGroupMember {
                position: Some(6),
                device_type: model::rack_type::RackCapabilityType::Compute,
                manufacturer: "NVIDIA".into(),
                id: "c1".into(),
            }],
        }];
        db::expected_rack_group::update(&mut txn, &updated)
            .await
            .unwrap();
        txn.commit().await.unwrap();

        reconcile_once(&pool).await.unwrap();
        assert_eq!(
            db::nvlink_domain::find_ids(&pool, Some(&group))
                .await
                .unwrap()
                .len(),
            1
        );
    }
}
