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

use std::collections::BTreeSet;

use carbide_test_harness::prelude::*;
use carbide_test_harness::test_support::fixture_config::{
    FixtureDefault as _, MOCK_HOST_HARDWARE_CLASS,
};
use carbide_uuid::machine::MachineId;
use chrono::{DateTime, Utc};
use config_version::ConfigVersion;
use model::attestation::profile::{
    AttestationPolicyDocument, AttesterSelection, AttesterSelectionMode, ComponentIdMatch,
};
use model::attestation::spdm::{SpdmAttestationState, SpdmFailure};
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::machine::{
    CleanupContext, CleanupState, FailureCause, FailureDetails, FailureSource, MachineState,
    ManagedHostState, SpdmMeasuringState, StateMachineArea,
};
use model::test_support::ManagedHostConfig;
use state_controller::state_handler::StateHandlerError;

use crate::env::Env;

// Polling and recovery need a discovered host and a working BMC.
async fn setup_spdm_host(pool: PgPool, spdm_enabled: bool) -> (Env, TestManagedHost) {
    let env = Env::builder(pool)
        .configure_runtime(|config| config.spdm.enabled = spdm_enabled)
        .build()
        .await;
    discover_spdm_host(env).await
}

async fn discover_spdm_host(env: Env) -> (Env, TestManagedHost) {
    // Share the discovered inventory between default-config and timeout tests.
    let domain = env.test_harness.test_domain().await;
    let network_controller = env.test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    network_controller.create_admin_segment(&domain).await;
    let site_explorer = env.test_harness.default_test_site_explorer();
    let mh = env
        .test_harness
        .managed_host_builder(&site_explorer, underlay_segment)
        .with_config(ManagedHostConfig::default())
        .build()
        .await
        .0;
    (env, mh)
}

/// The configured deadline covers every MH selection path and permits recovery after expiry.
#[sqlx_test]
async fn spdm_selection_timeouts_preserve_state_and_retry(pool: PgPool) -> eyre::Result<()> {
    use std::time::Duration;

    let env = Env::builder(pool.clone())
        .configure_runtime(|config| {
            config.spdm.enabled = true;
            config
                .machine_state_controller
                .spdm_attester_selection_timeout = Duration::from_secs(1);
        })
        .build()
        .await;
    let (mut env, mh) = discover_spdm_host(env).await;
    let machine_id: MachineId = mh.host.id.into();
    let job_id = uuid::Uuid::new_v4();
    let trigger_state = ManagedHostState::HostInit {
        machine_state: MachineState::SpdmMeasuring {
            spdm_measuring_state: SpdmMeasuringState::TriggerMeasurements,
        },
    };
    let poll_state = ManagedHostState::HostInit {
        machine_state: MachineState::SpdmMeasuring {
            spdm_measuring_state: SpdmMeasuringState::PollResult(job_id),
        },
    };
    let failed_state = ManagedHostState::Failed {
        details: FailureDetails {
            cause: FailureCause::SpdmAttestationFailed {
                err: "previous failure".to_string(),
            },
            failed_at: Utc::now(),
            source: FailureSource::StateMachineArea(StateMachineArea::HostInit),
        },
        retry_count: 7,
        machine_id,
    };
    // Each case adds a distinct proof: client creation, the first read, or a
    // cumulative deadline even when both reads fit their individual timeout.
    let cases = [
        ("trigger client creation", trigger_state, [2000, 0, 0], true),
        (
            "terminal polling service root",
            poll_state,
            [0, 2000, 0],
            false,
        ),
        (
            "recovery shares the read budget",
            failed_state,
            [0, 600, 600],
            false,
        ),
    ];
    for (scenario, state, delays_ms, creates_job) in cases {
        let mut txn = env.test_harness.db_txn().await;
        sqlx::query("DELETE FROM attestation_profiles")
            .execute(&mut *txn)
            .await?;
        db::attestation_profile::create(
            &mut txn,
            MOCK_HOST_HARDWARE_CLASS,
            &AttestationPolicyDocument::new(AttesterSelection {
                mode: AttesterSelectionMode::Allowlist,
                component_ids: vec![ComponentIdMatch::Exact("HGX_IRoT_GPU_0".to_string())],
            }),
            "test",
        )
        .await?;
        sqlx::query("DELETE FROM spdm_machine_devices_attestation WHERE machine_id = $1")
            .bind(machine_id)
            .execute(&mut *txn)
            .await?;
        // A terminal job supplies both polling membership and recovery's passed result.
        sqlx::query(
            "INSERT INTO spdm_machine_devices_attestation
             (machine_id, device_id, nonce, state, job_id, started_at, completed_at)
             VALUES ($1, 'HGX_IRoT_GPU_0', gen_random_uuid(), $2, $3, now(), now())",
        )
        .bind(machine_id)
        .bind(sqlx::types::Json(SpdmAttestationState::Passed))
        .bind(job_id)
        .execute(&mut *txn)
        .await?;
        db::machine::update_state(&mut txn, &mh.host.id, &state).await?;
        txn.commit().await?;

        let [client, root, integrities] = delays_ms.map(Duration::from_millis);
        env.redfish_sim
            .set_attester_selection_delays(client, root, integrities);
        let client_calls_before = env.redfish_sim.create_client_calls().len();
        env.run_single_iteration().await;

        // Persisted error text proves a selection timer ran, rather than an unrelated error.
        // The first read's timer can expire on the same Tokio tick as the outer timer.
        let machine = mh.host.machine().await;
        assert_eq!(machine.current_state(), &state, "{scenario}");
        assert!(
            matches!(
                &machine.controller_state_outcome,
                Some(PersistentStateHandlerOutcome::Error { err, .. })
                    if err.contains("SPDM attester selection timed out after 1s")
                        || err.contains("redfish service_root could not finish in 1 seconds")
            ),
            "{scenario}: {:?}",
            machine.controller_state_outcome
        );
        assert!(
            env.redfish_sim.create_client_calls().len() > client_calls_before,
            "{scenario}"
        );
        let jobs_before: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT job_id FROM spdm_machine_devices_attestation WHERE machine_id = $1",
        )
        .bind(machine_id)
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            jobs_before,
            vec![job_id],
            "{scenario}: expiry must preserve jobs"
        );

        // Clear the injected latency and prove a later iteration retries successfully.
        env.redfish_sim.set_attester_selection_delays(
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO,
        );
        env.run_single_iteration().await;
        let machine = mh.host.machine().await;
        if creates_job {
            let ManagedHostState::HostInit {
                machine_state:
                    MachineState::SpdmMeasuring {
                        spdm_measuring_state: SpdmMeasuringState::PollResult(new_job_id),
                    },
            } = machine.current_state()
            else {
                panic!("{scenario}: {:?}", machine.current_state());
            };
            assert_ne!(
                *new_job_id, job_id,
                "{scenario}: triggering must create a new job"
            );
        } else {
            assert_eq!(
                machine.current_state(),
                &ManagedHostState::HostInit {
                    machine_state: MachineState::WaitingForDiscovery,
                },
                "{scenario}"
            );
        }
    }
    Ok(())
}

