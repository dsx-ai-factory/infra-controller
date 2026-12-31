/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::sync::Arc;

use carbide_rack::test_support::RmsSim;
use db::TransactionVending as _;
use db::nvlink_domain::lifecycle;
use model::machine::ManagedHostState;
use model::nvlink_domain::{
    NvLinkDomainSnapshot, NvLinkDomainState, nvlink_domain_maintenance_initiator,
};
use model::rack::{
    FirmwareProgressState, FirmwareUpgradeJob, FirmwareUpgradeState, MaintenanceActivity,
    MaintenanceScope, NvosUpdateState, RackMaintenanceState,
};
use model::rack_type::{RackProfile, RackProfileConfig};
use sqlx::PgPool;
use tokio::task::JoinSet;

use super::power_sequence::{fixture, host, insert_host, member, set_state, snapshot};
use super::{controller_with_services, test_services};

fn maintenance(maintenance_state: RackMaintenanceState) -> NvLinkDomainState {
    NvLinkDomainState::Maintenance { maintenance_state }
}

fn failed_with(after: &NvLinkDomainSnapshot, expected: &str) -> bool {
    matches!(&after.controller_state.value, NvLinkDomainState::Error { cause } if cause.contains(expected))
}

/// How operator requests start, terminate and end Domain maintenance.
#[carbide_macros::sqlx_test]
async fn operator_requests_drive_domain_maintenance(pool: PgPool) {
    struct Case {
        name: &'static str,
        state: NvLinkDomainState,
        scope: Option<MaintenanceScope>,
        /// Config flag the request API set alongside the request.
        flag: Option<&'static str>,
        check: fn(&NvLinkDomainSnapshot) -> bool,
    }
    let sot_scope = MaintenanceScope {
        activities: vec![MaintenanceActivity::FirmwareUpgrade {
            firmware_version: Some("{}".into()),
            components: vec![],
            force_update: false,
        }],
        ..Default::default()
    };
    let cases = [
        Case {
            name: "a request starts maintenance from Ready",
            state: NvLinkDomainState::Ready,
            scope: Some(MaintenanceScope::default()),
            flag: None,
            check: |after| {
                after.controller_state.value
                    == maintenance(RackMaintenanceState::FirmwareUpgrade {
                        rack_firmware_upgrade: FirmwareUpgradeState::Start,
                    })
                    && after.config.value.maintenance_requested.is_some()
            },
        },
        Case {
            name: "a request waits until its access tokens are stored",
            state: NvLinkDomainState::Ready,
            scope: Some(MaintenanceScope::default()),
            flag: Some("maintenance_credentials_pending"),
            check: |after| {
                after.controller_state.value == NvLinkDomainState::Ready
                    && after.config.value.maintenance_requested.is_some()
            },
        },
        Case {
            name: "Error waits for a request",
            state: NvLinkDomainState::Error {
                cause: "earlier failure".into(),
            },
            scope: None,
            flag: None,
            check: |after| failed_with(after, "earlier failure"),
        },
        Case {
            name: "termination fails the Domain and ends the request",
            state: maintenance(RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::WaitForComplete,
            }),
            scope: Some(MaintenanceScope::default()),
            flag: Some("maintenance_termination_requested"),
            check: |after| {
                failed_with(after, "terminated by operator")
                    && after.config.value.maintenance_requested.is_none()
                    && !after.config.value.maintenance_termination_requested
            },
        },
        Case {
            name: "a requested SOT without its access token fails before submission",
            state: maintenance(RackMaintenanceState::FirmwareUpgrade {
                rack_firmware_upgrade: FirmwareUpgradeState::Start,
            }),
            scope: Some(sot_scope),
            flag: None,
            check: |after| {
                super::firmware::assert_failed_machine(after, "rack-a", host(1));
                failed_with(
                    after,
                    "rack rack-a maintenance access token is not available",
                ) && after.config.value.maintenance_requested.is_none()
                    && after.firmware_upgrade_jobs.len() == 1
            },
        },
    ];

    let domain = fixture(&pool, vec![member(0, 1)]).await;
    insert_host(&pool, host(1), "rack-a", 1, ManagedHostState::Ready).await;
    sqlx::query("UPDATE racks SET rack_profile_id='profile' WHERE id='rack-a'")
        .execute(&pool)
        .await
        .unwrap();
    let rms = RmsSim::default();
    for case in cases {
        set_state(&pool, &domain.id, case.state, case.scope).await;
        if let Some(flag) = case.flag {
            sqlx::query(
                "UPDATE nvlink_domains SET config=jsonb_set(config, ARRAY[$2], 'true') WHERE id=$1",
            )
            .bind(&domain.id)
            .bind(flag)
            .execute(&pool)
            .await
            .unwrap();
        }
        let mut services = test_services(pool.clone());
        services.rack_profiles = Arc::new(RackProfileConfig {
            rack_profiles: [("profile".to_string(), RackProfile::default())].into(),
        });
        services.rack_firmware_update_manager = Some(Arc::new(
            component_manager::rms::rms_rack_firmware_update_manager(
                rms.as_rms_client().unwrap(),
                carbide_instrument::Instrumentation::noop(),
            ),
        ));
        let mut tasks = JoinSet::new();
        let mut controller = controller_with_services(&pool, &mut tasks, services).await;
        controller.run_single_iteration().await;
        drop(controller);
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        let after = snapshot(&pool, &domain.id).await;
        assert!((case.check)(&after), "{}: {after:?}", case.name);
    }
}

