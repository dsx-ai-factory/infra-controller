/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use carbide_instrument::testing::MetricsCapture;
use carbide_machine_controller::config::FirmwareGlobal;
use carbide_machine_controller::handler::MAX_NEW_FIRMWARE_REPORTED_RESET_RETRIES;
use carbide_test_harness::CarbideConfig;
use carbide_test_harness::prelude::*;
use carbide_test_harness::test_support::fixture_config::FixtureDefault as _;
use model::firmware::FirmwareComponentType;
use model::machine::{HostReprovisionState, ManagedHostState, ScoutUpgradeResult};
use model::test_support::ManagedHostConfig;

use crate::env::Env;

struct TestContext {
    env: Env,
    mh: TestManagedHost,
}

impl TestContext {
    async fn init(pool: PgPool) -> Self {
        Self::init_with_runtime(pool, |_| {}).await
    }

    async fn init_with_runtime(pool: PgPool, configure: impl FnOnce(&mut CarbideConfig)) -> Self {
        Self::init_with_host(pool, configure, ManagedHostConfig::default()).await
    }

    async fn init_with_host(
        pool: PgPool,
        configure: impl FnOnce(&mut CarbideConfig),
        host_config: ManagedHostConfig,
    ) -> Self {
        let env = Env::builder(pool)
            .configure_runtime(configure)
            .build()
            .await;
        let domain = env.test_harness.test_domain().await;
        let network_controller = env.test_harness.network_controller();
        let underlay_segment = network_controller.create_underlay_segment(&domain).await;
        network_controller.create_admin_segment(&domain).await;
        let site_explorer = env.test_harness.default_test_site_explorer();
        let mh = env
            .test_harness
            .managed_host_builder(&site_explorer, underlay_segment)
            .with_config(host_config)
            .build()
            .await
            .0;
        Self { env, mh }
    }
}

trait TestManagedHostFirmwareExt {
    async fn put_in_waiting_for_scout_upgrade(
        &self,
        deadline: chrono::DateTime<chrono::Utc>,
        power_drains_needed: Option<u32>,
        result: Option<ScoutUpgradeResult>,
    );

    async fn put_in_new_firmware_reported_wait(
        &self,
        previous_reset_time: i64,
        reset_retry_count: u32,
    );

    async fn put_in_failed_firmware_upgrade(
        &self,
        report_time: chrono::DateTime<chrono::Utc>,
        retry_count: u32,
    );

    async fn blank_uefi_version(&self);
}

impl TestManagedHostFirmwareExt for TestManagedHost {
    async fn put_in_waiting_for_scout_upgrade(
        &self,
        deadline: chrono::DateTime<chrono::Utc>,
        power_drains_needed: Option<u32>,
        result: Option<ScoutUpgradeResult>,
    ) {
        self.advance_state(ManagedHostState::HostReprovision {
            reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
                upgrade_task_id: "scout-upgrade-task-id".to_string(),
                firmware_type: FirmwareComponentType::Bmc,
                final_version: "1.2.3".to_string(),
                power_drains_needed,
                started_at: chrono::Utc::now(),
                deadline,
                delivered_at: Some(chrono::Utc::now()),
                task_json: String::new(),
                result: result.map(Box::new),
            },
            retry_count: 0,
        })
        .await;
    }

    async fn put_in_new_firmware_reported_wait(
        &self,
        previous_reset_time: i64,
        reset_retry_count: u32,
    ) {
        self.advance_state(ManagedHostState::HostReprovision {
            reprovision_state: HostReprovisionState::NewFirmwareReportedWait {
                firmware_type: FirmwareComponentType::Uefi,
                firmware_number: Some(0),
                final_version: "1.13.2".to_string(),
                previous_reset_time: Some(previous_reset_time),
                reset_retry_count,
            },
            retry_count: 0,
        })
        .await;
    }

    async fn put_in_failed_firmware_upgrade(
        &self,
        report_time: chrono::DateTime<chrono::Utc>,
        retry_count: u32,
    ) {
        self.advance_state(ManagedHostState::HostReprovision {
            reprovision_state: HostReprovisionState::FailedFirmwareUpgrade {
                firmware_type: FirmwareComponentType::Bmc,
                report_time: Some(report_time),
                reason: Some("scout upgrade failed".to_string()),
            },
            retry_count,
        })
        .await;
    }

    /// Blanks the fixture's UEFI version the way some BMCs do right after an
    /// upgrade.
    async fn blank_uefi_version(&self) {
        let bmc_ip = self
            .host
            .machine()
            .await
            .status
            .bmc_info
            .ip_addr()
            .expect("fixture host should have a BMC address");
        let mut txn = self.api.txn_begin().await.unwrap();
        let mut endpoint = db::explored_endpoints::find_by_ips(txn.as_mut(), vec![bmc_ip])
            .await
            .unwrap()
            .pop()
            .expect("host Site Explorer report should exist");
        let mut blanked = 0;
        for inventory in endpoint
            .report
            .service
            .iter_mut()
            .flat_map(|service| service.inventories.iter_mut())
            .filter(|inventory| inventory.version.as_deref() == Some("1.12.0"))
        {
            inventory.version = Some("    ".to_string());
            blanked += 1;
        }
        assert!(blanked > 0, "fixture should report UEFI 1.12.0");
        assert_eq!(
            db::explored_endpoints::try_update(
                endpoint.address,
                endpoint.report_version,
                &endpoint.report,
                endpoint.waiting_for_explorer_refresh,
                txn.as_mut(),
            )
            .await
            .unwrap(),
            db::ConditionalWrite::Applied(()),
        );
        txn.commit().await.unwrap();
    }
}