/// A matching job polls the latest machine results for its devices, including failure details.
#[sqlx_test]
async fn matching_spdm_jobs_poll_latest_machine_results(pool: sqlx::PgPool) -> eyre::Result<()> {
    enum Expected {
        Advance,
        Wait,
        Failed,
    }
    struct Case {
        scenario: &'static str,
        job_state: SpdmAttestationState,
        gpu_0_state: SpdmAttestationState,
        gpu_1_state: SpdmAttestationState,
        expected: Expected,
    }
    let cases = [
        Case {
            scenario: "a cancelled job reports only current selected failures from another job",
            job_state: SpdmAttestationState::Waived,
            gpu_0_state: SpdmAttestationState::Passed,
            gpu_1_state: SpdmAttestationState::Failed(SpdmFailure::unknown(
                "selected current failure",
            )),
            expected: Expected::Failed,
        },
        Case {
            scenario: "newer selected passes supersede a failed job and excluded failures",
            job_state: SpdmAttestationState::Failed(SpdmFailure::unknown("superseded job failure")),
            gpu_0_state: SpdmAttestationState::Passed,
            gpu_1_state: SpdmAttestationState::Passed,
            expected: Expected::Advance,
        },
        Case {
            scenario: "a cancelled machine advances after a passed job",
            job_state: SpdmAttestationState::Passed,
            gpu_0_state: SpdmAttestationState::Waived,
            gpu_1_state: SpdmAttestationState::Passed,
            expected: Expected::Advance,
        },
        Case {
            scenario: "a passed job waits for newer selected work",
            job_state: SpdmAttestationState::Passed,
            gpu_0_state: SpdmAttestationState::FetchMetadata,
            gpu_1_state: SpdmAttestationState::Passed,
            expected: Expected::Wait,
        },
        Case {
            scenario: "an unfinished matching job waits even when newer machine results have passed",
            job_state: SpdmAttestationState::FetchMetadata,
            gpu_0_state: SpdmAttestationState::Passed,
            gpu_1_state: SpdmAttestationState::Passed,
            expected: Expected::Wait,
        },
    ];
    let (mut env, mh) = setup_spdm_host(pool.clone(), true).await;
    let machine_id: MachineId = mh.host.id.into();

    for case in cases {
        let job_id = uuid::Uuid::new_v4();
        let current_job_id = uuid::Uuid::new_v4();
        let historical_job_id = uuid::Uuid::new_v4();
        let poll_state = ManagedHostState::HostInit {
            machine_state: MachineState::SpdmMeasuring {
                spdm_measuring_state: SpdmMeasuringState::PollResult(job_id),
            },
        };
        let mut txn = env.test_harness.db_txn().await;
        // Replace setup evidence so each case controls every selected device's latest result.
        sqlx::query("DELETE FROM spdm_machine_devices_attestation WHERE machine_id = $1")
            .bind(machine_id)
            .execute(&mut *txn)
            .await?;
        sqlx::query("DELETE FROM attestation_profiles")
            .execute(&mut *txn)
            .await?;
        let selection = AttesterSelection {
            mode: AttesterSelectionMode::Allowlist,
            component_ids: vec![ComponentIdMatch::Prefix("HGX_IRoT_GPU".to_string())],
        };
        db::attestation_profile::create(
            &mut txn,
            MOCK_HOST_HARDWARE_CLASS,
            &AttestationPolicyDocument::new(selection),
            "test",
        )
        .await?;
        let current_time = Utc::now();
        for (device_id, state, row_job_id, started_at) in [
            (
                "HGX_IRoT_GPU_0",
                case.job_state,
                job_id,
                current_time - chrono::Duration::minutes(1),
            ),
            (
                "HGX_IRoT_GPU_2",
                SpdmAttestationState::Passed,
                job_id,
                current_time - chrono::Duration::minutes(1),
            ),
            (
                "HGX_IRoT_GPU_1",
                SpdmAttestationState::Passed,
                job_id,
                current_time - chrono::Duration::minutes(1),
            ),
            (
                "HGX_IRoT_GPU_1",
                SpdmAttestationState::Failed(SpdmFailure::unknown("historical failure")),
                historical_job_id,
                current_time - chrono::Duration::minutes(2),
            ),
            (
                "HGX_IRoT_GPU_0",
                case.gpu_0_state,
                current_job_id,
                current_time,
            ),
            (
                "HGX_IRoT_GPU_1",
                case.gpu_1_state,
                current_job_id,
                current_time,
            ),
            (
                "HGX_IRoT_GPU_2",
                SpdmAttestationState::Passed,
                current_job_id,
                current_time,
            ),
            (
                "ERoT_BMC_0",
                SpdmAttestationState::Failed(SpdmFailure::unknown("excluded failure")),
                current_job_id,
                current_time,
            ),
        ] {
            sqlx::query(
                "INSERT INTO spdm_machine_devices_attestation
                 (machine_id, device_id, nonce, state, job_id, started_at)
                 VALUES ($1, $2, gen_random_uuid(), $3, $4, $5)",
            )
            .bind(machine_id)
            .bind(device_id)
            .bind(sqlx::types::Json(state))
            .bind(row_job_id)
            .bind(started_at)
            .execute(&mut *txn)
            .await?;
        }
        db::machine::update_state(&mut txn, &mh.host.id, &poll_state).await?;
        db::machine::clear_failure_details(&machine_id, &mut txn).await?;
        txn.commit().await?;

        if matches!(case.expected, Expected::Failed) {
            // Reject the lifecycle write after the handler has saved the failure record.
            sqlx::raw_sql(
                "CREATE SEQUENCE spdm_failed_state_writes;
                 CREATE FUNCTION reject_spdm_failed_state() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                     PERFORM nextval('spdm_failed_state_writes');
                     RAISE EXCEPTION 'forced SPDM failed state persistence failure';
                 END $$;
                 CREATE TRIGGER reject_spdm_failed_state
                     BEFORE UPDATE OF controller_state ON machines
                     FOR EACH ROW
                     WHEN (NEW.controller_state->>'state' = 'failed')
                     EXECUTE FUNCTION reject_spdm_failed_state();",
            )
            .execute(&pool)
            .await?;
            env.run_single_iteration_without_requeue().await;
            let attempted: i64 = sqlx::query_scalar(
                "SELECT COALESCE(pg_sequence_last_value('spdm_failed_state_writes'), 0)",
            )
            .fetch_one(&pool)
            .await?;
            assert_eq!(attempted, 1);
            let machine = mh.host.machine().await;
            assert_eq!(machine.current_state(), &poll_state);
            assert_eq!(machine.status.failure_details.cause, FailureCause::NoError);
            sqlx::query("DROP TRIGGER reject_spdm_failed_state ON machines")
                .execute(&pool)
                .await?;
        }

        env.run_single_iteration().await;
        // Reload the state and persisted outcome to distinguish waiting from a handler error.
        let machine = mh.host.machine().await;
        let cancelled: bool = sqlx::query_scalar(
            "SELECT bool_or(cancelled_at IS NOT NULL) FROM spdm_machine_devices_attestation WHERE job_id = $1",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await?;
        assert!(
            !cancelled,
            "{}: a matching job must not be cancelled",
            case.scenario
        );
        match case.expected {
            Expected::Advance => assert_eq!(
                machine.current_state(),
                &ManagedHostState::HostInit {
                    machine_state: MachineState::WaitingForDiscovery
                },
                "{}",
                case.scenario,
            ),
            Expected::Wait => {
                assert_eq!(machine.current_state(), &poll_state, "{}", case.scenario);
                assert!(
                    matches!(
                        machine.controller_state_outcome,
                        Some(PersistentStateHandlerOutcome::DoNothing { .. })
                    ),
                    "{}: {:?}",
                    case.scenario,
                    machine.controller_state_outcome
                );
            }
            Expected::Failed => {
                let ManagedHostState::Failed {
                    details:
                        details @ FailureDetails {
                            cause: FailureCause::SpdmAttestationFailed { err },
                            source,
                            ..
                        },
                    retry_count,
                    machine_id: failed_machine_id,
                } = machine.current_state()
                else {
                    panic!("{}: {:?}", case.scenario, machine.current_state());
                };
                assert_eq!(
                    err, "Device: HGX_IRoT_GPU_1, failed reason: selected current failure. ",
                    "{}",
                    case.scenario
                );
                assert_eq!(
                    source,
                    &FailureSource::StateMachineArea(StateMachineArea::HostInit)
                );
                assert_eq!(*retry_count, 0);
                assert_eq!(*failed_machine_id, machine_id);
                assert_eq!(
                    &machine.status.failure_details, details,
                    "{}: persist the same reason, source and timestamp in both records",
                    case.scenario
                );

                // A Scout report during BMC access must remain the first recorded failure.
                let mut txn = env.test_harness.db_txn().await;
                db::machine::update_state(&mut txn, &mh.host.id, &poll_state).await?;
                db::machine::clear_failure_details(&machine_id, &mut txn).await?;
                txn.commit().await?;
                let before_race = mh.host.machine().await;
                let scout_failure = FailureDetails {
                    cause: FailureCause::NVMECleanFailed {
                        err: "Scout reported a disk cleanup failure".to_string(),
                    },
                    failed_at: Utc::now(),
                    source: FailureSource::Scout,
                };
                let (selecting, resume) = env.redfish_sim.pause_next_client_creation();
                let report_failure = async {
                    selecting.await?;
                    let mut scout_txn = pool.begin().await?;
                    db::machine::update_failure_details_by_machine_id(
                        &machine_id,
                        &mut scout_txn,
                        scout_failure.clone(),
                    )
                    .await?;
                    scout_txn.commit().await?;
                    resume
                        .send(())
                        .expect("resume BMC selection after the Scout report");
                    Ok::<(), eyre::Report>(())
                };
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    let (_, reported) =
                        tokio::join!(env.run_single_iteration_without_requeue(), report_failure);
                    reported
                })
                .await??;

                // Polling yields to a fresh snapshot, which handles the Scout failure normally.
                let machine = mh.host.machine().await;
                assert_eq!(machine.current_state(), &poll_state);
                assert_eq!(machine.state.version, before_race.state.version);
                assert_eq!(machine.status.failure_details, scout_failure);
                env.run_single_iteration_without_requeue().await;
                let machine = mh.host.machine().await;
                assert_eq!(
                    machine.current_state(),
                    &ManagedHostState::Failed {
                        details: scout_failure.clone(),
                        retry_count: 0,
                        machine_id,
                    },
                );
                assert_eq!(machine.status.failure_details, scout_failure);
            }
        }
    }
    Ok(())
}

