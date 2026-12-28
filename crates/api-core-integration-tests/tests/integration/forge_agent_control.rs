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

use carbide_api_core::AuthContext;
use carbide_authn::middleware::Principal;
use carbide_test_harness::TestNetworkSegment;
use carbide_test_harness::prelude::*;
use carbide_test_harness::test_support::fixture_config::FixtureDefault as _;
use model::firmware::FirmwareComponentType;
use model::machine::nic_firmware::baseline::NicFirmwareBaseline;
use model::machine::{
    CleanupContext, CleanupState, FailureCause, FailureDetails, FailureSource,
    HostReprovisionState, InstanceState, MachineState, ManagedHostState, MeasuringState, RetryInfo,
};
use model::test_support::ManagedHostConfig;
use model::test_support::nic_firmware::verified_card;
use rpc::forge::forge_agent_control_response::LegacyAction;
use rpc::forge_agent_control_response::Action;

trait DbMachineCleanupExt {
    async fn clear_cleanup_time(&self, txn: &mut db::Transaction<'_>);

    async fn update_cleanup_time(&self, txn: &mut db::Transaction<'_>);
}

impl DbMachineCleanupExt for model::machine::AnyMachine {
    async fn clear_cleanup_time(&self, txn: &mut db::Transaction<'_>) {
        db::machine::clear_cleanup_time(&self.id, txn.as_mut())
            .await
            .expect("machine cleanup time should be cleared");
    }

    async fn update_cleanup_time(&self, txn: &mut db::Transaction<'_>) {
        db::machine::update_cleanup_time(self, txn.as_mut())
            .await
            .expect("machine cleanup time should be updated");
    }
}

struct TestContext {
    env: TestHarness,
    mh: TestManagedHost,
    admin_segment: TestNetworkSegment,
}

async fn init(pool: PgPool) -> TestContext {
    let env = TestHarness::builder(pool)
        .with_sitewide_bmc_credentials()
        .build()
        .await;
    let domain = env.test_domain().await;
    let network_controller = env.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    let admin_segment = network_controller.create_admin_segment(&domain).await;
    let site_explorer = env.default_test_site_explorer();
    let (managed_host, _) = env
        .managed_host_builder(&site_explorer, underlay_segment)
        .with_config(ManagedHostConfig::default())
        .build()
        .await;
    TestContext {
        env,
        mh: managed_host,
        admin_segment,
    }
}

#[sqlx_test]
async fn host_reprovision_scout_upgrade_does_not_reset_without_cleanup_timestamp(pool: PgPool) {
    let TestContext { env, mh, .. } = init(pool).await;
    let upgrade_task_id = uuid::Uuid::new_v4().to_string();
    let task_json = serde_json::json!({
        "upgrade_task_id": &upgrade_task_id,
        "component_type": "bmc",
        "target_version": "1.2.3",
        "script": {
            "url": "http://pxe/scripts/upgrade.sh",
            "sha256": "script-sha",
        },
        "execution_timeout_seconds": 30,
        "artifact_download_timeout_seconds": 10,
        "file_artifacts": [{
            "url": "http://pxe/firmware.bin",
            "sha256": "firmware-sha",
        }],
    })
    .to_string();

    let state = ManagedHostState::HostReprovision {
        reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
            upgrade_task_id,
            firmware_type: FirmwareComponentType::Bmc,
            final_version: "1.2.3".to_string(),
            power_drains_needed: None,
            started_at: chrono::Utc::now(),
            deadline: chrono::Utc::now() + chrono::TimeDelta::minutes(60),
            delivered_at: None,
            task_json,
            result: None,
        },
        retry_count: 0,
    };

    let mut txn = env.db_txn().await;
    let host = mh.host.db_machine(&mut txn).await;
    host.advance_state(&mut txn, state).await;
    host.clear_cleanup_time(&mut txn).await;
    txn.commit().await.unwrap();

    mh.host.reboot_completed().await;
    let response = mh.host.forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::FirmwareUpgrade(_))));
    assert_eq!(response.legacy_action, LegacyAction::FirmwareUpgrade as i32);
}