#[sqlx_test]
async fn new_firmware_reported_wait_retries_reset_after_timeout(pool: PgPool) {
    let TestContext { mut env, mh } = TestContext::init(pool).await;
    mh.put_in_new_firmware_reported_wait(chrono::Utc::now().timestamp() - 31 * 60, 0)
        .await;

    env.run_single_iteration().await;

    let machine = mh.host.machine().await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = machine.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::NewFirmwareReportedWait {
        reset_retry_count, ..
    } = reprovision_state
    else {
        panic!("expected NewFirmwareReportedWait, got {reprovision_state:?}");
    };
    assert_eq!(*reset_retry_count, 1);
}

/// Right after an upgrade some BMCs list a component with a blank version until
/// they read it again. Blank is not an answer: the host keeps waiting for the new
/// version (and resets again once the wait runs out) instead of moving on as if the
/// component were no longer listed.
#[sqlx_test]
async fn new_firmware_reported_wait_treats_blank_versions_as_not_reported(pool: PgPool) {
    let TestContext { mut env, mh } = TestContext::init(pool).await;
    mh.put_in_new_firmware_reported_wait(chrono::Utc::now().timestamp() - 31 * 60, 0)
        .await;

    mh.blank_uefi_version().await;

    env.run_single_iteration().await;

    let machine = mh.host.machine().await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = machine.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::NewFirmwareReportedWait {
        reset_retry_count, ..
    } = reprovision_state
    else {
        panic!("expected NewFirmwareReportedWait, got {reprovision_state:?}");
    };
    assert_eq!(*reset_retry_count, 1);
}

/// An upgrade task that goes missing for too long sends the host back to the
/// repeat check with the component it was upgrading. A blank version there
/// means the upgrade was never confirmed, so the component is installed again.
#[sqlx_test]
async fn checking_firmware_repeat_reinstalls_upgraded_component_with_blank_version(pool: PgPool) {
    let TestContext { mut env, mh } = TestContext::init(pool).await;
    mh.advance_state(ManagedHostState::HostReprovision {
        reprovision_state: HostReprovisionState::CheckingFirmwareRepeatV2 {
            firmware_type: Some(FirmwareComponentType::Uefi),
            firmware_number: Some(0),
        },
        retry_count: 0,
    })
    .await;
    mh.blank_uefi_version().await;

    env.run_single_iteration_without_requeue().await;

    let machine = mh.host.machine().await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = machine.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::WaitingForUpload { firmware_type, .. } = reprovision_state else {
        panic!("expected WaitingForUpload, got {reprovision_state:?}");
    };
    assert_eq!(*firmware_type, FirmwareComponentType::Uefi);
}