/// A failed polling-state write rolls back its job, and the next iteration schedules one job.
#[sqlx_test]
async fn spdm_job_creation_is_atomic_with_polling_state(pool: PgPool) -> eyre::Result<()> {
    let (mut env, mh) = setup_spdm_host(pool.clone(), true).await;
    let machine_id: MachineId = mh.host.id.into();
    let selected_devices = ["HGX_IRoT_GPU_0", "HGX_IRoT_GPU_1"];
    let trigger_state = ManagedHostState::HostInit {
        machine_state: MachineState::SpdmMeasuring {
            spdm_measuring_state: SpdmMeasuringState::TriggerMeasurements,
        },
    };

    // Start with a discovered selection and no jobs from fixture setup.
    let mut txn = env.test_harness.db_txn().await;
    sqlx::query("DELETE FROM spdm_machine_devices_attestation WHERE machine_id = $1")
        .bind(machine_id)
        .execute(&mut *txn)
        .await?;
    sqlx::query("DELETE FROM attestation_profiles")
        .execute(&mut *txn)
        .await?;
    db::attestation_profile::create(
        &mut txn,
        MOCK_HOST_HARDWARE_CLASS,
        &AttestationPolicyDocument::new(AttesterSelection {
            mode: AttesterSelectionMode::Allowlist,
            component_ids: selected_devices
                .iter()
                .map(|id| ComponentIdMatch::Exact((*id).to_string()))
                .collect(),
        }),
        "test",
    )
    .await?;
    db::machine::update_state(&mut txn, &mh.host.id, &trigger_state).await?;
    txn.commit().await?;

    // Fail after scheduling, when the processor saves PollResult. Sequences survive
    // rollback, so this proves the iteration reached the injected failure.
    sqlx::raw_sql(
        "CREATE SEQUENCE spdm_poll_state_writes;
         CREATE FUNCTION reject_spdm_poll_state() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM nextval('spdm_poll_state_writes');
             RAISE EXCEPTION 'forced SPDM polling state persistence failure';
         END $$;
         CREATE TRIGGER reject_spdm_poll_state
             BEFORE UPDATE OF controller_state ON machines
             FOR EACH ROW
             WHEN (NEW.controller_state #> '{machine_state,spdm_measuring_state,pollresult}' IS NOT NULL)
             EXECUTE FUNCTION reject_spdm_poll_state();",
    )
    .execute(&pool)
    .await?;

    let metrics = carbide_instrument::testing::MetricsCapture::for_registry(
        env.test_harness.test_meter.registry(),
    );
    env.run_single_iteration().await;
    let attempted_writes: i64 =
        sqlx::query_scalar("SELECT COALESCE(pg_sequence_last_value('spdm_poll_state_writes'), 0)")
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        attempted_writes, 1,
        "the polling-state write must be attempted"
    );
    assert_eq!(
        metrics.counter_delta(
            "carbide_attestation_scheduling_total",
            &[("outcome", "scheduled"), ("profile_source", "class")],
        ),
        1.0,
        "scheduling attempts are counted even when their state transition rolls back",
    );

    // Reload both sides of the transaction: neither the transition nor job rows survive.
    let machine = mh.host.machine().await;
    assert_eq!(machine.current_state(), &trigger_state);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COUNT(DISTINCT job_id)
         FROM spdm_machine_devices_attestation WHERE machine_id = $1",
    )
    .bind(machine_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        counts,
        (0, 0),
        "a failed transition must not leave an orphan job"
    );

    // Remove the transient failure and let the same trigger state retry normally.
    sqlx::query("DROP TRIGGER reject_spdm_poll_state ON machines")
        .execute(&pool)
        .await?;
    env.run_single_iteration().await;
    assert_eq!(
        metrics.counter_delta(
            "carbide_attestation_scheduling_total",
            &[("outcome", "scheduled"), ("profile_source", "class")],
        ),
        2.0,
    );
    let machine = mh.host.machine().await;
    let ManagedHostState::HostInit {
        machine_state:
            MachineState::SpdmMeasuring {
                spdm_measuring_state: SpdmMeasuringState::PollResult(job_id),
            },
    } = machine.current_state()
    else {
        panic!(
            "expected a persisted polling state, got {:?}",
            machine.current_state()
        );
    };
    let rows: Vec<(uuid::Uuid, String, bool)> = sqlx::query_as(
        "SELECT job_id, device_id, triggered_by_mh_controller
         FROM spdm_machine_devices_attestation WHERE machine_id = $1 ORDER BY device_id",
    )
    .bind(machine_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        rows,
        selected_devices
            .into_iter()
            .map(|id| (*job_id, id.to_string(), true))
            .collect::<Vec<_>>(),
        "the retry must persist exactly one controller job for the selected devices",
    );
    Ok(())
}