#[sqlx_test]
async fn assigned_discovery_boot_does_not_reset_without_cleanup_timestamp(pool: PgPool) {
    let TestContext { env, mh, .. } = init(pool).await;
    let state = ManagedHostState::Assigned {
        instance_state: InstanceState::BootingWithDiscoveryImage {
            retry: RetryInfo { count: 0 },
        },
    };

    let mut txn = env.db_txn().await;
    let host = mh.host.db_machine(&mut txn).await;
    host.advance_state(&mut txn, state).await;
    host.clear_cleanup_time(&mut txn).await;
    txn.commit().await.unwrap();

    let host = mh.host.machine().await;
    assert!(host.status.last_cleanup_time.is_none());

    mh.host.reboot_completed().await;
    let response = mh.host.forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(response.legacy_action, LegacyAction::Noop as i32);
}

#[sqlx_test]
async fn waiting_for_scout_upgrade_returns_task_without_cleanup_timestamp(pool: PgPool) {
    let TestContext { env, mh, .. } = init(pool.clone()).await;
    let upgrade_task_id = uuid::Uuid::new_v4().to_string();
    let task_json = serde_json::json!({
        "upgrade_task_id": &upgrade_task_id,
        "component_type": "bmc",
        "target_version": "1.2.3",
        "script": {
            "url": "https://pxe/scripts/upgrade.sh?signature=sample-script",
            "sha256": "script-sha",
        },
        "execution_timeout_seconds": 30,
        "artifact_download_timeout_seconds": 10,
        "file_artifacts": [{
            "url": "https://pxe/firmware.bin?signature=sample-image",
            "sha256": "firmware-sha",
        }],
    })
    .to_string();

    let mut txn = env.db_txn().await;
    let host = mh.host.db_machine(&mut txn).await;
    let waiting_state = ManagedHostState::HostReprovision {
        reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
            upgrade_task_id: upgrade_task_id.clone(),
            firmware_type: FirmwareComponentType::Bmc,
            final_version: "1.2.3".to_string(),
            power_drains_needed: None,
            started_at: chrono::Utc::now(),
            deadline: chrono::Utc::now() + chrono::TimeDelta::minutes(60),
            delivered_at: None,
            task_json: task_json.clone(),
            result: None,
        },
        retry_count: 0,
    };
    host.advance_state(&mut txn, waiting_state).await;
    // Handing out a BMC upgrade must preserve an already verified CX7.
    let before = NicFirmwareBaseline {
        cards: vec![verified_card("cx7-card", "ConnectX7")],
        ..Default::default()
    };
    db::nic_firmware::baseline::update(&mut txn, mh.host.id, |record| *record = before.clone())
        .await
        .unwrap();
    host.clear_cleanup_time(&mut txn).await;
    txn.commit().await.unwrap();

    let host = mh.host.machine().await;
    assert!(host.status.last_cleanup_time.is_none());

    let response = mh.host.forge_agent_control().await;
    let Some(Action::FirmwareUpgrade(firmware_upgrade)) = response.action.as_ref() else {
        panic!("expected typed firmware upgrade action");
    };
    let task = firmware_upgrade.task.as_ref().expect("typed task");
    assert_eq!(
        db::nic_firmware::baseline::find(&pool, mh.host.id)
            .await
            .unwrap(),
        Some(before)
    );
    let legacy_pair = response
        .data
        .as_ref()
        .expect("legacy data")
        .pair
        .iter()
        .find(|pair| pair.key == "firmware_upgrade_task")
        .expect("legacy firmware_upgrade_task");

    assert_eq!(response.legacy_action, LegacyAction::FirmwareUpgrade as i32);
    assert_eq!(task.component_type, "bmc");
    assert_eq!(task.target_version, "1.2.3");
    assert_eq!(task.upgrade_task_id, upgrade_task_id);
    assert_eq!(
        task.script.as_ref().expect("script").url,
        "https://pxe/scripts/upgrade.sh?signature=sample-script"
    );
    assert_eq!(
        task.file_artifacts[0].url,
        "https://pxe/firmware.bin?signature=sample-image"
    );
    assert_eq!(task.file_artifacts[0].sha256, "firmware-sha");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&legacy_pair.value).unwrap(),
        serde_json::from_str::<serde_json::Value>(&task_json).unwrap()
    );
}