/// Deleting a Domain mid-maintenance withdraws the device requests it posted
/// and then removes the Domain, releasing its members. An ambiguous member
/// position does not stop the withdrawal.
#[carbide_macros::sqlx_test]
async fn deletion_withdraws_maintenance_and_removes_the_domain(pool: PgPool) {
    let domain = fixture(&pool, vec![member(0, 1)]).await;
    let machine_id = host(1);
    insert_host(&pool, machine_id, "rack-a", 1, ManagedHostState::Ready).await;
    insert_host(&pool, host(2), "rack-a", 1, ManagedHostState::Ready).await;
    set_state(
        &pool,
        &domain.id,
        maintenance(RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
        }),
        Some(MaintenanceScope::default()),
    )
    .await;
    let mut txn = pool.txn_begin().await.unwrap();
    db::host_machine_update::trigger_host_reprovisioning_request(
        txn.as_mut(),
        &nvlink_domain_maintenance_initiator(&domain.id),
        &machine_id,
    )
    .await
    .unwrap();
    db::nvlink_domain::delete(txn.as_mut(), &domain.id)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let mut tasks = JoinSet::new();
    let mut controller =
        controller_with_services(&pool, &mut tasks, test_services(pool.clone())).await;
    controller.run_single_iteration().await;
    let deleting = snapshot(&pool, &domain.id).await;
    assert_eq!(deleting.controller_state.value, NvLinkDomainState::Deleting);
    assert!(deleting.config.value.maintenance_requested.is_none());
    let requested: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT host_reprovisioning_requested FROM machines WHERE id=$1")
            .bind(machine_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(requested, None);

    controller.run_single_iteration().await;
    drop(controller);
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    assert!(
        lifecycle::find_snapshot(&pool, &domain.id)
            .await
            .unwrap()
            .is_none()
    );
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM nvlink_domain_members")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(members, 0);
}

/// Termination fails the racks still running and keeps finished results.
#[carbide_macros::sqlx_test]
async fn termination_keeps_finished_rack_jobs(pool: PgPool) {
    let domain = fixture(&pool, vec![member(0, 1)]).await;
    // An unknown device state must not prevent operator termination.
    insert_host(&pool, host(1), "rack-a", 1, ManagedHostState::Ready).await;
    sqlx::query(r#"UPDATE machines SET controller_state='{"state":"future-state"}' WHERE id=$1"#)
        .bind(host(1))
        .execute(&pool)
        .await
        .unwrap();
    set_state(
        &pool,
        &domain.id,
        maintenance(RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
        }),
        Some(MaintenanceScope::default()),
    )
    .await;
    let job = |status| FirmwareUpgradeJob {
        status: Some(status),
        ..Default::default()
    };
    let jobs = [
        ("rack-a", job(FirmwareProgressState::Completed)),
        ("rack-b", job(FirmwareProgressState::InProgress)),
    ]
    .into_iter()
    .map(|(rack, job)| (carbide_uuid::rack::RackId::new(rack), job))
    .collect();
    let mut txn = pool.txn_begin().await.unwrap();
    lifecycle::update_firmware_upgrade_jobs(txn.as_mut(), &domain.id, &jobs)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    sqlx::query(
        "UPDATE nvlink_domains SET config=jsonb_set(config,
        '{maintenance_termination_requested}', 'true') WHERE id=$1",
    )
    .bind(&domain.id)
    .execute(&pool)
    .await
    .unwrap();

    let mut tasks = JoinSet::new();
    let mut controller =
        controller_with_services(&pool, &mut tasks, test_services(pool.clone())).await;
    controller.run_single_iteration().await;
    drop(controller);
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let after = snapshot(&pool, &domain.id).await;
    assert!(failed_with(&after, "terminated by operator"), "{after:?}");
    assert!(after.config.maintenance_requested.is_none());
    assert!(!after.config.maintenance_termination_requested);
    let status = |rack| {
        after.firmware_upgrade_jobs[&carbide_uuid::rack::RackId::new(rack)]
            .status
            .clone()
    };
    assert_eq!(status("rack-a"), Some(FirmwareProgressState::Completed));
    assert_eq!(status("rack-b"), Some(FirmwareProgressState::Failed));
}