/// Membership changes restart terminal jobs, while active jobs keep polling without Redfish.
#[sqlx_test]
async fn changed_spdm_attesters_retire_jobs_and_restart_attestation(
    pool: PgPool,
) -> eyre::Result<()> {
    struct Case {
        scenario: &'static str,
        job_devices: Vec<(&'static str, SpdmAttestationState)>,
        selected_devices: &'static [&'static str],
    }
    #[derive(sqlx::FromRow)]
    struct PreviousDevice {
        device_id: String,
        state: sqlx::types::Json<SpdmAttestationState>,
        state_version: ConfigVersion,
        cancellation_requested_at: Option<DateTime<Utc>>,
        completed_at: Option<DateTime<Utc>>,
    }
    let cases = [
        Case {
            scenario: "an added attester waits for completion before restarting, even with results in another job",
            job_devices: vec![("HGX_IRoT_GPU_0", SpdmAttestationState::FetchMetadata)],
            selected_devices: &["HGX_IRoT_GPU_0", "HGX_IRoT_GPU_1"],
        },
        Case {
            scenario: "removing a failed attester retires the completed job",
            job_devices: vec![
                ("HGX_IRoT_GPU_0", SpdmAttestationState::Passed),
                (
                    "HGX_IRoT_GPU_1",
                    SpdmAttestationState::Failed(SpdmFailure::unknown("removed device failure")),
                ),
            ],
            selected_devices: &["HGX_IRoT_GPU_0"],
        },
        Case {
            scenario: "a replacement with the same device count retires a waived job",
            job_devices: vec![("HGX_IRoT_GPU_0", SpdmAttestationState::Waived)],
            selected_devices: &["HGX_IRoT_GPU_1"],
        },
        Case {
            scenario: "an empty selection waits for completion, then retires the job and skips without contacting the BMC",
            job_devices: vec![("HGX_IRoT_GPU_0", SpdmAttestationState::FetchMetadata)],
            selected_devices: &[],
        },
    ];
    let (mut env, mh) = setup_spdm_host(pool.clone(), true).await;
    let machine_id: MachineId = mh.host.id.into();
    let trigger_state = ManagedHostState::HostInit {
        machine_state: MachineState::SpdmMeasuring {
            spdm_measuring_state: SpdmMeasuringState::TriggerMeasurements,
        },
    };

    for case in cases {
        env.redfish_sim.clear_create_client_error();
        let job_id = uuid::Uuid::new_v4();
        let other_job_id = uuid::Uuid::new_v4();
        let poll_state = ManagedHostState::HostInit {
            machine_state: MachineState::SpdmMeasuring {
                spdm_measuring_state: SpdmMeasuringState::PollResult(job_id),
            },
        };
        let mut txn = env.test_harness.db_txn().await;
        // Isolate each selection change from jobs and policies left by earlier cases.
        sqlx::query("DELETE FROM spdm_machine_devices_attestation WHERE machine_id = $1")
            .bind(machine_id)
            .execute(&mut *txn)
            .await?;
        sqlx::query("DELETE FROM attestation_profiles")
            .execute(&mut *txn)
            .await?;
        let selection = AttesterSelection {
            mode: if case.selected_devices.is_empty() {
                AttesterSelectionMode::None
            } else {
                AttesterSelectionMode::Allowlist
            },
            component_ids: case
                .selected_devices
                .iter()
                .map(|id| ComponentIdMatch::Exact((*id).to_string()))
                .collect(),
        };
        db::attestation_profile::create(
            &mut txn,
            MOCK_HOST_HARDWARE_CLASS,
            &AttestationPolicyDocument::new(selection),
            "test",
        )
        .await?;
        for (device_id, state) in &case.job_devices {
            sqlx::query(
                "INSERT INTO spdm_machine_devices_attestation
                 (machine_id, device_id, nonce, state, job_id, started_at, completed_at, cancelled_at)
                 VALUES ($1, $2, gen_random_uuid(), $3, $4, now() - interval '1 minute', $5, $6)",
            )
            .bind(machine_id)
            .bind(device_id)
            .bind(sqlx::types::Json(state))
            .bind(job_id)
            .bind((!matches!(state, SpdmAttestationState::FetchMetadata)).then(Utc::now))
            .bind(matches!(state, SpdmAttestationState::Waived).then(Utc::now))
            .execute(&mut *txn)
            .await?;
        }
        // Existing evidence elsewhere cannot substitute for membership in the polled job.
        // This job must remain unchanged when the polled job is replaced.
        sqlx::query(
            "INSERT INTO spdm_machine_devices_attestation
             (machine_id, device_id, nonce, state, job_id, started_at)
             VALUES ($1, 'HGX_IRoT_GPU_1', gen_random_uuid(), $2, $3, now())",
        )
        .bind(machine_id)
        .bind(sqlx::types::Json(SpdmAttestationState::Passed))
        .bind(other_job_id)
        .execute(&mut *txn)
        .await?;
        db::machine::update_state(&mut txn, &mh.host.id, &poll_state).await?;
        db::machine::update_controller_state_outcome(
            &mut txn,
            &machine_id,
            PersistentStateHandlerOutcome::Transition { source_ref: None },
        )
        .await?;
        txn.commit().await?;

        if case
            .job_devices
            .iter()
            .any(|(_, state)| matches!(state, SpdmAttestationState::FetchMetadata))
        {
            // Even changed membership must wait for the tracked job without depending on the BMC.
            env.redfish_sim
                .set_create_client_error("the BMC cannot be reached");
            let client_calls = env.redfish_sim.create_client_calls().len();
            env.run_single_iteration().await;
            assert_eq!(
                env.redfish_sim.create_client_calls().len(),
                client_calls,
                "{}: active polling must not create a Redfish client",
                case.scenario
            );

            // A persisted DoNothing proves the wait branch ran rather than a BMC error.
            let mut txn = env.test_harness.db_txn().await;
            let machine = mh.host.db_machine(&mut txn).await;
            assert_eq!(machine.current_state(), &poll_state, "{}", case.scenario);
            assert!(
                matches!(
                    machine.controller_state_outcome,
                    Some(PersistentStateHandlerOutcome::DoNothing { .. })
                ),
                "{}: {:?}",
                case.scenario,
                machine.controller_state_outcome
            );
            let attestations =
                db::attestation::spdm::get_attestations_for_job_id(&mut txn, &job_id).await?;
            assert!(
                attestations
                    .iter()
                    .all(|attester| attester.cancellation_requested_at.is_none()),
                "{}: active polling must not request cancellation",
                case.scenario
            );

            // Finish the simulated job so the next poll can compare its membership.
            sqlx::query("UPDATE spdm_machine_devices_attestation SET state = $2 WHERE job_id = $1")
                .bind(job_id)
                .bind(sqlx::types::Json(SpdmAttestationState::Passed))
                .execute(&mut *txn)
                .await?;
            txn.commit().await?;
            env.redfish_sim.clear_create_client_error();
        }
        if case.selected_devices.is_empty() {
            env.redfish_sim
                .set_create_client_error("the BMC cannot be reached");
        }

        // Capture final results before the controller retires the terminal job.
        let previous_devices = sqlx::query_as::<_, PreviousDevice>(
            "SELECT device_id, state, state_version, cancelled_at AS cancellation_requested_at, completed_at
             FROM spdm_machine_devices_attestation WHERE job_id = $1",
        )
        .bind(job_id)
        .fetch_all(&pool)
        .await?;
        env.run_single_iteration().await;
        // Reload the lifecycle restart and verify that the old job remains unchanged.
        let machine = mh.host.machine().await;
        assert_eq!(machine.current_state(), &trigger_state, "{}", case.scenario);
        let old_attestations =
            db::attestation::spdm::get_attestations_for_job_id(&pool, &job_id).await?;
        assert_eq!(
            old_attestations.len(),
            case.job_devices.len(),
            "{}",
            case.scenario
        );
        for previous in previous_devices {
            let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                &pool,
                &machine_id,
                &previous.device_id,
                &job_id,
            )
            .await?;
            assert_eq!(
                snapshot.state_version.version_nr(),
                previous.state_version.version_nr(),
                "{}",
                case.scenario
            );
            assert_eq!(
                snapshot.cancellation_requested_at, previous.cancellation_requested_at,
                "{}",
                case.scenario
            );
            assert_eq!(
                snapshot.cancellation_target,
                previous
                    .cancellation_requested_at
                    .map(|_| model::attestation::spdm::SpdmCancellationTarget::Waive),
                "{}",
                case.scenario
            );
            assert_eq!(snapshot.state, previous.state.0, "{}", case.scenario);
            assert_eq!(
                snapshot.completed_at, previous.completed_at,
                "{}",
                case.scenario
            );
        }
        let other_attestations =
            db::attestation::spdm::get_attestations_for_job_id(&pool, &other_job_id).await?;
        assert!(
            other_attestations
                .iter()
                .all(|attester| attester.state == SpdmAttestationState::Passed
                    && attester.cancellation_requested_at.is_none()),
            "{}: unrelated jobs must remain unchanged",
            case.scenario
        );

        env.run_single_iteration().await;
        // The trigger creates a distinct job for the current selection, or follows its empty-selection skip path.
        let machine = mh.host.machine().await;
        if case.selected_devices.is_empty() {
            assert_eq!(
                machine.current_state(),
                &ManagedHostState::HostInit {
                    machine_state: MachineState::WaitingForDiscovery,
                },
                "{}",
                case.scenario
            );
            let jobs: Vec<uuid::Uuid> = sqlx::query_scalar(
                "SELECT DISTINCT job_id FROM spdm_machine_devices_attestation WHERE machine_id = $1",
            ).bind(machine_id).fetch_all(&pool).await?;
            assert_eq!(
                jobs.into_iter().collect::<BTreeSet<_>>(),
                BTreeSet::from([job_id, other_job_id]),
                "{}: no replacement job should be created for an empty selection",
                case.scenario
            );
        } else {
            let ManagedHostState::HostInit {
                machine_state:
                    MachineState::SpdmMeasuring {
                        spdm_measuring_state: SpdmMeasuringState::PollResult(new_job_id),
                    },
            } = machine.current_state()
            else {
                panic!("{}: {:?}", case.scenario, machine.current_state());
            };
            assert_ne!(*new_job_id, job_id, "{}", case.scenario);
            assert_ne!(*new_job_id, other_job_id, "{}", case.scenario);
            let new_attestations =
                db::attestation::spdm::get_attestations_for_job_id(&pool, new_job_id).await?;
            // The replacement is scheduled by the managed-host controller for every selected device.
            let origins: Vec<bool> = sqlx::query_scalar(
                "SELECT triggered_by_mh_controller FROM spdm_machine_devices_attestation
                 WHERE machine_id = $1 AND job_id = $2",
            )
            .bind(machine_id)
            .bind(new_job_id)
            .fetch_all(&pool)
            .await?;
            assert_eq!(
                origins,
                vec![true; case.selected_devices.len()],
                "{}: every replacement device must be marked as controller-triggered",
                case.scenario
            );
            assert_eq!(
                new_attestations
                    .iter()
                    .map(|attester| attester.device_id.as_str())
                    .collect::<BTreeSet<_>>(),
                case.selected_devices
                    .iter()
                    .copied()
                    .collect::<BTreeSet<_>>(),
                "{}",
                case.scenario
            );
        }
    }
    Ok(())
}