#[sqlx_test]
async fn assigned_waiting_for_scout_upgrade_returns_task(pool: PgPool) {
    use carbide_machine_controller::handler::FIRMWARE_UPGRADE_SCOUT_DELIVERY_TIMEOUT;
    use db::db_read::PgPoolReader;

    let TestContext { mh, env, .. } = init(pool.clone()).await;
    let cx7 = verified_card("cx7-card", "ConnectX7");
    let other = verified_card("bluefield-card", "BlueField-3");
    let before = NicFirmwareBaseline {
        cards: vec![cx7.clone(), other.clone()],
        ..Default::default()
    };
    sqlx::query("UPDATE machines SET nic_firmware_baseline = $2 WHERE id = $1")
        .bind(mh.host.id)
        .bind(sqlx::types::Json(&before))
        .execute(&pool)
        .await
        .unwrap();
    let upgrade_task_id = uuid::Uuid::new_v4().to_string();
    let task_json = serde_json::json!({
        "upgrade_task_id": &upgrade_task_id,
        "component_type": "cx7",
        "target_version": "28.47.2682",
        "script": {
            "url": "http://pxe/scripts/cx7_upgrade.sh",
            "sha256": "script-sha",
        },
        "execution_timeout_seconds": 7200,
        "artifact_download_timeout_seconds": 600,
        "file_artifacts": [{
            "url": "http://pxe/cx7.bin",
            "sha256": "firmware-sha",
        }],
    })
    .to_string();
    let started_at = chrono::Utc::now();
    let deadline = started_at + chrono::TimeDelta::minutes(60);
    mh.advance_state(ManagedHostState::Assigned {
        instance_state: InstanceState::HostReprovision {
            reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
                upgrade_task_id: upgrade_task_id.clone(),
                firmware_type: FirmwareComponentType::Cx7,
                final_version: "28.47.2682".to_string(),
                power_drains_needed: Some(1),
                started_at,
                deadline,
                delivered_at: None,
                task_json,
                result: None,
            },
        },
    })
    .await;

    let request = |principal| {
        let mut request = tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
            machine_id: Some(mh.host.id.into()),
            ..Default::default()
        });
        let mut auth = AuthContext::default();
        auth.principals.push(principal);
        request.extensions_mut().insert(auth);
        request
    };

    let initial = mh.host.machine().await;
    // Neither a different machine nor an unrelated service can obtain this host's task.
    for principal in [
        Principal::SpiffeMachineIdentifier(mh.dpu(0).id.to_string()),
        Principal::SpiffeServiceIdentifier("nico-dns".into()),
    ] {
        let error = env
            .api()
            .forge_agent_control(request(principal))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::PermissionDenied);
        assert_eq!(
            db::nic_firmware::baseline::find(&pool, mh.host.id)
                .await
                .unwrap()
                .as_ref(),
            Some(&before)
        );
    }

    // Model the writer a Scout poll is actually waiting for. A new baseline locks
    // the host row; completing the task also locks its state history first.
    let poll_behind_writer = async |start, end, finish_task| {
        let mut holder = pool.begin().await.unwrap();
        let blocked_on = if finish_task {
            db::machine::update_state(&mut holder, &mh.host.id, &ManagedHostState::Ready)
                .await
                .unwrap();
            "SELECT pg_advisory_xact_lock"
        } else {
            "controller_state_version = $2 FOR UPDATE"
        };
        let holder_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        sqlx::query("UPDATE machines SET nic_firmware_baseline = $2 WHERE id = $1")
            .bind(mh.host.id)
            .bind(sqlx::types::Json(&before))
            .execute(&mut *holder)
            .await
            .unwrap();
        let (clock, time) = tokio::sync::watch::channel(start);
        let poll = env.api().forge_agent_control_with_firmware_clock(
            request(Principal::SpiffeMachineIdentifier(mh.host.id.to_string())),
            || *time.borrow(),
        );
        tokio::pin!(poll);
        let mut reader = PgPoolReader::from(pool.clone());
        tokio::select! {
            _ = &mut poll => panic!("poll should be waiting for the CX7 handout lock"),
            _ = db::test_support::postgres::wait_for_blocked_query(
                &mut reader, holder_pid, blocked_on,
            ) => {}
        }
        clock.send(end).unwrap();
        holder.commit().await.unwrap();
        poll.await.map(|reply| reply.into_inner().action)
    };
    // Without an earlier delivery, even a timely heartbeat would tell the
    // controller that this expired first poll gave Scout the upgrade task.
    let after_expiry =
        deadline + FIRMWARE_UPGRADE_SCOUT_DELIVERY_TIMEOUT + chrono::TimeDelta::seconds(1);
    let withheld = poll_behind_writer(started_at, after_expiry, false)
        .await
        .unwrap();
    assert!(matches!(withheld, Some(Action::Noop(_))));
    let skipped = mh.host.machine().await;
    assert_eq!(skipped.current_state(), initial.current_state());
    assert_eq!(
        skipped.status.last_scout_contact_time,
        initial.status.last_scout_contact_time
    );
    assert_eq!(
        db::nic_firmware::baseline::find(&pool, mh.host.id)
            .await
            .unwrap()
            .as_ref(),
        Some(&before)
    );

    // Machine-a-tron is also authorized by ForgeAgentControl's endpoint policy.
    let response = env
        .api()
        .forge_agent_control(request(Principal::SpiffeServiceIdentifier(
            "machine-a-tron".into(),
        )))
        .await
        .unwrap()
        .into_inner();
    let Some(Action::FirmwareUpgrade(firmware_upgrade)) = response.action else {
        panic!("expected typed firmware upgrade action");
    };
    let task = firmware_upgrade.task.expect("typed task");
    // A lost task reply cannot leave a potentially flashed CX7 approved, and a
    // fabric firmware reprovision has no reason to dirty the other NIC family.
    let sqlx::types::Json(after): sqlx::types::Json<NicFirmwareBaseline> =
        sqlx::query_scalar("SELECT nic_firmware_baseline FROM machines WHERE id = $1")
            .bind(mh.host.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(after.cards, before.cards);
    assert_eq!(after.writes.len(), 1);
    assert_eq!(after.writes[0].identity, cx7.identity);

    assert_eq!(response.legacy_action, LegacyAction::FirmwareUpgrade as i32);
    assert_eq!(task.component_type, "cx7");
    assert_eq!(task.target_version, "28.47.2682");
    assert_eq!(task.upgrade_task_id, upgrade_task_id);

    // A repeat poll can reach the host lock before completion expires and
    // acquire it afterwards. Its no-op must leave the latest approvals intact.
    let delivered = mh.host.machine().await;
    let ManagedHostState::Assigned {
        instance_state:
            InstanceState::HostReprovision {
                reprovision_state:
                    HostReprovisionState::WaitingForScoutUpgrade {
                        delivered_at: Some(_),
                        deadline,
                        ..
                    },
            },
    } = delivered.current_state()
    else {
        panic!("the first poll should have recorded delivery");
    };
    let expired = poll_behind_writer(
        *deadline,
        *deadline + chrono::TimeDelta::milliseconds(1),
        false,
    )
    .await
    .unwrap();
    assert!(matches!(expired, Some(Action::Noop(_))));
    assert_eq!(
        mh.host.machine().await.current_version(),
        delivered.current_version()
    );
    assert_eq!(
        db::nic_firmware::baseline::find(&pool, mh.host.id)
            .await
            .unwrap()
            .as_ref(),
        Some(&before)
    );

    // A timely poll that loses its task to a controller transition cannot
    // return the old task or mark a newly verified CX7 as possibly flashed.
    let stale = poll_behind_writer(*deadline, *deadline, true)
        .await
        .unwrap_err();
    assert_eq!(stale.code(), tonic::Code::Aborted);
    assert_eq!(
        mh.host.machine().await.current_state(),
        &ManagedHostState::Ready
    );
    assert_eq!(
        db::nic_firmware::baseline::find(&pool, mh.host.id)
            .await
            .unwrap()
            .as_ref(),
        Some(&before)
    );
}