#[sqlx_test]
async fn new_firmware_reported_wait_fails_after_reset_retry_limit(pool: PgPool) {
    let TestContext { mut env, mh } = TestContext::init(pool).await;
    mh.put_in_new_firmware_reported_wait(
        chrono::Utc::now().timestamp() - 31 * 60,
        MAX_NEW_FIRMWARE_REPORTED_RESET_RETRIES,
    )
    .await;

    env.run_single_iteration().await;

    let machine = mh.host.machine().await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = machine.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::FailedFirmwareUpgrade { reason, .. } = reprovision_state else {
        panic!("expected FailedFirmwareUpgrade, got {reprovision_state:?}");
    };
    let reason = reason.as_deref().unwrap_or_default();
    assert!(
        reason.contains("firmware version did not converge after completed update"),
        "unexpected reason: {reason}",
    );
    assert!(
        reason.contains("expected 1.13.2"),
        "unexpected reason: {reason}",
    );
    assert!(reason.contains("1.12.0"), "unexpected reason: {reason}");
}

#[sqlx_test]
async fn successful_scout_upgrade_transitions_to_reset_for_new_firmware(pool: PgPool) {
    let TestContext { mut env, mh } = TestContext::init(pool).await;
    mh.put_in_waiting_for_scout_upgrade(
        chrono::Utc::now() + chrono::TimeDelta::minutes(60),
        Some(1),
        Some(ScoutUpgradeResult {
            success: true,
            exit_code: 0,
            stdout: "ok".to_string(),
            stderr: String::new(),
            error: String::new(),
        }),
    )
    .await;

    env.run_single_iteration().await;

    let machine = mh.host.machine().await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = machine.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::ResetForNewFirmware {
        power_drains_needed,
        ..
    } = reprovision_state
    else {
        panic!("expected ResetForNewFirmware, got {reprovision_state:?}");
    };
    assert_eq!(*power_drains_needed, Some(1));
}

#[sqlx_test]
async fn failed_scout_upgrade_uses_error_as_reason(pool: PgPool) {
    let TestContext { mut env, mh } = TestContext::init(pool).await;
    mh.put_in_waiting_for_scout_upgrade(
        chrono::Utc::now() + chrono::TimeDelta::minutes(60),
        None,
        Some(ScoutUpgradeResult {
            success: false,
            exit_code: 1,
            stdout: String::new(),
            stderr: String::new(),
            error: "boom".to_string(),
        }),
    )
    .await;

    env.run_single_iteration().await;

    let machine = mh.host.machine().await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = machine.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::FailedFirmwareUpgrade { reason, .. } = reprovision_state else {
        panic!("expected FailedFirmwareUpgrade, got {reprovision_state:?}");
    };
    assert_eq!(reason.as_deref(), Some("boom"));
}

#[sqlx_test]
async fn failed_scout_upgrade_without_error_uses_exit_code(pool: PgPool) {
    let TestContext { mut env, mh } = TestContext::init(pool).await;
    mh.put_in_waiting_for_scout_upgrade(
        chrono::Utc::now() + chrono::TimeDelta::minutes(60),
        None,
        Some(ScoutUpgradeResult {
            success: false,
            exit_code: 7,
            stdout: String::new(),
            stderr: String::new(),
            error: String::new(),
        }),
    )
    .await;

    env.run_single_iteration().await;

    let machine = mh.host.machine().await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = machine.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::FailedFirmwareUpgrade { reason, .. } = reprovision_state else {
        panic!("expected FailedFirmwareUpgrade, got {reprovision_state:?}");
    };
    assert_eq!(
        reason.as_deref(),
        Some("scout upgrade failed with exit code 7"),
    );
}

#[sqlx_test]
async fn scout_upgrade_past_deadline_times_out(pool: PgPool) {
    let TestContext { mut env, mh } = TestContext::init(pool).await;
    mh.put_in_waiting_for_scout_upgrade(
        chrono::Utc::now() - chrono::TimeDelta::minutes(1),
        None,
        None,
    )
    .await;

    env.run_single_iteration().await;

    let machine = mh.host.machine().await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = machine.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::FailedFirmwareUpgrade { reason, .. } = reprovision_state else {
        panic!("expected FailedFirmwareUpgrade, got {reprovision_state:?}");
    };
    assert!(
        reason.as_deref().is_some_and(
            |reason| reason.starts_with("scout firmware upgrade completion report missing")
        ),
        "unexpected reason: {reason:?}",
    );
}