/// A retained polling state can outlive its job and must restart without BMC discovery.
#[sqlx_test]
async fn missing_spdm_job_restarts_without_redfish(pool: PgPool) -> eyre::Result<()> {
    let (mut env, mh) = setup_spdm_host(pool, true).await;
    let job_id = uuid::Uuid::new_v4();
    let mut txn = env.test_harness.db_txn().await;
    db::machine::update_state(
        &mut txn,
        &mh.host.id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::SpdmMeasuring {
                spdm_measuring_state: SpdmMeasuringState::PollResult(job_id),
            },
        },
    )
    .await?;
    txn.commit().await?;

    // Missing work can be rescheduled even when the BMC is unavailable.
    env.redfish_sim
        .set_create_client_error("the BMC cannot be reached");
    let client_calls = env.redfish_sim.create_client_calls().len();
    env.run_single_iteration().await;
    assert_eq!(env.redfish_sim.create_client_calls().len(), client_calls);

    let machine = mh.host.machine().await;
    assert_eq!(
        machine.current_state(),
        &ManagedHostState::HostInit {
            machine_state: MachineState::SpdmMeasuring {
                spdm_measuring_state: SpdmMeasuringState::TriggerMeasurements,
            },
        }
    );
    Ok(())
}

/// Recovery uses current selection and advances without repeating completed or waived work.
#[sqlx_test]
async fn failed_spdm_recovery_checks_current_attesters(pool: PgPool) -> eyre::Result<()> {
    struct Case {
        scenario: &'static str,
        states: [Option<SpdmAttestationState>; 3],
        source: StateMachineArea,
        expected: Option<ManagedHostState>,
        selection_mode: AttesterSelectionMode,
        requests: &'static [model::attestation::spdm::SpdmCancellationTarget],
        recorded_cause: FailureCause,
    }
    let passed_case = || Case {
        scenario: "a stale failed device absent from the BMC does not block selected passes",
        states: std::array::from_fn(|_| Some(SpdmAttestationState::Passed)),
        source: StateMachineArea::HostInit,
        expected: Some(ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery,
        }),
        selection_mode: AttesterSelectionMode::Allowlist,
        requests: &[],
        recorded_cause: FailureCause::SpdmAttestationFailed {
            err: "previous failure".to_string(),
        },
    };
    let (mut env, mh) = setup_spdm_host(pool.clone(), true).await;
    let machine_id: MachineId = mh.host.id.into();

    for case in [
        passed_case(),
        Case {
            scenario: "a completed failed job resumes ingestion after fail is replaced by waive",
            states: std::array::from_fn(|_| {
                Some(SpdmAttestationState::Failed(SpdmFailure::unknown(
                    "verification failed",
                )))
            }),
            requests: &[
                model::attestation::spdm::SpdmCancellationTarget::Fail,
                model::attestation::spdm::SpdmCancellationTarget::Waive,
            ],
            ..passed_case()
        },
        Case {
            scenario: "replacing a completed waiver with failure keeps recovery waiting",
            requests: &[
                model::attestation::spdm::SpdmCancellationTarget::Waive,
                model::attestation::spdm::SpdmCancellationTarget::Fail,
            ],
            expected: None,
            ..passed_case()
        },
        Case {
            scenario: "passed and cancelled devices resume assignment without another job",
            states: [
                Some(SpdmAttestationState::Passed),
                Some(SpdmAttestationState::Waived),
                Some(SpdmAttestationState::Passed),
            ],
            source: StateMachineArea::MainFlow,
            expected: Some(ManagedHostState::StartAssignmentCycle),
            ..passed_case()
        },
        Case {
            scenario: "all cancelled devices resume deprovisioning without another job",
            states: std::array::from_fn(|_| Some(SpdmAttestationState::Waived)),
            source: StateMachineArea::AssignedInstance,
            expected: Some(ManagedHostState::WaitingForCleanup {
                cleanup_state: CleanupState::Init,
                cleanup_context: CleanupContext::Deprovision,
            }),
            ..passed_case()
        },
        Case {
            scenario: "a failed result keeps recovery waiting despite a waiver on another device",
            states: [
                Some(SpdmAttestationState::Waived),
                Some(SpdmAttestationState::Failed(SpdmFailure::unknown(
                    "verification failed",
                ))),
                Some(SpdmAttestationState::Passed),
            ],
            expected: None,
            ..passed_case()
        },
        Case {
            scenario: "unfinished selected work keeps recovery waiting",
            states: [
                Some(SpdmAttestationState::Passed),
                Some(SpdmAttestationState::FetchMetadata),
                Some(SpdmAttestationState::Passed),
            ],
            expected: None,
            ..passed_case()
        },
        Case {
            scenario: "a selected device without results keeps recovery waiting",
            states: [
                Some(SpdmAttestationState::Passed),
                None,
                Some(SpdmAttestationState::Passed),
            ],
            expected: None,
            ..passed_case()
        },
        Case {
            scenario: "an existing lifecycle failure populates an empty failure record",
            states: [
                Some(SpdmAttestationState::Passed),
                Some(SpdmAttestationState::Failed(SpdmFailure::unknown(
                    "verification failed",
                ))),
                Some(SpdmAttestationState::Passed),
            ],
            recorded_cause: FailureCause::NoError,
            expected: None,
            ..passed_case()
        },
        Case {
            scenario: "SPDM recovery preserves a different recorded failure",
            recorded_cause: FailureCause::Discovery {
                err: "new discovery failure".into(),
            },
            ..passed_case()
        },
        Case {
            scenario: "an empty selection advances without BMC access or results",
            states: [None, None, None],
            selection_mode: AttesterSelectionMode::None,
            ..passed_case()
        },
    ] {
        env.redfish_sim.clear_create_client_error();
        let failed_state = ManagedHostState::Failed {
            details: FailureDetails {
                cause: FailureCause::SpdmAttestationFailed {
                    err: "previous failure".to_string(),
                },
                failed_at: Utc::now(),
                source: FailureSource::StateMachineArea(case.source),
            },
            retry_count: 7,
            machine_id,
        };
        let mut txn = env.test_harness.db_txn().await;
        // The removed device still matches the profile, but is absent from BMC inventory.
        sqlx::query("DELETE FROM attestation_profiles")
            .execute(&mut *txn)
            .await?;
        let skip_bmc = case.selection_mode == AttesterSelectionMode::None;
        db::attestation_profile::create(
            &mut txn,
            MOCK_HOST_HARDWARE_CLASS,
            &AttestationPolicyDocument::new(AttesterSelection {
                mode: case.selection_mode,
                component_ids: if skip_bmc {
                    Vec::new()
                } else {
                    vec![ComponentIdMatch::Prefix("HGX_IRoT_GPU".to_string())]
                },
            }),
            "test",
        )
        .await?;
        sqlx::query("DELETE FROM spdm_machine_devices_attestation WHERE machine_id = $1")
            .bind(machine_id)
            .execute(&mut *txn)
            .await?;
        let job_id = uuid::Uuid::new_v4();
        for (device_id, state) in [
            ("HGX_IRoT_GPU_0", case.states[0].clone()),
            ("HGX_IRoT_GPU_1", case.states[1].clone()),
            ("HGX_IRoT_GPU_2", case.states[2].clone()),
            (
                "HGX_IRoT_GPU_removed",
                Some(SpdmAttestationState::Failed(SpdmFailure::unknown(
                    "stale device failure",
                ))),
            ),
        ] {
            let Some(state) = state else { continue };
            sqlx::query(
                "INSERT INTO spdm_machine_devices_attestation
                 (machine_id, device_id, nonce, state, job_id, started_at)
                 VALUES ($1, $2, gen_random_uuid(), $3, $4, now())",
            )
            .bind(machine_id)
            .bind(device_id)
            .bind(sqlx::types::Json(state))
            .bind(job_id)
            .execute(&mut *txn)
            .await?;
        }
        // Resolve requests on already completed rows without scheduling SPDM collection.
        if !case.requests.is_empty() {
            sqlx::query("UPDATE spdm_machine_devices_attestation SET completed_at = now() WHERE job_id = $1")
                .bind(job_id).execute(&mut *txn).await?;
            for target in case.requests {
                db::attestation::spdm::request_attestation_cancellation(&mut txn, &job_id, *target)
                    .await?;
            }
        }
        db::machine::update_state(&mut txn, &mh.host.id, &failed_state).await?;
        let ManagedHostState::Failed { details, .. } = &failed_state else {
            unreachable!("the recovery fixture starts in Failed")
        };
        db::machine::update_failure_details_by_machine_id(
            &machine_id,
            &mut txn,
            FailureDetails {
                cause: case.recorded_cause.clone(),
                ..details.clone()
            },
        )
        .await?;
        txn.commit().await?;
        if skip_bmc {
            env.redfish_sim
                .set_create_client_error("the BMC cannot be reached");
        }

        let collections_before = env.redfish_sim.evidence_collection_requests().len();
        env.run_single_iteration_without_requeue().await;
        assert_eq!(
            env.redfish_sim.evidence_collection_requests().len(),
            collections_before,
            "{}: recovery must not collect evidence again",
            case.scenario
        );
        // Reload state and outcome so an error cannot masquerade as blocked recovery.
        let machine = mh.host.machine().await;
        assert_eq!(
            machine.current_state(),
            case.expected.as_ref().unwrap_or(&failed_state),
            "{}",
            case.scenario
        );
        if case.expected.is_none() {
            assert_eq!(
                &machine.status.failure_details, details,
                "{}: retain or populate the SPDM failure while recovery waits",
                case.scenario
            );
            // Failed states have a zero SLA, so a successful no-op records an SLA error.
            let expected_error = StateHandlerError::TimeInStateAboveSla {
                handler_outcome: "DoNothing".to_string(),
            }
            .to_string();
            assert!(
                matches!(
                    machine.controller_state_outcome.as_ref(),
                    Some(PersistentStateHandlerOutcome::Error { err, .. }) if err == &expected_error
                ),
                "{}: {:?}",
                case.scenario,
                machine.controller_state_outcome
            );
        } else {
            let expected_cause = match case.recorded_cause {
                FailureCause::SpdmAttestationFailed { .. } => FailureCause::NoError,
                cause => cause,
            };
            assert_eq!(
                machine.status.failure_details.cause, expected_cause,
                "{}: clear only the recovered SPDM failure",
                case.scenario
            );
        }
        // Recovery consumes existing results without inserting rows into this or another job.
        let (rows, jobs): (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(DISTINCT job_id)
             FROM spdm_machine_devices_attestation WHERE machine_id = $1",
        )
        .bind(machine_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            rows,
            1 + case.states.iter().flatten().count() as i64,
            "{}",
            case.scenario
        );
        assert_eq!(jobs, 1, "{}", case.scenario);
    }
    Ok(())
}