#[sqlx_test]
async fn invalid_json_falls_back_to_noop(pool: PgPool) {
    let TestContext { env, mh, .. } = init(pool).await;
    let mut txn = env.db_txn().await;
    let host = mh.host.db_machine(&mut txn).await;
    let waiting_state = ManagedHostState::HostReprovision {
        reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
            upgrade_task_id: uuid::Uuid::new_v4().to_string(),
            firmware_type: FirmwareComponentType::Bmc,
            final_version: "1.2.3".to_string(),
            power_drains_needed: None,
            started_at: chrono::Utc::now(),
            deadline: chrono::Utc::now() + chrono::TimeDelta::minutes(60),
            delivered_at: None,
            task_json: "{not valid json".to_string(),
            result: None,
        },
        retry_count: 0,
    };
    host.advance_state(&mut txn, waiting_state).await;
    txn.commit().await.unwrap();

    let response = mh.host.forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(response.legacy_action(), LegacyAction::Noop);
}

#[sqlx_test]
async fn host_init_returns_retry(pool: PgPool) {
    let TestContext { env: _env, mh, .. } = init(pool).await;
    mh.advance_state(ManagedHostState::HostInit {
        machine_state: MachineState::Init,
    })
    .await;

    let response = mh.host.forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Retry(_))));
    assert_eq!(response.legacy_action(), LegacyAction::Retry);
}