#[sqlx_test]
async fn scout_upgrade_waits_for_first_contact(pool: PgPool) {
    let TestContext { mut env, mh } = TestContext::init(pool.clone()).await;
    let started_at = chrono::Utc::now();
    let waiting = ManagedHostState::HostReprovision {
        retry_count: 1,
        reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
            upgrade_task_id: "pending-task".into(),
            firmware_type: FirmwareComponentType::Bmc,
            final_version: "1.2.3".into(),
            power_drains_needed: None,
            started_at,
            deadline: started_at + chrono::Duration::hours(1),
            delivered_at: None,
            task_json: String::new(),
            result: None,
        },
    };
    mh.advance_state(waiting.clone()).await;
    sqlx::query("UPDATE machines SET last_scout_contact_time = NULL WHERE id = $1")
        .bind(mh.host.id)
        .execute(&pool)
        .await
        .unwrap();
    env.run_single_iteration().await;
    assert_eq!(mh.host.machine().await.current_state(), &waiting);
}

#[sqlx_test]
async fn scout_upgrade_delivery_and_completion_have_independent_deadlines(pool: PgPool) {
    let TestContext { mut env, mh } = TestContext::init(pool).await;
    let now = chrono::Utc::now();
    for (scenario, started_at, delivered_at, completion_deadline, expected_reason) in [
        (
            "delivery expires independently",
            now - chrono::TimeDelta::minutes(31),
            None,
            now + chrono::TimeDelta::hours(1),
            "scout firmware task delivery timed out without contact",
        ),
        (
            "delivered task has no completion report",
            now - chrono::TimeDelta::minutes(5),
            Some(now - chrono::TimeDelta::minutes(4)),
            now - chrono::TimeDelta::minutes(1),
            "scout firmware upgrade completion report missing",
        ),
    ] {
        let state = ManagedHostState::HostReprovision {
            retry_count: 1,
            reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
                upgrade_task_id: scenario.into(),
                firmware_type: FirmwareComponentType::Bmc,
                final_version: "1.2.3".into(),
                power_drains_needed: None,
                started_at,
                deadline: completion_deadline,
                delivered_at,
                task_json: String::new(),
                result: None,
            },
        };
        mh.advance_state(state.clone()).await;
        env.run_single_iteration().await;
        let machine = mh.host.machine().await;
        let ManagedHostState::HostReprovision {
            retry_count,
            reprovision_state:
                HostReprovisionState::FailedFirmwareUpgrade {
                    reason: Some(reason),
                    report_time,
                    ..
                },
        } = machine.current_state()
        else {
            panic!("{scenario}: {:?}", machine.current_state())
        };
        assert!(reason.starts_with(expected_reason), "{scenario}: {reason}");
        assert!(report_time.is_some(), "{scenario}");
        assert_eq!(*retry_count, 1, "{scenario}");
    }
}