/// Deleting a Ready Domain ends a request that has not started and deletes
/// the access tokens stored for it.
#[carbide_macros::sqlx_test]
async fn deletion_from_ready_ends_the_pending_request(pool: PgPool) {
    use carbide_rack::firmware_object::rack_maintenance_access_token_key;
    use carbide_secrets::credentials::{CredentialReader, CredentialWriter, Credentials};

    let domain = fixture(&pool, vec![member(0, 1), member(1, 1)]).await;
    let scope = MaintenanceScope {
        activities: vec![MaintenanceActivity::FirmwareUpgrade {
            firmware_version: Some("{}".into()),
            components: vec![],
            force_update: false,
        }],
        ..Default::default()
    };
    set_state(&pool, &domain.id, NvLinkDomainState::Ready, Some(scope)).await;
    let credentials =
        Arc::new(carbide_secrets::test_support::credentials::TestCredentialManager::default());
    let racks = ["rack-a", "rack-b"].map(carbide_uuid::rack::RackId::new);
    for rack_id in &racks {
        credentials
            .set_credentials(
                &rack_maintenance_access_token_key(rack_id),
                &Credentials::UsernamePassword {
                    username: "access_token".into(),
                    password: "token".into(),
                },
            )
            .await
            .unwrap();
    }
    let mut txn = pool.txn_begin().await.unwrap();
    db::nvlink_domain::delete(txn.as_mut(), &domain.id)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let services = crate::NvLinkDomainStateHandlerServices {
        credential_manager: credentials.clone(),
        ..test_services(pool.clone())
    };
    let mut tasks = JoinSet::new();
    let mut controller = controller_with_services(&pool, &mut tasks, services).await;
    controller.run_single_iteration().await;
    drop(controller);
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let after = snapshot(&pool, &domain.id).await;
    assert_eq!(after.controller_state.value, NvLinkDomainState::Deleting);
    assert!(after.config.value.maintenance_requested.is_none());
    for rack_id in &racks {
        assert!(
            credentials
                .get_credentials(&rack_maintenance_access_token_key(rack_id))
                .await
                .unwrap()
                .is_none(),
            "token for {rack_id} was not deleted"
        );
    }
}

/// Every member rack is maintained with the profile of the Domain's member
/// rack at the lowest rack group index, whatever the other racks name.
#[carbide_macros::sqlx_test]
async fn domain_profile_comes_from_the_first_member_rack(pool: PgPool) {
    // Members list rack-b (index 1) before rack-a (index 0).
    let domain = fixture(&pool, vec![member(1, 1), member(0, 1)]).await;
    let mut services = test_services(pool.clone());
    services.rack_profiles = Arc::new(RackProfileConfig {
        rack_profiles: [("profile".to_string(), RackProfile::default())].into(),
    });
    for (profile_rack, found) in [("rack-a", true), ("rack-b", false)] {
        sqlx::query("UPDATE racks SET rack_profile_id = CASE WHEN id=$1 THEN 'profile' END")
            .bind(profile_rack)
            .execute(&pool)
            .await
            .unwrap();
        let profile = crate::firmware::domain_profile(&domain, &services)
            .await
            .unwrap();
        assert_eq!(profile.is_some(), found, "profile on {profile_rack}");
    }
}