#[sqlx_test]
async fn waiting_for_discovery_without_cleanup_returns_retry(pool: PgPool) {
    let TestContext {
        env,
        mut mh,
        admin_segment,
    } = init(pool).await;
    mh.host.discover_primary_iface(admin_segment).await;
    mh.advance_state(ManagedHostState::HostInit {
        machine_state: MachineState::WaitingForDiscovery,
    })
    .await;

    let mut txn = env.db_txn().await;
    let host = mh.host.db_machine(&mut txn).await;
    host.clear_cleanup_time(&mut txn).await;
    txn.commit().await.unwrap();

    let response = mh.host.forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Retry(_))));
    assert_eq!(response.legacy_action(), LegacyAction::Retry);
}

#[sqlx_test]
async fn waiting_for_discovery_after_cleanup_returns_discovery(pool: PgPool) {
    let TestContext {
        env,
        mut mh,
        admin_segment,
    } = init(pool).await;
    mh.host.discover_primary_iface(admin_segment).await;
    mh.advance_state(ManagedHostState::HostInit {
        machine_state: MachineState::WaitingForDiscovery,
    })
    .await;

    let mut txn = env.db_txn().await;
    let host = mh.host.db_machine(&mut txn).await;
    host.update_cleanup_time(&mut txn).await;
    txn.commit().await.unwrap();

    let response = mh.host.forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Discovery(_))));
    assert_eq!(response.legacy_action(), LegacyAction::Discovery);
}

#[sqlx_test]
async fn waiting_for_cleanup_without_completed_cleanup_returns_reset(pool: PgPool) {
    let TestContext { env, mh, .. } = init(pool).await;
    mh.advance_state(ManagedHostState::WaitingForCleanup {
        cleanup_state: CleanupState::HostCleanup {
            boss_controller_id: None,
        },
        cleanup_context: CleanupContext::InitialDiscovery,
    })
    .await;

    let mut txn = env.db_txn().await;
    let host = mh.host.db_machine(&mut txn).await;
    host.clear_cleanup_time(&mut txn).await;
    txn.commit().await.unwrap();

    let response = mh.host.forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Reset(_))));
    assert_eq!(response.legacy_action(), LegacyAction::Reset);
}

#[sqlx_test]
async fn waiting_for_cleanup_after_cleanup_returns_noop(pool: PgPool) {
    let TestContext { env, mh, .. } = init(pool).await;
    mh.advance_state(ManagedHostState::WaitingForCleanup {
        cleanup_state: CleanupState::HostCleanup {
            boss_controller_id: None,
        },
        cleanup_context: CleanupContext::InitialDiscovery,
    })
    .await;

    let mut txn = env.db_txn().await;
    let host = mh.host.db_machine(&mut txn).await;
    host.update_cleanup_time(&mut txn).await;
    txn.commit().await.unwrap();

    let response = mh.host.forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(response.legacy_action(), LegacyAction::Noop);
}

#[sqlx_test]
async fn failed_discovery_returns_discovery(pool: PgPool) {
    let TestContext { env: _env, mh, .. } = init(pool).await;
    mh.advance_state(ManagedHostState::Failed {
        details: FailureDetails {
            cause: FailureCause::Discovery {
                err: "host discovery failed".to_string(),
            },
            failed_at: chrono::Utc::now(),
            source: FailureSource::Scout,
        },
        machine_id: mh.host.id.into(),
        retry_count: 0,
    })
    .await;

    let response = mh.host.forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Discovery(_))));
    assert_eq!(response.legacy_action(), LegacyAction::Discovery);
}

#[sqlx_test]
async fn waiting_for_measurements_returns_measure(pool: PgPool) {
    let TestContext { env: _env, mh, .. } = init(pool).await;
    mh.advance_state(ManagedHostState::Measuring {
        measuring_state: MeasuringState::WaitingForMeasurements,
    })
    .await;

    let response = mh.host.forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Measure(_))));
    assert_eq!(response.legacy_action(), LegacyAction::Measure);
}

#[sqlx_test]
async fn ready_returns_noop(pool: PgPool) {
    let TestContext { env: _env, mh, .. } = init(pool).await;
    mh.advance_to_converged_ready().await;

    let response = mh.host.forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(response.legacy_action(), LegacyAction::Noop);
}