#[sqlx_test]
async fn scout_poll_starts_completion_budget_once(pool: PgPool) {
    let TestContext { mut env, mh } = TestContext::init(pool.clone()).await;
    for assigned in [false, true] {
        let started_at = chrono::Utc::now() - chrono::Duration::minutes(10);
        let budget = chrono::Duration::minutes(60);
        let task = rpc::scout_firmware_upgrade::ScoutFirmwareUpgradeTask {
            upgrade_task_id: format!("poll-task-{assigned}"),
            ..Default::default()
        };
        let waiting = HostReprovisionState::WaitingForScoutUpgrade {
            upgrade_task_id: task.upgrade_task_id.clone(),
            firmware_type: FirmwareComponentType::Bmc,
            final_version: "1.2.3".into(),
            power_drains_needed: Some(2),
            started_at,
            deadline: started_at + budget,
            delivered_at: None,
            task_json: serde_json::to_string(&task).unwrap(),
            result: None,
        };
        let wrap = |reprovision_state| {
            if assigned {
                ManagedHostState::Assigned {
                    instance_state: model::machine::InstanceState::HostReprovision {
                        reprovision_state,
                    },
                }
            } else {
                ManagedHostState::HostReprovision {
                    retry_count: 1,
                    reprovision_state,
                }
            }
        };
        mh.advance_state(wrap(waiting.clone())).await;
        sqlx::query("UPDATE machines SET last_scout_contact_time = NULL WHERE id = $1")
            .bind(mh.host.id)
            .execute(&pool)
            .await
            .unwrap();
        let response = env
            .test_harness
            .api()
            .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
                machine_id: Some(mh.host.id.into()),
                nic_firmware_site_cache_supported: false,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            response.action,
            Some(rpc::forge_agent_control_response::Action::FirmwareUpgrade(
                rpc::forge_agent_control_response::FirmwareUpgrade { task: Some(task) }
            ))
        );
        let contact = mh
            .host
            .machine()
            .await
            .status
            .last_scout_contact_time
            .unwrap();
        assert!(contact > started_at);
        let mut expected = waiting;
        if let HostReprovisionState::WaitingForScoutUpgrade {
            delivered_at,
            deadline,
            ..
        } = &mut expected
        {
            *delivered_at = Some(contact);
            *deadline = contact + budget;
        }
        assert_eq!(
            mh.host.machine().await.current_state(),
            &wrap(expected.clone())
        );
        env.run_single_iteration().await;
        assert_eq!(
            mh.host.machine().await.current_state(),
            &wrap(expected.clone())
        );
        env.test_harness
            .api()
            .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
                machine_id: Some(mh.host.id.into()),
                nic_firmware_site_cache_supported: false,
            }))
            .await
            .unwrap();
        env.run_single_iteration().await;
        assert_eq!(mh.host.machine().await.current_state(), &wrap(expected));
    }
}

#[sqlx_test]
async fn scout_delivery_contact_window(pool: PgPool) {
    let TestContext { mut env, mh } = TestContext::init(pool.clone()).await;
    let now =
        chrono::DateTime::from_timestamp_micros(chrono::Utc::now().timestamp_micros()).unwrap();
    let started_at = now - chrono::Duration::minutes(40);
    let budget = chrono::Duration::hours(2);
    for (label, contact, delivered) in [
        ("no contact", None, false),
        ("stale contact", Some(started_at), false),
        (
            "late contact",
            Some(started_at + chrono::Duration::minutes(31)),
            false,
        ),
        (
            "timely contact observed late",
            Some(started_at + chrono::Duration::minutes(20)),
            true,
        ),
        (
            "contact at cutoff",
            Some(started_at + chrono::Duration::minutes(30)),
            true,
        ),
    ] {
        let waiting = HostReprovisionState::WaitingForScoutUpgrade {
            upgrade_task_id: label.into(),
            firmware_type: FirmwareComponentType::Bmc,
            final_version: "1.2.3".into(),
            power_drains_needed: None,
            started_at,
            deadline: started_at + budget,
            delivered_at: None,
            task_json: String::new(),
            result: None,
        };
        mh.advance_state(ManagedHostState::HostReprovision {
            retry_count: 1,
            reprovision_state: waiting.clone(),
        })
        .await;
        sqlx::query("UPDATE machines SET last_scout_contact_time = $1 WHERE id = $2")
            .bind(contact)
            .bind(mh.host.id)
            .execute(&pool)
            .await
            .unwrap();
        env.run_single_iteration().await;
        let machine = mh.host.machine().await;
        if delivered {
            let mut expected = waiting;
            if let HostReprovisionState::WaitingForScoutUpgrade {
                delivered_at,
                deadline,
                ..
            } = &mut expected
            {
                *delivered_at = contact;
                *deadline = contact.unwrap() + budget;
            }
            assert_eq!(
                machine.current_state(),
                &ManagedHostState::HostReprovision {
                    retry_count: 1,
                    reprovision_state: expected,
                },
                "{label}"
            );
        } else {
            let ManagedHostState::HostReprovision {
                retry_count: 1,
                reprovision_state:
                    HostReprovisionState::FailedFirmwareUpgrade {
                        reason,
                        report_time,
                        ..
                    },
            } = machine.current_state()
            else {
                panic!("{label}: {:?}", machine.current_state());
            };
            assert_eq!(
                reason.as_deref(),
                Some(
                    format!(
                        "scout firmware task delivery timed out without contact (deadline {})",
                        started_at + chrono::Duration::minutes(30)
                    )
                    .as_str()
                ),
                "{label}"
            );
            assert!(report_time.is_some(), "{label}");
        }
    }
}

