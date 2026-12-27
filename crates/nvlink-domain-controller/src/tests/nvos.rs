/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::collections::BTreeMap;
use std::sync::Arc;

use carbide_rack::test_support::RmsSim;
use carbide_secrets::credentials::{CredentialKey, CredentialWriter, Credentials};
use carbide_uuid::rack::RackId;
use db::TransactionVending as _;
use db::nvlink_domain::lifecycle;
use librms::protos::rack_manager as rms;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::nvlink_domain::{NvLinkDomainSnapshot, NvLinkDomainState};
use model::rack::{
    NvosPasswordUpdateState, NvosUpdateJob, NvosUpdateState, NvosUpdateSwitchStatus,
    RackMaintenanceState,
};
use model::rack_type::{
    RackCapabilitiesSet, RackCapabilitySwitch, RackHardwareTopology, RackProductFamily,
    RackProfile, RackProfileConfig,
};
use sqlx::PgPool;
use tokio::task::JoinSet;

use super::power_sequence::{fixture, member, set_state, snapshot};
use super::{controller_with_services, test_services};

const SWITCHES: [(&str, &str, &str); 3] = [
    (
        "sw100nsner0op5osl6n85t7772j010jmhafm934n7oej4mlome3okrn9b60",
        "rack-a",
        "02:00:00:00:00:01",
    ),
    (
        "sw100ntp3cjkejbr97jqsqmmge529nn3eicofll0eud2vipdk7285tk9220",
        "rack-a",
        "02:00:00:00:00:02",
    ),
    (
        "sw100nshf4ehjeut8iq4c7cs40rcsn87hgntk4m6rmcfq8a4dkq7h2bh6s0",
        "rack-b",
        "02:00:00:00:00:03",
    ),
];

fn wait_for_complete() -> NvLinkDomainState {
    NvLinkDomainState::Maintenance {
        maintenance_state: RackMaintenanceState::NVOSUpdate {
            nvos_update: NvosUpdateState::WaitForComplete,
        },
    }
}

fn password_update(after: &NvLinkDomainSnapshot, index: usize) -> NvosPasswordUpdateState {
    let (id, rack, _) = SWITCHES[index];
    after.nvos_update_jobs[&RackId::new(rack)]
        .switches
        .iter()
        .find(|switch| switch.node_id == id)
        .unwrap()
        .password_update
        .clone()
}

fn waiting_with(after: &NvLinkDomainSnapshot, expected: &str) -> bool {
    matches!(&after.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason.contains(expected))
}

async fn store_desired_password(credentials: &dyn CredentialWriter, index: usize) {
    credentials
        .set_credentials(
            &CredentialKey::SwitchNvosAdmin {
                bmc_mac_address: SWITCHES[index].2.parse().unwrap(),
            },
            &Credentials::UsernamePassword {
                username: "admin".into(),
                password: "desired".into(),
            },
        )
        .await
        .unwrap();
}

fn rotation_status(job_id: &str, state: rms::JobExecutionState) -> rms::GetJobStatusResponse {
    rms::GetJobStatusResponse {
        job_states: vec![rms::JobStatus {
            job_id: job_id.into(),
            execution_state: state as i32,
            ..Default::default()
        }],
    }
}