/// Disabling SPDM releases failed hosts even when evidence and the BMC are unavailable.
#[sqlx_test]
async fn disabled_spdm_recovery_skips_attestation(pool: PgPool) -> eyre::Result<()> {
    let (mut env, mh) = setup_spdm_host(pool.clone(), false).await;
    let machine_id: MachineId = mh.host.id.into();
    let mut txn = env.test_harness.db_txn().await;
    // No attestation evidence can satisfy recovery; only the site setting permits it.
    sqlx::query("DELETE FROM spdm_machine_devices_attestation WHERE machine_id = $1")
        .bind(machine_id)
        .execute(&mut *txn)
        .await?;
    let details = FailureDetails {
        cause: FailureCause::SpdmAttestationFailed {
            err: "previous failure".to_string(),
        },
        failed_at: Utc::now(),
        source: FailureSource::StateMachineArea(StateMachineArea::HostInit),
    };
    db::machine::update_failure_details_by_machine_id(&machine_id, &mut txn, details.clone())
        .await?;
    db::machine::update_state(
        &mut txn,
        &mh.host.id,
        &ManagedHostState::Failed {
            details,
            retry_count: 7,
            machine_id,
        },
    )
    .await?;
    txn.commit().await?;
    env.redfish_sim
        .set_create_client_error("the BMC cannot be reached");

    // A failed recovery transition must retain the explanation with the failed state.
    sqlx::raw_sql(
        "CREATE SEQUENCE spdm_recovery_state_writes;
         CREATE FUNCTION reject_spdm_recovery_state() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM nextval('spdm_recovery_state_writes');
             RAISE EXCEPTION 'forced SPDM recovery state persistence failure';
         END $$;
         CREATE TRIGGER reject_spdm_recovery_state
             BEFORE UPDATE OF controller_state ON machines
             FOR EACH ROW
             WHEN (NEW.controller_state #>> '{machine_state,state}' = 'waitingfordiscovery')
             EXECUTE FUNCTION reject_spdm_recovery_state();",
    )
    .execute(&pool)
    .await?;
    let failed_machine = mh.host.machine().await;
    env.run_single_iteration_without_requeue().await;
    let attempted: i64 = sqlx::query_scalar(
        "SELECT COALESCE(pg_sequence_last_value('spdm_recovery_state_writes'), 0)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(attempted, 1);
    let machine = mh.host.machine().await;
    assert_eq!(machine.current_state(), failed_machine.current_state());
    assert_eq!(
        machine.status.failure_details,
        failed_machine.status.failure_details
    );
    sqlx::query("DROP TRIGGER reject_spdm_recovery_state ON machines")
        .execute(&pool)
        .await?;

    env.run_single_iteration().await;
    // Reload the persisted destination to prove recovery skipped scheduling entirely.
    let machine = mh.host.machine().await;
    assert_eq!(machine.status.failure_details.cause, FailureCause::NoError);
    assert_eq!(
        machine.current_state(),
        &ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery,
        }
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM spdm_machine_devices_attestation WHERE machine_id = $1",
    )
    .bind(machine_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(rows, 0);
    Ok(())
}