/// Drives the `FailedFirmwareUpgrade` arm through all three of its retry
/// outcomes: inside the retry interval nothing moves, past the interval one
/// retry is consumed and counted, and with the budget exhausted the machine
/// parks in the failure state without another count. The log side of the
/// retry emit is covered by the unit test next to the event declaration.
#[sqlx_test]
async fn failed_firmware_upgrade_retries_until_the_budget_is_exhausted(pool: PgPool) {
    const RETRIES_TOTAL: &str = "carbide_host_reprovision_retries_total";
    // Ages on both sides of a nondefault interval distinguish it from the production default.
    let retry_interval = chrono::TimeDelta::minutes(15);
    let TestContext { mut env, mh } = TestContext::init_with_runtime(pool, |config| {
        config.firmware_global.host_firmware_upgrade_retry_interval = retry_interval;
    })
    .await;
    let metrics = MetricsCapture::for_registry(env.test_harness.test_meter.registry());

    // Still inside the retry interval: the machine stays put and nothing is
    // counted.
    mh.put_in_failed_firmware_upgrade(chrono::Utc::now() - chrono::TimeDelta::minutes(10), 0)
        .await;
    env.run_single_iteration().await;
    let machine = mh.host.machine().await;
    let ManagedHostState::HostReprovision {
        reprovision_state,
        retry_count,
    } = machine.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    assert!(
        matches!(
            reprovision_state,
            HostReprovisionState::FailedFirmwareUpgrade { .. }
        ),
        "expected to remain in FailedFirmwareUpgrade, got {reprovision_state:?}",
    );
    assert_eq!(*retry_count, 0);
    assert_eq!(metrics.counter_delta(RETRIES_TOTAL, &[]), 0.0);

    // Past the retry interval with budget left: one retry is taken and
    // counted, and the consumed attempt lands in the state's retry_count.
    mh.put_in_failed_firmware_upgrade(chrono::Utc::now() - chrono::TimeDelta::minutes(20), 0)
        .await;
    env.run_single_iteration().await;
    let machine = mh.host.machine().await;
    let ManagedHostState::HostReprovision {
        reprovision_state,
        retry_count,
    } = machine.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    assert!(
        matches!(
            reprovision_state,
            HostReprovisionState::CheckingFirmwareV2 { .. }
        ),
        "expected CheckingFirmwareV2, got {reprovision_state:?}",
    );
    assert_eq!(*retry_count, 1);
    assert_eq!(metrics.counter_delta(RETRIES_TOTAL, &[]), 1.0);

    // Past the retry interval with the budget exhausted: the machine parks in
    // the failure state and the counter does not move again.
    mh.put_in_failed_firmware_upgrade(
        chrono::Utc::now() - chrono::TimeDelta::minutes(20),
        FirmwareGlobal::max_firmware_upgrade_retries_default(),
    )
    .await;
    env.run_single_iteration().await;
    let machine = mh.host.machine().await;
    let ManagedHostState::HostReprovision {
        reprovision_state,
        retry_count,
    } = machine.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    assert!(
        matches!(
            reprovision_state,
            HostReprovisionState::FailedFirmwareUpgrade { .. }
        ),
        "expected to remain in FailedFirmwareUpgrade, got {reprovision_state:?}",
    );
    assert_eq!(
        *retry_count,
        FirmwareGlobal::max_firmware_upgrade_retries_default()
    );
    assert_eq!(metrics.counter_delta(RETRIES_TOTAL, &[]), 1.0);
}

