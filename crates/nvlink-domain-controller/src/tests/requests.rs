/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::sync::Arc;

use carbide_rack::test_support::RmsSim;
use db::TransactionVending as _;
use db::nvlink_domain::lifecycle;
use model::machine::ManagedHostState;
use model::nvlink_domain::{NvLinkDomainSnapshot, NvLinkDomainState};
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
                failed_with(
                    after,
                    "rack rack-a maintenance access token is not available",
                ) && after.config.value.maintenance_requested.is_none()
                    && after.firmware_upgrade_jobs.is_empty()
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

/// Termination fails the racks still running and keeps finished results.
#[carbide_macros::sqlx_test]
async fn termination_keeps_finished_rack_jobs(pool: PgPool) {
    let domain = fixture(&pool, vec![member(0, 1)]).await;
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
    let status = |rack| {
        after.firmware_upgrade_jobs[&carbide_uuid::rack::RackId::new(rack)]
            .status
            .clone()
    };
    assert_eq!(status("rack-a"), Some(FirmwareProgressState::Completed));
    assert_eq!(status("rack-b"), Some(FirmwareProgressState::Failed));
}