#[sqlx_test]
async fn firmware_poll_uses_delivery_and_completion_windows(pool: PgPool) {
    let TestContext { env, mh, .. } = init(pool.clone()).await;
    let now = chrono::Utc::now();
    for (
        label,
        age_minutes,
        contact_age_minutes,
        delivered_age_minutes,
        budget_minutes,
        returns_task,
    ) in [
        ("awaiting first delivery", 10, None, None, 60, true),
        ("delivery expired", 40, None, None, 60, false),
        ("contact awaiting controller", 40, Some(20), None, 30, true),
        ("inferred completion expired", 60, Some(40), None, 30, false),
        ("recorded delivery", 40, None, Some(20), 60, true),
        ("recorded completion expired", 60, None, Some(40), 30, false),
    ] {
        let started_at = now - chrono::Duration::minutes(age_minutes);
        let delivered_at = delivered_age_minutes.map(|age| now - chrono::Duration::minutes(age));
        let task = rpc::scout_firmware_upgrade::ScoutFirmwareUpgradeTask {
            upgrade_task_id: label.into(),
            ..Default::default()
        };
        mh.advance_state(ManagedHostState::HostReprovision {
            retry_count: 0,
            reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
                upgrade_task_id: task.upgrade_task_id.clone(),
                firmware_type: FirmwareComponentType::Bmc,
                final_version: "1.2.3".into(),
                power_drains_needed: None,
                started_at,
                deadline: delivered_at.unwrap_or(started_at)
                    + chrono::Duration::minutes(budget_minutes),
                delivered_at,
                task_json: serde_json::to_string(&task).unwrap(),
                result: None,
            },
        })
        .await;
        sqlx::query("UPDATE machines SET last_scout_contact_time = $1 WHERE id = $2")
            .bind(contact_age_minutes.map(|age| now - chrono::Duration::minutes(age)))
            .bind(mh.host.id)
            .execute(&pool)
            .await
            .unwrap();
        let response = env
            .api()
            .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
                machine_id: Some(mh.host.id.into()),
                nic_firmware_site_cache_supported: false,
            }))
            .await
            .unwrap()
            .into_inner();
        if returns_task {
            assert_eq!(
                response.action,
                Some(Action::FirmwareUpgrade(
                    rpc::forge_agent_control_response::FirmwareUpgrade { task: Some(task) }
                )),
                "{label}"
            );
            let machine = mh.host.machine().await;
            let ManagedHostState::HostReprovision {
                reprovision_state:
                    HostReprovisionState::WaitingForScoutUpgrade {
                        delivered_at: Some(recorded),
                        deadline,
                        ..
                    },
                ..
            } = machine.current_state()
            else {
                panic!("{label}: delivery was not persisted");
            };
            let expected_contact = delivered_at
                .or_else(|| contact_age_minutes.map(|age| now - chrono::Duration::minutes(age)))
                .unwrap_or(machine.status.last_scout_contact_time.unwrap());
            // PostgreSQL stores microsecond precision for the contact column.
            assert_eq!(
                recorded.timestamp_micros(),
                expected_contact.timestamp_micros(),
                "{label}"
            );
            assert_eq!(
                *deadline - *recorded,
                chrono::Duration::minutes(budget_minutes),
                "{label}"
            );
            let expected = machine.current_state().clone();
            let retry = env
                .api()
                .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
                    machine_id: Some(mh.host.id.into()),
                    nic_firmware_site_cache_supported: false,
                }))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(retry.action, response.action, "{label}");
            assert_eq!(
                mh.host.machine().await.current_state(),
                &expected,
                "{label}"
            );
        } else {
            assert_eq!(response.action, Some(Action::noop()), "{label}");
            let machine = mh.host.machine().await;
            let ManagedHostState::HostReprovision {
                reprovision_state:
                    HostReprovisionState::WaitingForScoutUpgrade {
                        delivered_at: recorded,
                        ..
                    },
                ..
            } = machine.current_state()
            else {
                panic!("{label}: task state changed");
            };
            let expected = delivered_at
                .or_else(|| contact_age_minutes.map(|age| now - chrono::Duration::minutes(age)));
            assert_eq!(
                recorded.map(|time| time.timestamp_micros()),
                expected.map(|time| time.timestamp_micros()),
                "{label}"
            );
        }
    }
}