/// A cold artifact cache defers the upload. The controller must retain the
/// original request across subsequent checks instead of requiring the update
/// manager to issue another request five minutes later.
#[sqlx_test]
async fn cold_firmware_download_preserves_request_until_check_completes(pool: PgPool) {
    let cache = tempfile::tempdir().unwrap();
    let TestContext { mut env, mh } = TestContext::init_with_runtime(pool, |config| {
        config.firmware_global.firmware_download_cache_directory = cache.path().to_owned();
        // Isolate this BMC check from the default fixture's outdated UEFI
        // catalog. Runtime overrides merge with static components rather than
        // replacing them, so merely specifying ordering=[bmc] is insufficient.
        config.host_models.clear();
        config.firmware_global.firmware_directory = cache.path().to_owned();
    })
    .await;
    // The builder stops at discovery. Establish verified boot intent and
    // Ready state so handling reaches the firmware request gate.
    mh.advance_to_converged_ready().await;
    assert_eq!(
        mh.host.machine().await.current_state(),
        &ManagedHostState::Ready
    );

    // Keep a local listener open without answering TLS. This deterministically
    // holds the background download pending, with no external network service.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/firmware.bin", listener.local_addr().unwrap());
    let mut config: model::firmware::HostFirmwareConfig = serde_json::from_value(
        serde_json::json!({
            "vendor": "Dell",
            "model": "PowerEdge R750",
            "ordering": ["bmc"],
            "components": {"bmc": {
                "current_version_reported_as": "^Installed-__iDRACz$",
                "known_firmware": [{
                    "version": "99.5361.1",
                    "default": true,
                    "files": [{"url": url, "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}]
                }]
            }}
        }),
    ).unwrap();
    let mut txn = env.test_harness.db_txn().await;
    db::host_firmware_config::upsert(&mut txn, &config)
        .await
        .unwrap();
    db::host_machine_update::trigger_host_reprovisioning_request(
        &mut txn,
        "Automated",
        &mh.host.id,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let requested_at = mh
        .host
        .machine()
        .await
        .host_reprovision_requested
        .unwrap()
        .requested_at;

    for _ in 0..2 {
        env.run_single_iteration().await;
        let machine = mh.host.machine().await;
        assert_eq!(machine.current_state(), &ManagedHostState::Ready);
        assert_eq!(
            machine
                .host_reprovision_requested
                .as_ref()
                .map(|request| request.requested_at),
            Some(requested_at),
            "deferred download must retain the original request",
        );
    }
    // The download really was attempted, rather than an unrelated Ready guard
    // bypassing the firmware check.
    let (_connection, _) =
        tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();

    // An explicit completed check still clears the request. Use the fixture's
    // installed version so this tests completion without a simulated flash.
    config
        .components
        .get_mut(&FirmwareComponentType::Bmc)
        .unwrap()
        .known_firmware[0]
        .version = "5.10.20".to_string();
    let mut txn = env.test_harness.db_txn().await;
    db::host_firmware_config::upsert(&mut txn, &config)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    env.run_single_iteration().await;
    let machine = mh.host.machine().await;
    assert!(machine.host_reprovision_requested.is_none());
    let expected = ManagedHostState::HostInit {
        machine_state: model::machine::MachineState::WaitingForLockdown {
            lockdown_info: model::machine::LockdownInfo {
                state: model::machine::LockdownState::PollingLockdownStatus,
                mode: model::machine::LockdownMode::Enable,
            },
        },
    };
    assert_eq!(machine.current_state(), &expected);
    assert!(
        env.redfish_sim
            .lockdown_states()
            .contains(&libredfish::EnabledDisabled::Enabled),
        "completed firmware checks must restore lockdown before polling status"
    );

    // A host that is already locked down completes directly into Ready and
    // must also clear its request, without entering the lockdown handoff.
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Enabled);
    mh.advance_to_converged_ready().await;
    let mut txn = env.test_harness.db_txn().await;
    db::host_machine_update::trigger_host_reprovisioning_request(
        &mut txn,
        "Automated",
        &mh.host.id,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    env.run_single_iteration().await;
    let machine = mh.host.machine().await;
    assert_eq!(machine.current_state(), &ManagedHostState::Ready);
    assert!(machine.host_reprovision_requested.is_none());
}

#[sqlx_test]
async fn missing_firmware_config_reenables_lockdown_before_ready(pool: PgPool) {
    let cache = tempfile::tempdir().unwrap();
    let TestContext { mut env, mh } = TestContext::init_with_runtime(pool, |config| {
        config.host_models.clear();
        config.firmware_global.firmware_directory = cache.path().to_owned();
    })
    .await;
    mh.advance_to_converged_ready().await;
    assert_eq!(
        mh.host.machine().await.current_state(),
        &ManagedHostState::Ready
    );

    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);
    let mut txn = env.test_harness.db_txn().await;
    db::host_machine_update::trigger_host_reprovisioning_request(
        &mut txn,
        "Automated",
        &mh.host.id,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.run_single_iteration().await;
    let machine = mh.host.machine().await;
    assert!(machine.host_reprovision_requested.is_none());
    let expected = ManagedHostState::HostInit {
        machine_state: model::machine::MachineState::WaitingForLockdown {
            lockdown_info: model::machine::LockdownInfo {
                state: model::machine::LockdownState::PollingLockdownStatus,
                mode: model::machine::LockdownMode::Enable,
            },
        },
    };
    assert_eq!(machine.current_state(), &expected);
    assert!(
        env.redfish_sim
            .lockdown_states()
            .contains(&libredfish::EnabledDisabled::Enabled),
        "a firmware check with no config must restore lockdown before completing"
    );
}

#[sqlx_test]
async fn missing_firmware_config_keeps_lockdown_off_when_profile_disables_it(pool: PgPool) {
    let cache = tempfile::tempdir().unwrap();
    let mut host_config = ManagedHostConfig::default();
    let mut expected_machine_data = model::expected_machine::ExpectedMachineData {
        serial_number: host_config.serial.clone(),
        ..Default::default()
    };
    expected_machine_data
        .host_lifecycle_profile
        .disable_lockdown = Some(true);
    host_config.expected_machine_data = Some(expected_machine_data);
    let TestContext { mut env, mh } = TestContext::init_with_host(
        pool,
        |config| {
            config.host_models.clear();
            config.firmware_global.firmware_directory = cache.path().to_owned();
        },
        host_config,
    )
    .await;
    mh.advance_to_converged_ready().await;
    assert_eq!(
        mh.host.machine().await.current_state(),
        &ManagedHostState::Ready
    );

    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);
    let mut txn = env.test_harness.db_txn().await;
    db::host_machine_update::trigger_host_reprovisioning_request(
        &mut txn,
        "Automated",
        &mh.host.id,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.run_single_iteration().await;
    let machine = mh.host.machine().await;
    assert!(machine.host_reprovision_requested.is_none());
    assert_eq!(machine.current_state(), &ManagedHostState::Ready);
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|state| *state == libredfish::EnabledDisabled::Disabled),
        "a profile with disable_lockdown must keep lockdown off, got {:?}",
        env.redfish_sim.lockdown_states()
    );
}

/// An assigned host has no stored retry count, so
/// `max_firmware_upgrade_retries` does not apply to it. Even with the value 0
/// it retries after the retry interval.
#[sqlx_test]
async fn assigned_host_failed_firmware_upgrade_retries_with_zero_retry_limit(pool: PgPool) {
    let retry_interval = chrono::TimeDelta::minutes(15);
    let TestContext { mut env, mh } = TestContext::init_with_runtime(pool, |config| {
        config.firmware_global.host_firmware_upgrade_retry_interval = retry_interval;
        config.firmware_global.max_firmware_upgrade_retries = 0;
    })
    .await;
    // The controller handles `Assigned` states only for a host with an instance.
    crate::rack_firmware_upgrade::create_instance(&env.test_harness, &mh).await;

    mh.advance_state(ManagedHostState::Assigned {
        instance_state: model::machine::InstanceState::HostReprovision {
            reprovision_state: HostReprovisionState::FailedFirmwareUpgrade {
                firmware_type: FirmwareComponentType::Bmc,
                report_time: Some(chrono::Utc::now() - chrono::TimeDelta::minutes(20)),
                reason: Some("scout upgrade failed".to_string()),
            },
        },
    })
    .await;
    env.run_single_iteration().await;

    let machine = mh.host.machine().await;
    assert!(
        matches!(
            machine.current_state(),
            ManagedHostState::Assigned {
                instance_state: model::machine::InstanceState::HostReprovision {
                    reprovision_state: HostReprovisionState::CheckingFirmwareV2 { .. },
                },
            }
        ),
        "expected a retry (CheckingFirmwareV2), got {:?}",
        machine.current_state(),
    );
}