/// Recovery progress is kept per switch: an error on one switch or rack does
/// not discard a recovery handle another switch already holds, and a failed
/// recovery waits for the other racks before failing the Domain.
#[carbide_macros::sqlx_test]
async fn password_recovery_keeps_each_switch_progress(pool: PgPool) {
    let domain = fixture(&pool, vec![member(0, 1)]).await;
    for (id, rack, _) in SWITCHES {
        sqlx::query(
            "INSERT INTO switches (id, name, config, rack_id, controller_state)
            VALUES ($1, $1, '{}', $2, '{\"state\":\"ready\"}')",
        )
        .bind(id)
        .bind(rack)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE racks SET rack_profile_id='profile'")
        .execute(&pool)
        .await
        .unwrap();
    set_state(&pool, &domain.id, wait_for_complete(), None).await;
    let mut jobs = BTreeMap::<RackId, NvosUpdateJob>::new();
    for (id, rack, mac) in SWITCHES {
        jobs.entry(RackId::new(rack))
            .or_insert_with(|| NvosUpdateJob {
                job_id: Some(format!("image-{rack}")),
                status: Some("completed".into()),
                ..Default::default()
            })
            .switches
            .push(NvosUpdateSwitchStatus {
                node_id: id.into(),
                mac: mac.into(),
                bmc_ip: "192.0.2.1".into(),
                nvos_ip: "192.0.2.2".into(),
                status: "completed".into(),
                job_id: Some(format!("image-{id}")),
                error_message: None,
                password_update: NvosPasswordUpdateState::NotStarted,
            });
    }
    let mut txn = pool.txn_begin().await.unwrap();
    lifecycle::update_nvos_update_jobs(txn.as_mut(), &domain.id, &jobs)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let rms = RmsSim::default();
    let credentials =
        Arc::new(carbide_secrets::test_support::credentials::TestCredentialManager::default());
    // Only the first switch can start recovery; the others lack credentials.
    store_desired_password(credentials.as_ref(), 0).await;
    let mut services = test_services(pool.clone());
    services.credential_manager = credentials.clone();
    services.rack_profiles = Arc::new(RackProfileConfig {
        rack_profiles: [(
            "profile".to_string(),
            RackProfile {
                product_family: Some(RackProductFamily::Gb200),
                rack_hardware_topology: Some(RackHardwareTopology::Gb200Nvl72r1C2g4Topology),
                rack_capabilities: RackCapabilitiesSet {
                    switch: RackCapabilitySwitch {
                        vendor: Some("NVIDIA".to_string()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
        )]
        .into(),
    });
    services.nvos_update_manager = Some(Arc::new(component_manager::rms::rms_nvos_update_manager(
        rms.as_rms_client().unwrap(),
        carbide_instrument::Instrumentation::noop(),
    )));
    let mut tasks = JoinSet::new();
    let mut controller = controller_with_services(&pool, &mut tasks, services).await;

    controller.run_single_iteration().await;
    let after = snapshot(&pool, &domain.id).await;
    assert!(
        waiting_with(&after, "retrying after errors"),
        "{:?}",
        after.controller_state_outcome
    );
    let NvosPasswordUpdateState::InProgress { job_id } = password_update(&after, 0) else {
        panic!("{:?}", after.controller_state_outcome);
    };
    assert_eq!(
        password_update(&after, 1),
        NvosPasswordUpdateState::NotStarted
    );
    assert_eq!(
        password_update(&after, 2),
        NvosPasswordUpdateState::NotStarted
    );

    // The first switch resumes by its handle and fails; the others start now.
    store_desired_password(credentials.as_ref(), 1).await;
    store_desired_password(credentials.as_ref(), 2).await;
    rms.queue_get_job_status_response(Ok(rotation_status(&job_id, rms::JobExecutionState::Failed)))
        .await;
    controller.run_single_iteration().await;
    let polled = rms.submitted_get_job_status_requests().await;
    assert_eq!(
        polled
            .iter()
            .map(|request| request.job_id.as_str())
            .collect::<Vec<_>>(),
        vec![job_id.as_str()],
        "the accepted recovery is polled, not resubmitted"
    );
    let after = snapshot(&pool, &domain.id).await;
    assert_eq!(after.controller_state.value, wait_for_complete());
    assert!(
        waiting_with(&after, "switches settled"),
        "{:?}",
        after.controller_state_outcome
    );
    assert!(matches!(
        password_update(&after, 0),
        NvosPasswordUpdateState::Failed { .. }
    ));
    let started = [1, 2].map(|index| match password_update(&after, index) {
        NvosPasswordUpdateState::InProgress { job_id } => job_id,
        other => panic!("{other:?}"),
    });

    // Once every other recovery finishes, the recorded failure fails the Domain.
    for job_id in &started {
        rms.queue_get_job_status_response(Ok(rotation_status(
            job_id,
            rms::JobExecutionState::Completed,
        )))
        .await;
    }
    controller.run_single_iteration().await;
    drop(controller);
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let after = snapshot(&pool, &domain.id).await;
    assert!(
        matches!(&after.controller_state.value,
            NvLinkDomainState::Error { cause } if cause.contains("password recovery failed")),
        "{:?}",
        after.controller_state.value
    );
    assert_eq!(
        password_update(&after, 1),
        NvosPasswordUpdateState::Completed
    );
    assert_eq!(
        password_update(&after, 2),
        NvosPasswordUpdateState::Completed
    );
}
