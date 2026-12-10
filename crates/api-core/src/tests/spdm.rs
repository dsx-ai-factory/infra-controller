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
pub(in crate::tests) mod tests {

    use std::sync::Arc;

    use carbide_instrument::testing::{MetricsCapture, capture_logs_async};
    use carbide_spdm_controller::io::SpdmStateControllerIO;
    use carbide_uuid::machine::MachineId;
    use chrono::{DateTime, Utc};
    use config_version::ConfigVersion;
    use db::TransactionVending as _;
    use model::attestation::profile::{
        ANY_HARDWARE_CLASS, AttestationPolicyDocument, AttesterSelection, AttesterSelectionMode,
        ComponentIdMatch,
    };
    use model::attestation::spdm::{
        SpdmAttestationState, SpdmCancellationTarget, SpdmFailure, SpdmFailureReason, SpdmObjectId,
    };
    use model::attestation_message::{AttestationMessage, WhatChanged};
    use model::attestation_scheduling::SchedulingOutcome;
    use model::controller_outcome::PersistentStateHandlerOutcome;
    use model::machine::{
        FailureCause, FailureDetails, LoadSnapshotOptions, MachineState, ManagedHostState,
        SpdmMeasuringState,
    };
    use model::test_support::ManagedHostConfig;
    use rpc::forge::forge_server::Forge;
    use rpc::forge::list_machine_attestation_statuses_request::Target;
    use rpc::forge::{
        AttestationChangeKind, ListMachineAttestationStatusesRequest,
        SetAttestationStandingWaiverRequest, SpdmAttestationJobStatus, SpdmAttestationStatus,
        SpdmAttesterSelectionStatus, SpdmListAttestationRequest,
        SpdmListAttestationRequestSelector, SpdmMachineAttestationMachineRequest,
        SpdmMachineAttestationTriggerRequest, SpdmSchedulingOutcome,
    };
    use sqlx::PgConnection;
    use state_controller::io::StateControllerIO;
    use tonic::Request;

    use crate::cfg::file::CarbideConfig;
    use crate::test_support::fixture_config::{FixtureDefault as _, MOCK_HOST_HARDWARE_CLASS};
    use crate::tests::common::api_fixtures::dpu::create_dpu_machine;
    use crate::tests::common::api_fixtures::host::{host_discover_dhcp, host_discover_machine};
    use crate::tests::common::api_fixtures::{
        TestEnv, TestEnvOverrides, create_managed_host, create_test_env,
        create_test_env_with_overrides, get_config,
    };

    fn machine_assessment_request(machine_id: MachineId) -> ListMachineAttestationStatusesRequest {
        ListMachineAttestationStatusesRequest {
            target: Some(Target::Machine(SpdmMachineAttestationMachineRequest {
                machine_id: Some(machine_id),
                redfish_timeout_secs: None,
            })),
        }
    }

    /// The default test config leaves SPDM disabled, matching a fresh
    /// deployment. `trigger_machine_attestation` refuses to schedule at a site
    /// with it switched off, so every test that drives a trigger turns it on.
    ///
    /// Enabling it also makes `create_managed_host` attest the machine during
    /// host init. Tests that model a misbehaving BMC therefore inject the fault
    /// after setup, so it applies to the trigger under test rather than to that
    /// unrelated attestation.
    fn spdm_enabled_config() -> CarbideConfig {
        let mut config = get_config();
        config.spdm.enabled = true;
        config
    }

    #[crate::sqlx_test]
    async fn nras_verdict_and_nonce_control_the_persisted_device_state(pool: sqlx::PgPool) {
        use base64::Engine;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;

        let appraisal_status =
            std::sync::Arc::new(std::sync::Mutex::new(nras::EarStatus::Affirming));
        let appraisal_error_details = std::sync::Arc::new(std::sync::Mutex::new(None));
        let appraisal_nonce_override = std::sync::Arc::new(std::sync::Mutex::new(None));
        let appraisal_claim_overrides =
            std::sync::Arc::new(std::sync::Mutex::new(serde_json::Map::new()));
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                nras_appraisal_status: Some(appraisal_status.clone()),
                nras_appraisal_error_details: Some(appraisal_error_details.clone()),
                nras_appraisal_nonce_override: Some(appraisal_nonce_override.clone()),
                nras_appraisal_claim_overrides: Some(appraisal_claim_overrides.clone()),
                ..Default::default()
            },
        )
        .await;
        let machine_id: MachineId = create_managed_host(&env).await.host().id.into();
        let device_id = "HGX_IRoT_GPU_0".to_string();

        // Exercise the controller's acceptance policy through persisted state,
        // leaving JWT signature and claim decoding coverage in the NRAS crate.
        let nonce_error = "NRAS response nonce does not match the attestation request";
        for (scenario, verdict, error_details, nonce_override, claim_overrides, expected_state) in [
            (
                "affirming with the submitted nonce",
                nras::EarStatus::Affirming,
                None,
                None,
                None,
                SpdmAttestationState::ApplyAppraisalPolicy,
            ),
            (
                "warning without a nonce preserves appraisal details",
                nras::EarStatus::Warning,
                Some(serde_json::json!({"reason": "test appraisal warning"})),
                Some(serde_json::Value::Null),
                None,
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::VerifierRejectedEvidence,
                    format!(
                        "NRAS verification failed for {device_id}: overall=Warning, device=Warning; details={{\"reason\":\"test appraisal warning\"}}; result=simulated-token",
                    ),
                )),
            ),
            (
                "contraindicated",
                nras::EarStatus::Contraindicated,
                None,
                None,
                None,
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::VerifierRejectedEvidence,
                    format!(
                        "NRAS verification failed for {device_id}: overall=Contraindicated, device=Contraindicated; details=no appraisal details were provided; result=simulated-token",
                    ),
                )),
            ),
            (
                "missing requested device",
                nras::EarStatus::Affirming,
                None,
                None,
                Some(serde_json::json!({"submods": {}})),
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::ResultMalformed,
                    format!("NRAS response is missing the requested device {device_id}"),
                )),
            ),
            (
                "unrecognised overall verdict",
                nras::EarStatus::Affirming,
                None,
                None,
                Some(serde_json::json!({"ear_status": "unexpected-overall"})),
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::VerifierRejectedEvidence,
                    format!(
                        "NRAS verification failed for {device_id}: overall=Unknown(\"unexpected-overall\"), device=Affirming; details=no appraisal details were provided; result=simulated-token",
                    ),
                )),
            ),
            (
                "unrecognised device verdict",
                nras::EarStatus::Affirming,
                None,
                None,
                Some(serde_json::json!({"submods": {&device_id: {
                    "eat_profile": "simulated-ear",
                    "ear_status": "unexpected-device",
                    "ear_verifier_claims": {},
                }}})),
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::VerifierRejectedEvidence,
                    format!(
                        "NRAS verification failed for {device_id}: overall=Affirming, device=Unknown(\"unexpected-device\"); details=no appraisal details were provided; result=simulated-token",
                    ),
                )),
            ),
            (
                "affirming without a nonce",
                nras::EarStatus::Affirming,
                None,
                Some(serde_json::Value::Null),
                None,
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::NonceMismatch,
                    nonce_error,
                )),
            ),
            (
                "affirming with a non-string nonce",
                nras::EarStatus::Affirming,
                None,
                Some(serde_json::json!(42)),
                None,
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::NonceMismatch,
                    nonce_error,
                )),
            ),
            (
                "affirming with a malformed nonce",
                nras::EarStatus::Affirming,
                None,
                Some(serde_json::json!("invalid Base64url!")),
                None,
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::NonceMismatch,
                    nonce_error,
                )),
            ),
            (
                "affirming with a different nonce",
                nras::EarStatus::Affirming,
                None,
                Some(serde_json::json!(URL_SAFE_NO_PAD.encode([0; 32]))),
                None,
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::NonceMismatch,
                    nonce_error,
                )),
            ),
        ] {
            let response = env
                .api
                .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id),
                    redfish_timeout_secs: u32::MAX,
                    attester_id_regex: None,
                }))
                .await
                .unwrap()
                .into_inner();
            let job_id = uuid::Uuid::try_from(response.job_id.unwrap()).unwrap();
            let load = || async {
                db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                    &env.pool,
                    &machine_id,
                    &device_id,
                    &job_id,
                )
                .await
                .unwrap()
            };
            let mut before = load().await;
            for _ in 0..10 {
                if before.state == SpdmAttestationState::NrasVerification {
                    break;
                }
                env.run_spdm_controller_iteration_no_requeue().await;
                before = load().await;
            }
            assert_eq!(
                before.state,
                SpdmAttestationState::NrasVerification,
                "{scenario}"
            );

            *appraisal_status.lock().unwrap() = verdict;
            *appraisal_error_details.lock().unwrap() = error_details;
            *appraisal_nonce_override.lock().unwrap() = nonce_override;
            *appraisal_claim_overrides.lock().unwrap() = claim_overrides
                .map(|claims: serde_json::Value| claims.as_object().unwrap().clone())
                .unwrap_or_default();
            env.run_spdm_controller_iteration_no_requeue().await;
            let after = load().await;
            assert_eq!(after.state, expected_state, "{scenario}");
            assert_ne!(after.state_version, before.state_version, "{scenario}");

            // Restoring a valid response must not reopen a failed job during finalisation.
            *appraisal_status.lock().unwrap() = nras::EarStatus::Affirming;
            *appraisal_nonce_override.lock().unwrap() = None;
            appraisal_claim_overrides.lock().unwrap().clear();
            for _ in 0..2 {
                env.run_spdm_controller_iteration_no_requeue().await;
            }
            let completed = load().await;
            let expected_completed_state = match expected_state {
                SpdmAttestationState::ApplyAppraisalPolicy => SpdmAttestationState::Passed,
                terminal_state => terminal_state,
            };
            assert_eq!(completed.state, expected_completed_state, "{scenario}");
            assert!(completed.completed_at.is_some(), "{scenario}");
        }
    }

    #[crate::sqlx_test]
    async fn an_untrusted_nras_result_fails_at_once_and_a_communication_error_retries(
        pool: sqlx::PgPool,
    ) {
        use nras::{InvalidResultKind, NrasError};

        let parse_error = Arc::new(std::sync::Mutex::new(None));
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                nras_parse_error: Some(parse_error.clone()),
                ..Default::default()
            },
        )
        .await;
        let machine_id: MachineId = create_managed_host(&env).await.host().id.into();
        let device_id = "HGX_IRoT_GPU_0".to_string();
        let untrusted = |kind| NrasError::InvalidResult {
            kind,
            detail: "check failed".to_string(),
        };

        for (scenario, error, expected_state) in [
            (
                "a communication error keeps the attester in verification",
                NrasError::Communication("unreachable".to_string()),
                SpdmAttestationState::NrasVerification,
            ),
            (
                "bad signature",
                untrusted(InvalidResultKind::SignatureInvalid),
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::ResultSignatureInvalid,
                    "NRAS result is not trusted: check failed",
                )),
            ),
            (
                "expired",
                untrusted(InvalidResultKind::Expired),
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::ResultExpired,
                    "NRAS result is not trusted: check failed",
                )),
            ),
            (
                "issuer mismatch",
                untrusted(InvalidResultKind::IssuerMismatch),
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::ResultIssuerMismatch,
                    "NRAS result is not trusted: check failed",
                )),
            ),
            (
                "unreadable",
                untrusted(InvalidResultKind::Malformed),
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::ResultMalformed,
                    "NRAS result is not trusted: check failed",
                )),
            ),
        ] {
            *parse_error.lock().unwrap() = None;
            let response = env
                .api
                .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id),
                    redfish_timeout_secs: u32::MAX,
                    attester_id_regex: None,
                }))
                .await
                .unwrap()
                .into_inner();
            let job_id = uuid::Uuid::try_from(response.job_id.unwrap()).unwrap();
            let load = || async {
                db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                    &env.pool,
                    &machine_id,
                    &device_id,
                    &job_id,
                )
                .await
                .unwrap()
            };
            for _ in 0..10 {
                if load().await.state == SpdmAttestationState::NrasVerification {
                    break;
                }
                env.run_spdm_controller_iteration_no_requeue().await;
            }
            assert_eq!(
                load().await.state,
                SpdmAttestationState::NrasVerification,
                "{scenario}"
            );

            *parse_error.lock().unwrap() = Some(error);
            env.run_spdm_controller_iteration_no_requeue().await;
            assert_eq!(load().await.state, expected_state, "{scenario}");

            // A later iteration without the error proceeds, so the job is not left running.
            *parse_error.lock().unwrap() = None;
            env.run_spdm_controller_iteration_no_requeue().await;
            if expected_state == SpdmAttestationState::NrasVerification {
                assert_eq!(
                    load().await.state,
                    SpdmAttestationState::ApplyAppraisalPolicy,
                    "{scenario}: retried"
                );
            }
            for _ in 0..2 {
                env.run_spdm_controller_iteration_no_requeue().await;
            }
        }
    }

    /// The fixture seeds a profile for the mock host's class, and creation
    /// rejects a duplicate class, so seeding unconditionally would panic the
    /// moment a test built a second environment on one pool. Nothing else
    /// holds the fixture to seeding only when the profile is absent.
    #[crate::sqlx_test]
    async fn a_second_spdm_environment_reuses_the_seeded_profile(pool: sqlx::PgPool) {
        for _ in 0..2 {
            let mut overrides = TestEnvOverrides::no_network_segments();
            overrides.config = Some(Box::new(spdm_enabled_config()));
            let _env = create_test_env_with_overrides(pool.clone(), overrides).await;
        }
    }

    #[crate::sqlx_test]
    async fn test_spdm_controller_persistence_honors_versions_and_terminal_results(
        pool: sqlx::PgPool,
    ) {
        let env = create_test_env(pool).await;
        let machine_id = create_managed_host(&env).await.host().id.into();
        let job_id = uuid::Uuid::new_v4();
        let object_id = SpdmObjectId(machine_id, "HGX_IRoT_GPU_0".to_string(), job_id);
        let old_version = ConfigVersion::initial();

        sqlx::query(
            "INSERT INTO spdm_machine_devices_attestation \
             (machine_id, device_id, nonce, state, state_version, job_id, started_at) \
             VALUES ($1, $2, gen_random_uuid(), $3, $4, $5, now())",
        )
        .bind(machine_id)
        .bind(&object_id.1)
        .bind(sqlx::types::Json(SpdmAttestationState::FetchMetadata))
        .bind(old_version)
        .bind(job_id)
        .execute(&env.pool)
        .await
        .unwrap();

        // Another iteration commits before the stale transition is persisted.
        let current_version = old_version.increment();
        let mut txn = env.db_txn().await;
        assert_eq!(
            db::attestation::spdm::persist_controller_state(
                &mut txn,
                &object_id,
                old_version,
                current_version,
                &SpdmAttestationState::FetchCertificate,
            )
            .await
            .unwrap(),
            db::ConditionalWrite::Applied(())
        );
        txn.commit().await.unwrap();

        // The same-state case pins the persistence contract, not an SPDM
        // handler path. Use a distinct replacement so IO cannot recompute it.
        let replacement_version = current_version.increment().increment();
        struct Case {
            scenario: &'static str,
            device_id: &'static str,
            old_version: ConfigVersion,
            state: SpdmAttestationState,
            expected: db::ConditionalWrite<(), db::ControllerStateNotCurrent>,
            stored_state: Option<(SpdmAttestationState, ConfigVersion)>,
        }
        let io = SpdmStateControllerIO::default();
        for case in [
            Case {
                scenario: "stale iteration cannot replace the committed state",
                device_id: "HGX_IRoT_GPU_0",
                old_version,
                state: SpdmAttestationState::Passed,
                expected: db::ConditionalWrite::NotApplied(db::ControllerStateNotCurrent),
                stored_state: Some((SpdmAttestationState::FetchCertificate, current_version)),
            },
            Case {
                scenario: "persistence stores the supplied version for the same state",
                device_id: "HGX_IRoT_GPU_0",
                old_version: current_version,
                state: SpdmAttestationState::FetchCertificate,
                expected: db::ConditionalWrite::Applied(()),
                stored_state: Some((SpdmAttestationState::FetchCertificate, replacement_version)),
            },
            Case {
                scenario: "missing device rejects the transition",
                device_id: "missing-device",
                old_version: replacement_version,
                state: SpdmAttestationState::Passed,
                expected: db::ConditionalWrite::NotApplied(db::ControllerStateNotCurrent),
                stored_state: None,
            },
        ] {
            let mut txn = env.db_txn().await;
            let write = io
                .persist_controller_state(
                    &mut txn,
                    &SpdmObjectId(machine_id, case.device_id.to_string(), job_id),
                    case.old_version,
                    replacement_version,
                    &case.state,
                )
                .await
                .unwrap();
            txn.commit().await.unwrap();
            assert_eq!(write, case.expected, "{}", case.scenario);

            let stored_state: Option<(sqlx::types::Json<SpdmAttestationState>, ConfigVersion)> =
                sqlx::query_as(
                    "SELECT state, state_version FROM spdm_machine_devices_attestation \
                     WHERE machine_id = $1 AND device_id = $2 AND job_id = $3",
                )
                .bind(machine_id)
                .bind(case.device_id)
                .bind(job_id)
                .fetch_optional(&env.pool)
                .await
                .unwrap();
            assert_eq!(
                stored_state.map(|(state, version)| (state.0, version)),
                case.stored_state,
                "{}",
                case.scenario
            );
        }

        // A request records intent without invalidating an in-flight transition.
        let mut txn = env.db_txn().await;
        db::attestation::spdm::request_attestation_cancellation(
            &mut txn,
            &job_id,
            SpdmCancellationTarget::Fail,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        let terminal_version = replacement_version.increment();
        let mut txn = env.db_txn().await;
        assert_eq!(
            io.persist_controller_state(
                &mut txn,
                &object_id,
                replacement_version,
                terminal_version,
                &SpdmAttestationState::Passed,
            )
            .await
            .unwrap(),
            db::ConditionalWrite::Applied(())
        );
        txn.commit().await.unwrap();

        // Terminal results stay final even with a pending marker and no completion
        // timestamp. Explicit queueing also exercises work discovered before completion.
        for state in [
            SpdmAttestationState::Passed,
            SpdmAttestationState::Failed(SpdmFailure::unknown("verification failed")),
            SpdmAttestationState::Waived,
        ] {
            sqlx::query(
                "UPDATE spdm_machine_devices_attestation
                SET state = $2, completed_at = NULL WHERE job_id = $1",
            )
            .bind(job_id)
            .bind(sqlx::types::Json(&state))
            .execute(&env.pool)
            .await
            .unwrap();
            let mut txn = env.db_txn().await;
            db::attestation::spdm::request_attestation_cancellation(
                &mut txn,
                &job_id,
                SpdmCancellationTarget::Fail,
            )
            .await
            .unwrap();
            txn.commit().await.unwrap();
            state_controller::controller::Enqueuer::<SpdmStateControllerIO>::new(env.pool.clone())
                .enqueue_object(&object_id)
                .await
                .unwrap();
            env.run_spdm_controller_iteration_no_requeue().await;
            let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                &env.pool,
                &machine_id,
                &object_id.1,
                &job_id,
            )
            .await
            .unwrap();
            assert_eq!(snapshot.state, state);
            assert_eq!(snapshot.state_version, terminal_version);
            assert!(snapshot.completed_at.is_some());
            assert_eq!(
                snapshot.cancellation_target,
                Some(SpdmCancellationTarget::Fail)
            );
            assert!(matches!(
                snapshot.state_outcome,
                Some(PersistentStateHandlerOutcome::DoNothing { .. })
            ));
        }
    }

    /// With SPDM off no state controller is spawned, so anything this scheduled
    /// would sit unprocessed forever. The "enabled" half of the contract is
    /// covered by every other test in this module, which all schedule
    /// successfully with SPDM on.
    #[crate::sqlx_test]
    async fn trigger_is_refused_when_spdm_is_disabled_for_the_site(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env(pool).await;
        assert!(
            !env.config.spdm.enabled,
            "this test relies on the default config leaving SPDM disabled"
        );

        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();
        // A manual selector cannot bypass the site-wide controller switch.
        for attester_id_regex in [None, Some("GPU_")] {
            let status = env
                .api
                .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id.into()),
                    redfish_timeout_secs: u32::MAX,
                    attester_id_regex: attester_id_regex.map(str::to_string),
                }))
                .await
                .expect_err("a site with SPDM disabled must not start attestation");

            assert_eq!(tonic::Code::Unavailable, status.code());
        }

        // Refusing has to leave no work behind: a caller that retries after
        // enabling SPDM should start from nothing.
        assert_eq!(0, list_machines_under_attestation(&env).await?.len());

        env.redfish_sim
            .set_create_client_error("disabled assessment must not contact BMCs");
        let assessment = env
            .api
            .list_machine_attestation_statuses(Request::new(machine_assessment_request(
                machine_id.into(),
            )))
            .await?
            .into_inner();
        assert_eq!(assessment.statuses.len(), 1);
        assert!(assessment.statuses[0].attestation_status.is_none());
        assert_eq!(
            assessment.statuses[0].attester_selection_status(),
            SpdmAttesterSelectionStatus::Disabled
        );

        Ok(())
    }

    /// The machine's published attestation alerts as `(id, target)` pairs, or
    /// `None` where it carries no attestation source at all.
    async fn attestation_alerts(
        pool: &sqlx::PgPool,
        machine_id: &MachineId,
    ) -> Result<Option<Vec<(String, Option<String>)>>, eyre::Error> {
        let published: Option<sqlx::types::Json<health_report::HealthReport>> = sqlx::query_scalar(
            "SELECT health_reports->'merges'->'attestation' FROM machines WHERE id = $1",
        )
        .bind(machine_id)
        .fetch_one(pool)
        .await?;
        Ok(published.map(|report| {
            report
                .0
                .alerts
                .into_iter()
                .map(|alert| (alert.id.as_str().to_string(), alert.target))
                .collect()
        }))
    }

    /// Reports and counts the applied selection alongside the exact job membership.
    #[crate::sqlx_test]
    async fn trigger_reports_the_selection_that_decided(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        const GPU_IDS: &[&str] = &["HGX_IRoT_GPU_0", "HGX_IRoT_GPU_1", "HGX_IRoT_GPU_2"];

        struct Case {
            scenario: &'static str,
            /// Replaces the profile the fixture seeded for the mock host's
            /// class, run before the trigger.
            reprofile: fn() -> Vec<(String, AttesterSelection)>,
            attester_id_regex: Option<&'static str>,
            expect_outcome: SpdmSchedulingOutcome,
            expect_attester_ids: &'static [&'static str],
            /// The same decision as the machine records it, or `None` where
            /// the case records nothing and has to leave the stored decision
            /// as it found it. Spelled out rather than mapped from
            /// `expect_outcome`, so a wrong recording cannot be hidden by the
            /// mapping that produced it.
            expect_recorded: Option<SchedulingOutcome>,
            /// The coverage alert the decision publishes, or `None` where the
            /// outcome reports no gap. No case here finishes an attestation,
            /// so no failure alert joins it.
            expect_alert: Option<&'static str>,
            expect_fallback: bool,
            expect_metric_outcome: &'static str,
            expect_profile_source: &'static str,
        }

        let cases = [
            Case {
                scenario: "a profile written for the class attests what it names",
                reprofile: || vec![(MOCK_HOST_HARDWARE_CLASS.to_string(), gpu_allowlist())],
                attester_id_regex: None,
                expect_outcome: SpdmSchedulingOutcome::Scheduled,
                expect_attester_ids: GPU_IDS,
                expect_recorded: Some(SchedulingOutcome::Scheduled),
                expect_alert: None,
                expect_fallback: false,
                expect_metric_outcome: "scheduled",
                expect_profile_source: "class",
            },
            Case {
                scenario: "the any profile covers a class nobody wrote one for",
                reprofile: || vec![(ANY_HARDWARE_CLASS.to_string(), gpu_allowlist())],
                attester_id_regex: None,
                expect_outcome: SpdmSchedulingOutcome::Scheduled,
                expect_attester_ids: GPU_IDS,
                expect_recorded: Some(SchedulingOutcome::Scheduled),
                expect_alert: None,
                expect_fallback: true,
                expect_metric_outcome: "scheduled",
                expect_profile_source: "any_fallback",
            },
            Case {
                scenario: "NONE attests nothing without contacting the BMC",
                reprofile: || {
                    vec![(
                        MOCK_HOST_HARDWARE_CLASS.to_string(),
                        AttesterSelection {
                            mode: AttesterSelectionMode::None,
                            component_ids: Vec::new(),
                        },
                    )]
                },
                attester_id_regex: None,
                expect_outcome: SpdmSchedulingOutcome::AttestationDisabled,
                expect_attester_ids: &[],
                expect_recorded: Some(SchedulingOutcome::AttestationDisabled),
                expect_alert: None,
                expect_fallback: false,
                expect_metric_outcome: "attestation_disabled",
                expect_profile_source: "class",
            },
            Case {
                scenario: "an unprofiled class names the missing profile",
                reprofile: Vec::new,
                attester_id_regex: None,
                expect_outcome: SpdmSchedulingOutcome::NoProfile,
                expect_attester_ids: &[],
                expect_recorded: Some(SchedulingOutcome::NoProfile),
                expect_alert: None,
                expect_fallback: false,
                expect_metric_outcome: "no_profile",
                expect_profile_source: "unprofiled",
            },
            Case {
                scenario: "a profile naming absent attesters is not silent",
                reprofile: || {
                    vec![(
                        MOCK_HOST_HARDWARE_CLASS.to_string(),
                        AttesterSelection {
                            mode: AttesterSelectionMode::Allowlist,
                            component_ids: vec![ComponentIdMatch::Exact("NOT_PRESENT".to_string())],
                        },
                    )]
                },
                attester_id_regex: None,
                expect_outcome: SpdmSchedulingOutcome::PolicyMatchedNothing,
                expect_attester_ids: &[],
                expect_recorded: Some(SchedulingOutcome::PolicyMatchedNothing),
                expect_alert: Some("AttestationPolicyUnsatisfied"),
                expect_fallback: false,
                expect_metric_outcome: "policy_matched_nothing",
                expect_profile_source: "class",
            },
            Case {
                // The absent pattern is reported without costing the GPUs the
                // present one matched, which is the whole point of keeping this
                // apart from PolicyMatchedNothing.
                scenario: "one absent pattern does not stop the attesters that are there",
                reprofile: || {
                    vec![(
                        MOCK_HOST_HARDWARE_CLASS.to_string(),
                        AttesterSelection {
                            mode: AttesterSelectionMode::Allowlist,
                            component_ids: vec![
                                ComponentIdMatch::Prefix("HGX_IRoT_GPU".to_string()),
                                ComponentIdMatch::Exact("NOT_PRESENT".to_string()),
                            ],
                        },
                    )]
                },
                attester_id_regex: None,
                expect_outcome: SpdmSchedulingOutcome::PartiallySatisfied,
                expect_attester_ids: GPU_IDS,
                expect_recorded: Some(SchedulingOutcome::PartiallySatisfied),
                expect_alert: Some("AttestationPolicyUnsatisfied"),
                expect_fallback: false,
                expect_metric_outcome: "partially_satisfied",
                expect_profile_source: "class",
            },
            Case {
                scenario: "an exact regex overrides NONE and retains device eligibility",
                reprofile: || {
                    vec![(
                        MOCK_HOST_HARDWARE_CLASS.to_string(),
                        AttesterSelection {
                            mode: AttesterSelectionMode::None,
                            component_ids: Vec::new(),
                        },
                    )]
                },
                // The simulator also reports disabled and non-SPDM entries with this ID.
                attester_id_regex: Some("^HGX_IRoT_GPU_1$"),
                expect_outcome: SpdmSchedulingOutcome::AttesterOverrideScheduled,
                expect_attester_ids: &["HGX_IRoT_GPU_1"],
                expect_recorded: Some(SchedulingOutcome::AttesterOverrideScheduled),
                expect_alert: None,
                expect_fallback: false,
                expect_metric_outcome: "attester_override_scheduled",
                expect_profile_source: "unprofiled",
            },
            Case {
                scenario: "an unanchored regex selects multiple devices without a profile",
                reprofile: Vec::new,
                attester_id_regex: Some("GPU_[02]$"),
                expect_outcome: SpdmSchedulingOutcome::AttesterOverrideScheduled,
                expect_attester_ids: &["HGX_IRoT_GPU_0", "HGX_IRoT_GPU_2"],
                expect_recorded: Some(SchedulingOutcome::AttesterOverrideScheduled),
                expect_alert: None,
                expect_fallback: false,
                expect_metric_outcome: "attester_override_scheduled",
                expect_profile_source: "unprofiled",
            },
            Case {
                scenario: "an unmatched regex does not fall back to the profile",
                reprofile: || vec![(MOCK_HOST_HARDWARE_CLASS.to_string(), gpu_allowlist())],
                attester_id_regex: Some("^NOT_PRESENT$"),
                expect_outcome: SpdmSchedulingOutcome::AttesterOverrideMatchedNothing,
                expect_attester_ids: &[],
                // One operator's request, not the machine's policy: it is
                // reported to the caller and left out of the record.
                expect_recorded: None,
                expect_alert: None,
                expect_fallback: false,
                expect_metric_outcome: "attester_override_matched_nothing",
                expect_profile_source: "unprofiled",
            },
        ];

        // One host, reused: the fixture attests it during init, which needs
        // the profile it seeded, so every case rewrites the profiles only
        // after the host exists.
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();
        let profile_snapshot_query =
            "SELECT COALESCE(jsonb_agg(to_jsonb(p) ORDER BY hardware_class), '[]'::jsonb)
             FROM attestation_profiles p";

        for case in cases {
            // Isolate each policy case from the jobs scheduled by earlier cases.
            let mut txn = env.pool.txn_begin().await?;
            sqlx::query("DELETE FROM attestation_profiles")
                .execute(&mut *txn)
                .await?;
            sqlx::query("DELETE FROM spdm_machine_devices_attestation")
                .execute(&mut *txn)
                .await?;
            for (hardware_class, selection) in (case.reprofile)() {
                db::attestation_profile::create(
                    &mut txn,
                    &hardware_class,
                    &AttestationPolicyDocument::new(selection),
                    "test",
                )
                .await?;
            }
            let profiles_before: serde_json::Value = sqlx::query_scalar(profile_snapshot_query)
                .fetch_one(&mut *txn)
                .await?;
            txn.commit().await?;

            // Capture only this environment's metrics after earlier work has finished.
            let metrics = MetricsCapture::for_registry(env.test_meter.registry());
            let recorded_before =
                db::machine::get_attestation_scheduling(&env.pool, &machine_id).await?;
            let metric_labels = [
                ("outcome", case.expect_metric_outcome),
                ("profile_source", case.expect_profile_source),
            ];
            let (response, logs) = capture_logs_async(env.api.trigger_machine_attestation(
                Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id.into()),
                    redfish_timeout_secs: u32::MAX,
                    attester_id_regex: case.attester_id_regex.map(str::to_string),
                }),
            ))
            .await;
            let response = response?.into_inner();

            // The request must emit exactly one event with its own labels, so an
            // override cannot also be counted as a profile-driven outcome.
            let scheduling_events = logs
                .iter()
                .filter(|log| log.field("event_name") == Some("attestation_scheduled"))
                .collect::<Vec<_>>();
            assert_eq!(scheduling_events.len(), 1, "{}", case.scenario);
            let event = scheduling_events[0];
            assert_eq!(
                event.field("machine_id"),
                Some(machine_id.to_string().as_str()),
                "{}",
                case.scenario
            );
            assert_eq!(
                event.field("metric_name"),
                Some("carbide_attestation_scheduling_total"),
                "{}",
                case.scenario
            );
            for (label, value) in metric_labels {
                assert_eq!(
                    event.field(label),
                    Some(value),
                    "{}: {label}",
                    case.scenario
                );
            }
            assert_eq!(
                metrics.counter_delta("carbide_attestation_scheduling_total", &metric_labels),
                1.0,
                "{}: the request must increment its scheduling counter exactly once",
                case.scenario
            );

            assert_eq!(case.expect_outcome, response.outcome(), "{}", case.scenario);
            assert_eq!(
                case.expect_attester_ids.len() as i32,
                response.devices_under_attestation,
                "{}",
                case.scenario
            );
            assert_eq!(
                case.expect_fallback, response.used_any_fallback,
                "{}",
                case.scenario
            );
            assert_eq!(
                MOCK_HOST_HARDWARE_CLASS, response.resolved_hardware_class,
                "{}: the class is reported whether or not it had a profile",
                case.scenario
            );
            assert_eq!(
                case.attester_id_regex.is_none()
                    && case.expect_outcome != SpdmSchedulingOutcome::NoProfile,
                response.profile_version.is_some(),
                "{}: a version is reported exactly when a profile decided",
                case.scenario
            );

            // Every outcome records its decision, including the ones here that
            // create no job and so have no later moment to report from.
            let recorded = db::machine::get_attestation_scheduling(&env.pool, &machine_id).await?;
            if let Some(expect_recorded) = case.expect_recorded {
                let recorded = recorded.expect("every trigger that decides records it");
                assert_eq!(
                    recorded.decision.outcome, expect_recorded,
                    "{}",
                    case.scenario
                );
                assert_eq!(
                    (
                        recorded.decision.hardware_class.as_deref(),
                        recorded.job_id.is_some(),
                        recorded.unsatisfied.is_some(),
                    ),
                    (
                        Some(MOCK_HOST_HARDWARE_CLASS),
                        !case.expect_attester_ids.is_empty(),
                        matches!(
                            expect_recorded,
                            SchedulingOutcome::PartiallySatisfied
                                | SchedulingOutcome::PolicyMatchedNothing
                        ),
                    ),
                    "{}: the record names the class, the job it created, and the \
                 requirement the profile left unsatisfied",
                    case.scenario
                );
                // An override is stored nowhere else, so the record has to carry
                // the attesters it put in scope for the report to read them back.
                assert_eq!(
                    recorded.attester_override,
                    case.attester_id_regex.is_some().then(|| {
                        case.expect_attester_ids
                            .iter()
                            .map(|id| id.to_string())
                            .collect::<Vec<_>>()
                    }),
                    "{}: the record carries the attesters the override put in scope",
                    case.scenario
                );
            } else {
                assert_eq!(
                    recorded, recorded_before,
                    "{}: the trigger has to leave the stored decision alone",
                    case.scenario
                );
            }

            // The same trigger publishes the alerts that decision calls for.
            assert_eq!(
                attestation_alerts(&env.pool, &machine_id).await?,
                case.expect_alert
                    .map(|id| vec![(id.to_string(), Some(MOCK_HOST_HARDWARE_CLASS.to_string()))]),
                "{}: the published coverage alert names the requirement and \
                 targets the class",
                case.scenario
            );

            assert_eq!(
                response.attester_id_regex.as_deref(),
                case.attester_id_regex,
                "{}",
                case.scenario
            );
            assert_eq!(
                response.attester_ids, case.expect_attester_ids,
                "{}",
                case.scenario
            );

            // Reload the job to prove that the response describes committed work.
            let rows: Vec<(String, uuid::Uuid, DateTime<Utc>, bool)> = sqlx::query_as(
                "SELECT device_id, job_id, started_at, triggered_by_mh_controller
                 FROM spdm_machine_devices_attestation WHERE machine_id = $1 ORDER BY device_id",
            )
            .bind(machine_id)
            .fetch_all(&env.pool)
            .await?;
            assert_eq!(
                rows.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(),
                case.expect_attester_ids,
                "{}",
                case.scenario
            );
            let reported_job_id = response.job_id.map(uuid::Uuid::try_from).transpose()?;
            assert_eq!(
                reported_job_id.is_some(),
                !rows.is_empty(),
                "{}",
                case.scenario
            );
            assert_eq!(
                response.started_at.is_some(),
                !rows.is_empty(),
                "{}",
                case.scenario
            );
            for (_, job_id, started_at, controller_triggered) in rows {
                assert_eq!(Some(job_id), reported_job_id, "{}", case.scenario);
                assert_eq!(
                    Some(rpc::Timestamp::from(started_at)),
                    response.started_at,
                    "{}",
                    case.scenario
                );
                assert!(
                    !controller_triggered,
                    "{}: gRPC jobs have external provenance",
                    case.scenario
                );
            }

            // Overrides must leave both the policy document and its revision intact.
            let profiles_after: serde_json::Value = sqlx::query_scalar(profile_snapshot_query)
                .fetch_one(&env.pool)
                .await?;
            assert_eq!(profiles_before, profiles_after, "{}", case.scenario);
        }

        Ok(())
    }

    /// The outcomes a profile settles on its own report the same answer over a
    /// BMC that cannot be reached, which is what makes them answerable without
    /// it. Client creation is forced to fail for the duration, so contacting
    /// the BMC at all would surface as an error instead of the outcome.
    ///
    /// Both early returns are covered: `NoProfile` leaves during profile
    /// resolution, `AttestationDisabled` after it. The site every deployment
    /// starts as, with no profiles written, is the first of them.
    #[crate::sqlx_test]
    async fn the_outcomes_a_profile_settles_never_reach_the_bmc(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        struct Case {
            scenario: &'static str,
            profiles: fn() -> Vec<(String, AttesterSelection)>,
            expect_outcome: SpdmSchedulingOutcome,
            expect_selection: SpdmAttesterSelectionStatus,
        }

        let cases = [
            Case {
                scenario: "NONE is answered from the profile alone",
                profiles: || {
                    vec![(
                        MOCK_HOST_HARDWARE_CLASS.to_string(),
                        AttesterSelection {
                            mode: AttesterSelectionMode::None,
                            component_ids: Vec::new(),
                        },
                    )]
                },
                expect_outcome: SpdmSchedulingOutcome::AttestationDisabled,
                expect_selection: SpdmAttesterSelectionStatus::Disabled,
            },
            Case {
                scenario: "a class nobody profiled has nothing to ask the BMC for",
                profiles: Vec::new,
                expect_outcome: SpdmSchedulingOutcome::NoProfile,
                expect_selection: SpdmAttesterSelectionStatus::NoProfile,
            },
        ];

        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        // After setup, which attests the host over a BMC that answers.
        env.redfish_sim
            .set_create_client_error("the BMC cannot be reached");

        for case in cases {
            let mut txn = env.pool.txn_begin().await?;
            sqlx::query("DELETE FROM attestation_profiles")
                .execute(&mut *txn)
                .await?;
            for (hardware_class, selection) in (case.profiles)() {
                db::attestation_profile::create(
                    &mut txn,
                    &hardware_class,
                    &AttestationPolicyDocument::new(selection),
                    "test",
                )
                .await?;
            }
            txn.commit().await?;

            let response = env
                .api
                .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id.into()),
                    redfish_timeout_secs: u32::MAX,
                    attester_id_regex: None,
                }))
                .await?
                .into_inner();

            assert_eq!(case.expect_outcome, response.outcome(), "{}", case.scenario);
            let assessment = env
                .api
                .list_machine_attestation_statuses(Request::new(machine_assessment_request(
                    machine_id.into(),
                )))
                .await?
                .into_inner();
            assert_eq!(assessment.statuses.len(), 1, "{}", case.scenario);
            let row = &assessment.statuses[0];
            assert!(row.attestation_status.is_none(), "{}", case.scenario);
            assert_eq!(
                row.attester_selection_status(),
                case.expect_selection,
                "{}",
                case.scenario
            );
        }

        Ok(())
    }

    /// The other half of that contract: a profile that does need the BMC
    /// still fails when it cannot be reached, reported as the Redfish problem
    /// it is so an operator gets the reachability mitigation rather than a
    /// generic attestation failure.
    #[crate::sqlx_test]
    async fn a_profile_needing_an_unreachable_bmc_reports_a_redfish_error(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        let mut txn = env.pool.txn_begin().await?;
        sqlx::query("DELETE FROM attestation_profiles")
            .execute(&mut *txn)
            .await?;
        db::attestation_profile::create(
            &mut txn,
            MOCK_HOST_HARDWARE_CLASS,
            &AttestationPolicyDocument::new(gpu_allowlist()),
            "test",
        )
        .await?;
        txn.commit().await?;

        env.redfish_sim
            .set_create_client_error("the BMC cannot be reached");

        let status = env
            .api
            .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                machine_id: Some(machine_id.into()),
                redfish_timeout_secs: u32::MAX,
                attester_id_regex: None,
            }))
            .await
            .expect_err("a profile naming attesters cannot be satisfied without the BMC");

        let assessment_error = env
            .api
            .list_machine_attestation_statuses(Request::new(machine_assessment_request(
                machine_id.into(),
            )))
            .await
            .expect_err("a definitive assessment must report BMC failures");
        for status in [status, assessment_error] {
            assert_eq!(
                Some("NICO-REDFISH-500"),
                status
                    .metadata()
                    .get("nico-error-code")
                    .map(|code| code.to_str().expect("the error code is ASCII"))
            );
        }
        Ok(())
    }

    fn gpu_allowlist() -> AttesterSelection {
        AttesterSelection {
            mode: AttesterSelectionMode::Allowlist,
            component_ids: vec![ComponentIdMatch::Prefix("HGX_IRoT_GPU".to_string())],
        }
    }

    #[crate::sqlx_test]
    async fn trigger_rejects_invalid_regexes_before_bmc_access(
        pool: sqlx::PgPool,
    ) -> eyre::Result<()> {
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides::with_config(spdm_enabled_config()),
        )
        .await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();
        let row_count_query = "SELECT count(*) FROM spdm_machine_devices_attestation";
        let rows_before: i64 = sqlx::query_scalar(row_count_query)
            .fetch_one(&env.pool)
            .await?;

        // A parser that reached Redfish would return the injected error instead.
        env.redfish_sim
            .set_create_client_error("invalid regex must not contact the BMC");
        for pattern in ["", "["] {
            let error = env
                .api
                .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id.into()),
                    redfish_timeout_secs: 60,
                    attester_id_regex: Some(pattern.to_string()),
                }))
                .await
                .unwrap_err();
            assert_eq!(
                error.code(),
                tonic::Code::InvalidArgument,
                "pattern: {pattern:?}"
            );
        }

        // Validation must preserve the jobs that host setup already completed.
        let rows_after: i64 = sqlx::query_scalar(row_count_query)
            .fetch_one(&env.pool)
            .await?;
        assert_eq!(rows_before, rows_after);
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_component_integrity_fails_no_attestation_started(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;

        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        // set up redfish to return no component integrities
        env.redfish_sim.set_no_component_integrities(true);

        // The profile reports an unmet requirement; the override reports empty inventory.
        for (attester_id_regex, expected_outcome) in [
            (None, SpdmSchedulingOutcome::PolicyMatchedNothing),
            (Some("GPU_"), SpdmSchedulingOutcome::NoAttestersFound),
        ] {
            let response = env
                .api
                .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id.into()),
                    redfish_timeout_secs: u32::MAX,
                    attester_id_regex: attester_id_regex.map(str::to_string),
                }))
                .await?
                .into_inner();

            assert_eq!(response.outcome(), expected_outcome);
            assert!(response.job_id.is_none());
            assert!(response.started_at.is_none());
            assert!(response.attester_ids.is_empty());
            assert_eq!(response.attester_id_regex.as_deref(), attester_id_regex);
        }

        // device attestations should not be created
        let machine_ids = list_machines_under_attestation(&env).await?;

        assert_eq!(0, machine_ids.len());

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_fetch_metadata_fails_state_does_not_change(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;

        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        // set up redfish to return an error in FetchMetadata state
        env.redfish_sim.set_firmware_for_component_error(true);

        let response = env
            .api
            .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                machine_id: Some(machine_id.into()),
                redfish_timeout_secs: u32::MAX,
                attester_id_regex: None,
            }))
            .await?;

        assert_eq!(3, response.into_inner().devices_under_attestation);

        // device attestations should be created
        let machine_ids = list_machines_under_attestation(&env).await?;

        assert_eq!(1, machine_ids.len());

        // redfish will return an error
        let mut txn = env.pool.txn_begin().await.unwrap();

        let object_ids = db::attestation::spdm::find_machine_ids_for_attestation(&mut txn)
            .await
            .expect("Failed getting object ids for attestation");

        for _ in 0..5 {
            env.run_spdm_controller_iteration_no_requeue().await;
        }

        for object_id in &*object_ids {
            let SpdmObjectId(_, device_id, job_id) = object_id;
            let (attestation_state, _) =
                get_state_from_db(&mut txn, &machine_id, device_id, job_id)
                    .await
                    .expect("Failed getting attestation state from the DB");

            assert!(
                matches!(attestation_state, SpdmAttestationState::FetchMetadata),
                "expected FetchMetadata, got: {:?}",
                attestation_state
            );
        }

        Ok(())
    }

    #[crate::sqlx_test]
    async fn an_unsupported_firmware_version_fails_the_attester(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        // The simulator answers NotSupported for the firmware version of any non-GPU attester.
        let job_id = uuid::Uuid::try_from(
            env.api
                .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id.into()),
                    redfish_timeout_secs: u32::MAX,
                    attester_id_regex: Some("^ERoT_BMC_0$".to_string()),
                }))
                .await?
                .into_inner()
                .job_id
                .unwrap(),
        )?;
        env.run_spdm_controller_iteration_no_requeue().await;

        let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
            &env.pool,
            &machine_id,
            &"ERoT_BMC_0".to_string(),
            &job_id,
        )
        .await?;
        assert_eq!(
            snapshot.state,
            SpdmAttestationState::Failed(SpdmFailure::new(
                SpdmFailureReason::FirmwareVersionUnavailable,
                "BMC does not provide a firmware version for this component",
            ))
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_poll_evidence_fails_controller_retries_then_fails(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;

        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        let response = env
            .api
            .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                machine_id: Some(machine_id.into()),
                redfish_timeout_secs: u32::MAX,
                attester_id_regex: None,
            }))
            .await?;

        assert_eq!(3, response.into_inner().devices_under_attestation);

        // device attestations should be created
        let machine_ids = list_machines_under_attestation(&env).await?;

        assert_eq!(1, machine_ids.len());

        let mut txn = env.pool.txn_begin().await.unwrap();

        // Reach polling, then model a BMC that removed tasks after cancellation
        // completed without the controller's waiting-state transition being saved.
        for _ in 0..3 {
            env.run_spdm_controller_iteration_no_requeue().await;
        }

        let object_ids = db::attestation::spdm::find_machine_ids_for_attestation(&mut txn)
            .await
            .expect("Failed getting object ids for attestation");

        for (object_id, status_code) in object_ids.iter().zip(
            [http::StatusCode::NOT_FOUND, http::StatusCode::GONE]
                .into_iter()
                .cycle(),
        ) {
            let SpdmObjectId(_, device_id, job_id) = object_id;
            let (state, _) = get_state_from_db(&mut txn, &machine_id, device_id, job_id).await?;
            let SpdmAttestationState::PollEvidenceCollection { task_id, .. } = state else {
                panic!("expected PollEvidenceCollection, got: {state:?}");
            };
            env.redfish_sim.set_task_http_error(&task_id, status_code);
        }
        env.run_spdm_controller_iteration_no_requeue().await;
        for SpdmObjectId(_, device_id, job_id) in &object_ids {
            let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                &mut txn,
                &machine_id,
                device_id,
                job_id,
            )
            .await?;
            assert!(matches!(
                snapshot.state,
                SpdmAttestationState::WaitForTaskCancellation { retry_count: 0, .. }
            ));
            assert!(snapshot.evidence_collection_locked);
        }

        // Missing tasks count as stopped during cleanup, consuming one retry
        // and releasing the claim before another collection can begin.
        env.run_spdm_controller_iteration_no_requeue().await;
        for SpdmObjectId(_, device_id, job_id) in &object_ids {
            let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                &mut txn,
                &machine_id,
                device_id,
                job_id,
            )
            .await?;
            assert_eq!(
                snapshot.state,
                SpdmAttestationState::TriggerEvidenceCollection {
                    retry_count: 1,
                    redfish_retry_count: 0,
                    last_redfish_failure_tstamp: None,
                }
            );
            assert!(!snapshot.evidence_collection_locked);
        }

        // Continue retrying terminal exceptions within the same collection budget.
        env.redfish_sim
            .set_get_task_trigger_evidence_returns_exception(true);
        for _ in 0..4 {
            env.run_spdm_controller_iteration_no_requeue().await;
        }

        for object_id in &*object_ids {
            let SpdmObjectId(_, device_id, job_id) = object_id;
            let (attestation_state, _) =
                get_state_from_db(&mut txn, &machine_id, device_id, job_id)
                    .await
                    .expect("Failed getting attestation state from the DB");

            assert!(
                matches!(
                    attestation_state,
                    SpdmAttestationState::TriggerEvidenceCollection {
                        retry_count: 3,
                        redfish_retry_count: 0,
                        last_redfish_failure_tstamp: None,
                    }
                ),
                "expected Trigger, got: {:?}",
                attestation_state
            );
        }

        // now let's just move to the failed state
        for _ in 0..8 {
            env.run_spdm_controller_iteration_no_requeue().await;
        }

        for object_id in &*object_ids {
            let SpdmObjectId(_, device_id, job_id) = object_id;
            let (attestation_state, _) =
                get_state_from_db(&mut txn, &machine_id, device_id, job_id)
                    .await
                    .expect("Failed getting attestation state from the DB");

            assert!(
                matches!(attestation_state, SpdmAttestationState::Failed { .. }),
                "expected Failed, got: {:?}",
                attestation_state
            );
        }

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_evidence_collection_is_serialized_per_device(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        // A short custom timeout distinguishes cleanup from the one-minute retry delay.
        let mut config = spdm_enabled_config();
        config.spdm_state_controller.cancellation_timeout = chrono::Duration::seconds(30);
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(config)),
                ..Default::default()
            },
        )
        .await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();
        // Host setup already performed attestation; count only requests from
        // the two jobs below.
        let initial_requests = env.redfish_sim.evidence_collection_requests().len();
        // Keep BMC tasks "running" to force an overlap
        env.redfish_sim.set_evidence_collection_running(true);

        // Start job A and advance through metadata, certificate, and collection.
        let first_job_id = uuid::Uuid::try_from(
            env.api
                .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id.into()),
                    redfish_timeout_secs: u32::MAX,
                    attester_id_regex: None,
                }))
                .await?
                .into_inner()
                .job_id
                .unwrap(),
        )?;
        for _ in 0..3 {
            env.run_spdm_controller_iteration_no_requeue().await;
        }

        let devices =
            db::attestation::spdm::get_attestations_for_job_id(&env.pool, &first_job_id).await?;
        assert_eq!(3, devices.len());
        // Different devices can collect at the same time. Each must retain its
        // own claim while the BMC is still producing evidence.
        for device in &devices {
            let attestation = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                &env.pool,
                &machine_id,
                &device.device_id,
                &first_job_id,
            )
            .await?;
            assert!(matches!(
                attestation.state,
                SpdmAttestationState::PollEvidenceCollection { retry_count: 0, .. }
            ));
            // each device has its own lock, and, since we've set env.redfish_sim.set_evidence_collection_running(true);
            // the lock with persist as the evidence collection is ongoing.
            assert!(attestation.evidence_collection_locked);
            assert!(attestation.evidence.is_none());
        }
        assert_eq!(
            initial_requests + devices.len(),
            env.redfish_sim.evidence_collection_requests().len()
        );

        // Start job B for the same machine while A still owns all device claims.
        let second_job_id = uuid::Uuid::try_from(
            env.api
                .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id.into()),
                    redfish_timeout_secs: u32::MAX,
                    attester_id_regex: None,
                }))
                .await?
                .into_inner()
                .job_id
                .unwrap(),
        )?;
        assert_ne!(first_job_id, second_job_id);
        // Reach TriggerEvidenceCollection and attempt to acquire each held claim.
        for _ in 0..3 {
            env.run_spdm_controller_iteration_no_requeue().await;
        }
        for device in &devices {
            let second = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                &env.pool,
                &machine_id,
                &device.device_id,
                &second_job_id,
            )
            .await?;
            assert_eq!(
                second.state,
                SpdmAttestationState::TriggerEvidenceCollection {
                    retry_count: 0,
                    redfish_retry_count: 0,
                    last_redfish_failure_tstamp: None,
                }
            );
            assert!(!second.evidence_collection_locked);
            assert!(second.evidence.is_none());
            // Prove B reached the claim check, rather than stalling on an
            // unrelated error before it could attempt collection.
            assert!(
                matches!(
                    second.state_outcome,
                    Some(PersistentStateHandlerOutcome::Wait { ref reason, .. })
                        if reason == "Evidence collection claim is unavailable or attestation state changed"
                ),
                "expected claim contention, got {:?}",
                second.state_outcome
            );
        }
        assert_eq!(
            initial_requests + devices.len(),
            env.redfish_sim.evidence_collection_requests().len(),
            "the waiting job must not send a collection request"
        );

        // Completion still wins after the polling deadline: save A's evidence
        // and release its claims as it advances to verification.
        let old_time = Utc::now() - chrono::Duration::minutes(2);
        let old_version: ConfigVersion = format!("V1-T{}", old_time.timestamp_micros()).parse()?;
        sqlx::query(
            "UPDATE spdm_machine_devices_attestation SET state_version = $2 WHERE job_id = $1",
        )
        .bind(first_job_id)
        .bind(old_version)
        .execute(&env.pool)
        .await?;
        env.redfish_sim.set_evidence_collection_running(false);
        env.run_spdm_controller_iteration_no_requeue().await;
        for device in &devices {
            let first = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                &env.pool,
                &machine_id,
                &device.device_id,
                &first_job_id,
            )
            .await?;
            assert_eq!(first.state, SpdmAttestationState::NrasVerification);
            assert!(
                first.evidence.is_some(),
                "evidence must be saved before releasing the claim"
            );
            assert!(!first.evidence_collection_locked);
        }

        // Device iteration order is unspecified: B may have started in the
        // iteration that released A's claim, or may need one more iteration.
        // Keep B's tasks running so we can inspect its newly acquired claims.
        env.redfish_sim.set_evidence_collection_running(true);
        env.run_spdm_controller_iteration_no_requeue().await;
        let requests = env.redfish_sim.evidence_collection_requests();
        assert_eq!(initial_requests + 2 * devices.len(), requests.len());
        for device in &devices {
            let second = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                &env.pool,
                &machine_id,
                &device.device_id,
                &second_job_id,
            )
            .await?;
            assert!(matches!(
                second.state,
                SpdmAttestationState::PollEvidenceCollection { retry_count: 0, .. }
            ));
            assert!(second.evidence_collection_locked);
            assert!(second.evidence.is_none());
            // The nonce identifies B's request even though both jobs use the
            // same evidence URL for this device.
            assert_eq!(
                1,
                requests
                    .iter()
                    .filter(|(url, nonce)| Some(url) == second.evidence_target.as_ref()
                        && nonce == &second.nonce_hex())
                    .count(),
                "the second job must start collection exactly once for {}",
                device.device_id
            );
        }

        // Model exhausted POST failures with no task ID while B still owns the claims.
        // Keep the simulated BMC tasks running: expiry does not establish that they stopped.
        for (scenario, time_since_failure, release_claim) in [
            (
                "cleanup grace remains",
                chrono::Duration::seconds(15),
                false,
            ),
            ("cleanup grace expired", chrono::Duration::seconds(45), true),
        ] {
            let retry_state = SpdmAttestationState::TriggerEvidenceCollection {
                retry_count: 0,
                redfish_retry_count: 6,
                last_redfish_failure_tstamp: Some(Utc::now() - time_since_failure),
            };
            sqlx::query("UPDATE spdm_machine_devices_attestation SET state = $2 WHERE job_id = $1")
                .bind(second_job_id)
                .bind(sqlx::types::Json(&retry_state))
                .execute(&env.pool)
                .await?;

            env.run_spdm_controller_iteration_no_requeue().await;
            for device in &devices {
                let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                    &env.pool,
                    &machine_id,
                    &device.device_id,
                    &second_job_id,
                )
                .await?;
                let expected_state = if release_claim {
                    SpdmAttestationState::Failed(SpdmFailure::new(
                        SpdmFailureReason::RedfishRetriesExhausted,
                        "Exceeded redfish retry limit while attempting to collect evidence",
                    ))
                } else {
                    retry_state.clone()
                };
                assert_eq!(snapshot.state, expected_state, "{scenario}");
                assert_eq!(
                    snapshot.evidence_collection_locked, !release_claim,
                    "{scenario}"
                );
                if !release_claim {
                    // The persisted reason proves the timeout branch ran rather than an error path.
                    assert!(
                        matches!(snapshot.state_outcome,
                            Some(PersistentStateHandlerOutcome::Wait { ref reason, .. })
                                if reason == "Redfish retries exhausted; waiting for the cancellation timeout before releasing the evidence collection lock"),
                        "{scenario}: expected cleanup wait, got {:?}",
                        snapshot.state_outcome
                    );
                }
                assert!(snapshot.evidence.is_none(), "{scenario}");
            }
            assert_eq!(
                initial_requests + 2 * devices.len(),
                env.redfish_sim.evidence_collection_requests().len(),
                "{scenario}: exhausted retries must not start another collection"
            );
        }
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_evidence_collection_waits_for_cancellation(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use carbide_redfish::libredfish::{RedfishAuth, RedfishClientPool};

        struct Case {
            scenario: &'static str,
            initially_cancelling: bool,
            finish_collection: bool,
            operator_outcome: Option<SpdmAttestationState>,
            cancel_error: Option<libredfish::RedfishError>,
        }

        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        let client = env
            .redfish_sim
            .create_client("cancellation-fixture", None, RedfishAuth::Anonymous, None)
            .await?;

        env.redfish_sim.set_evidence_collection_running(false);
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        for Case {
            scenario,
            initially_cancelling,
            finish_collection,
            operator_outcome,
            cancel_error,
        } in [
            Case {
                scenario: "a running task times out and confirmed stop permits retry",
                initially_cancelling: false,
                finish_collection: true,
                operator_outcome: None,
                cancel_error: None,
            },
            Case {
                scenario: "confirmed stop permits retry",
                initially_cancelling: true,
                finish_collection: true,
                operator_outcome: None,
                cancel_error: None,
            },
            Case {
                scenario: "cancellation request failure still observes the cleanup deadline",
                initially_cancelling: true,
                finish_collection: false,
                operator_outcome: None,
                cancel_error: Some(libredfish::RedfishError::GenericError {
                    error: "temporary cancellation failure".to_string(),
                }),
            },
            Case {
                scenario: "operator waiver wins without extending cleanup",
                initially_cancelling: true,
                finish_collection: false,
                operator_outcome: Some(SpdmAttestationState::Waived),
                cancel_error: None,
            },
            Case {
                scenario: "an earlier failure request bounds automatic cleanup",
                initially_cancelling: true,
                finish_collection: false,
                operator_outcome: Some(SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::FailedByOperator,
                    "Failed by operator",
                ))),
                cancel_error: None,
            },
        ] {
            env.redfish_sim.set_evidence_collection_running(true);
            let job_id = uuid::Uuid::try_from(
                env.api
                    .trigger_machine_attestation(Request::new(
                        SpdmMachineAttestationTriggerRequest {
                            machine_id: Some(machine_id.into()),
                            redfish_timeout_secs: u32::MAX,
                            attester_id_regex: None,
                        },
                    ))
                    .await?
                    .into_inner()
                    .job_id
                    .unwrap(),
            )?;
            for _ in 0..3 {
                env.run_spdm_controller_iteration_no_requeue().await;
            }
            let devices =
                db::attestation::spdm::get_attestations_for_job_id(&env.pool, &job_id).await?;
            // Keep tasks Running or model a BMC already stuck in Cancelling.
            for device in &devices {
                let SpdmAttestationState::PollEvidenceCollection { task_id, .. } = &device.state
                else {
                    panic!(
                        "{scenario}: expected evidence collection, got {:?}",
                        device.state
                    );
                };
                if initially_cancelling {
                    assert!(!client.cancel_task(task_id).await?);
                }
            }
            let initial_cancellations = env.redfish_sim.task_cancellation_requests().len();
            let initial_collections = env.redfish_sim.evidence_collection_requests().len();
            let expected_wait_reason = if initially_cancelling {
                "Waiting for BMC evidence collection to stop before retrying"
            } else {
                "Measurement collection is pending 0%"
            };
            env.run_spdm_controller_iteration_no_requeue().await;
            for device in &devices {
                let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                    &env.pool,
                    &machine_id,
                    &device.device_id,
                    &job_id,
                )
                .await?;
                assert!(
                    matches!(
                        snapshot.state,
                        SpdmAttestationState::PollEvidenceCollection { retry_count: 0, .. }
                    ),
                    "{scenario}"
                );
                assert!(
                    matches!(snapshot.state_outcome, Some(PersistentStateHandlerOutcome::Wait { ref reason, .. })
                    if reason == expected_wait_reason),
                    "{scenario}"
                );
                assert!(snapshot.evidence_collection_locked, "{scenario}");
            }
            assert_eq!(
                env.redfish_sim.task_cancellation_requests().len(),
                initial_cancellations,
                "{scenario}: polling before the deadline must not request cancellation"
            );
            assert_eq!(
                env.redfish_sim.evidence_collection_requests().len(),
                initial_collections,
                "{scenario}: polling must not start another collection"
            );

            // Age the persisted polling state instead of sleeping through the grace period.
            let old_time = Utc::now() - chrono::Duration::minutes(2);
            let old_version: ConfigVersion =
                format!("V1-T{}", old_time.timestamp_micros()).parse()?;
            sqlx::query(
                "UPDATE spdm_machine_devices_attestation SET state_version = $2 WHERE job_id = $1",
            )
            .bind(job_id)
            .bind(old_version)
            .execute(&env.pool)
            .await?;
            if let Some(error) = cancel_error {
                env.redfish_sim.set_next_task_cancel_error(error);
            }
            env.run_spdm_controller_iteration_no_requeue().await;
            let cancel_requests = env.redfish_sim.task_cancellation_requests();
            for device in &devices {
                let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                    &env.pool,
                    &machine_id,
                    &device.device_id,
                    &job_id,
                )
                .await?;
                let SpdmAttestationState::PollEvidenceCollection { task_id, .. } = &device.state
                else {
                    unreachable!("the initial polling states were checked above");
                };
                assert!(
                    matches!(
                        snapshot.state,
                        SpdmAttestationState::WaitForTaskCancellation {
                            task_id: ref actual_task_id,
                            retry_count: 0,
                            ..
                        } if actual_task_id == task_id
                    ),
                    "{scenario}"
                );
                assert!(snapshot.evidence_collection_locked, "{scenario}");
                assert_eq!(
                    cancel_requests[initial_cancellations..]
                        .iter()
                        .filter(|cancelled_task_id| *cancelled_task_id == task_id)
                        .count(),
                    1,
                    "{scenario}: cancellation must target each device's own task once"
                );
            }
            assert_eq!(
                cancel_requests.len(),
                initial_cancellations + devices.len(),
                "{scenario}: expired polling requests cancellation before entering the waiting state"
            );
            let cleanup_version: ConfigVersion = sqlx::query_scalar("SELECT state_version FROM spdm_machine_devices_attestation WHERE job_id = $1 AND device_id = $2")
                .bind(job_id).bind(&devices[0].device_id).fetch_one(&env.pool).await?;
            // The waiting state only polls; it must not send another DELETE.
            for _ in 0..2 {
                env.run_spdm_controller_iteration_no_requeue().await;
            }
            assert_eq!(
                env.redfish_sim.task_cancellation_requests().len(),
                initial_cancellations + devices.len(),
                "{scenario}"
            );
            let waiting = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                &env.pool,
                &machine_id,
                &devices[0].device_id,
                &job_id,
            )
            .await?;
            assert_eq!(cleanup_version, waiting.state_version, "{scenario}");
            assert!(
                matches!(waiting.state_outcome, Some(PersistentStateHandlerOutcome::Wait { ref reason, .. })
                    if reason == "Waiting for BMC evidence collection to stop after cancellation"),
                "{scenario}"
            );
            assert_eq!(
                env.redfish_sim.evidence_collection_requests().len(),
                initial_collections,
                "a pending cancellation must not start another collection"
            );

            if finish_collection {
                env.redfish_sim.set_evidence_collection_running(false);
            } else if !matches!(operator_outcome, Some(SpdmAttestationState::Failed(_))) {
                // Cleanup has its own clock, independent of the current state version.
                sqlx::query("UPDATE spdm_machine_devices_attestation
                    SET state = jsonb_set(state, '{WaitForTaskCancellation,cleanup_started_at}', to_jsonb($2::timestamptz))
                    WHERE job_id = $1")
                    .bind(job_id).bind(old_version.timestamp()).execute(&env.pool).await?;
            }
            if let Some(outcome) = &operator_outcome {
                if *outcome == SpdmAttestationState::Waived {
                    env.api
                        .waive_attestation(Request::new(job_id.into()))
                        .await?;
                } else {
                    env.api
                        .fail_attestation(Request::new(job_id.into()))
                        .await?;
                    // Model a request accepted before the in-flight automatic cleanup
                    // iteration committed its newer cleanup start.
                    sqlx::query("UPDATE spdm_machine_devices_attestation SET cancellation_cleanup_started_at = $2, cancelled_at = $2 WHERE job_id = $1")
                        .bind(job_id).bind(old_version.timestamp()).execute(&env.pool).await?;
                }
            }
            // Request timestamps and the automatic cleanup start retain their own times.
            let waiver_requested = operator_outcome == Some(SpdmAttestationState::Waived);
            let failure_requested =
                matches!(operator_outcome, Some(SpdmAttestationState::Failed(_)));
            for device in &devices {
                let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                    &env.pool,
                    &machine_id,
                    &device.device_id,
                    &job_id,
                )
                .await?;
                assert_eq!(
                    snapshot.cancellation_requested_at.is_some(),
                    waiver_requested || failure_requested,
                    "{scenario}"
                );
                assert_eq!(
                    snapshot.cancellation_target,
                    if failure_requested {
                        Some(SpdmCancellationTarget::Fail)
                    } else if waiver_requested {
                        Some(SpdmCancellationTarget::Waive)
                    } else {
                        None
                    },
                    "{scenario}"
                );
                if let Some(requested_at) = snapshot.cancellation_requested_at {
                    if failure_requested {
                        assert_eq!(requested_at, old_version.timestamp(), "{scenario}");
                    } else {
                        assert!(requested_at > old_version.timestamp(), "{scenario}");
                    }
                }
                if operator_outcome.is_some() {
                    let SpdmAttestationState::WaitForTaskCancellation {
                        cleanup_started_at, ..
                    } = snapshot.state
                    else {
                        panic!("{scenario}: expected automatic cleanup");
                    };
                    if failure_requested {
                        assert!(cleanup_started_at > old_version.timestamp(), "{scenario}");
                    } else {
                        assert_eq!(cleanup_started_at, old_version.timestamp(), "{scenario}");
                    }
                }
            }
            env.run_spdm_controller_iteration_no_requeue().await;
            for device in &devices {
                let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                    &env.pool,
                    &machine_id,
                    &device.device_id,
                    &job_id,
                )
                .await?;
                let expected = if let Some(outcome) = &operator_outcome {
                    outcome.clone()
                } else if finish_collection {
                    SpdmAttestationState::TriggerEvidenceCollection {
                        retry_count: 1,
                        redfish_retry_count: 0,
                        last_redfish_failure_tstamp: None,
                    }
                } else {
                    SpdmAttestationState::Failed(SpdmFailure::new(
                        SpdmFailureReason::EvidenceCollectionFailed,
                        "Timed out waiting for BMC evidence collection to stop",
                    ))
                };
                assert_eq!(snapshot.state, expected, "{scenario}");
                assert!(!snapshot.evidence_collection_locked, "{scenario}");
                assert_eq!(
                    snapshot.completed_at.is_some(),
                    snapshot.state.is_terminal(),
                    "{scenario}"
                );
                assert!(
                    snapshot.evidence.is_none(),
                    "cleanup must not read evidence"
                );
            }
            if finish_collection {
                // Finish the retry before the next job uses the same devices; an
                // unfinished job can claim them again on the next controller scan.
                // With requeue disabled, five passes trigger collection, store evidence,
                // verify it, enter `Passed`, and record completion.
                for _ in 0..5 {
                    env.run_spdm_controller_iteration_no_requeue().await;
                }
                for device in &devices {
                    let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                        &env.pool,
                        &machine_id,
                        &device.device_id,
                        &job_id,
                    )
                    .await?;
                    assert_eq!(snapshot.state, SpdmAttestationState::Passed, "{scenario}");
                    assert!(snapshot.completed_at.is_some(), "{scenario}");
                    assert!(!snapshot.evidence_collection_locked, "{scenario}");
                }
            } else if operator_outcome.is_none() {
                // The Failed handler records completion on the following iteration.
                env.run_spdm_controller_iteration_no_requeue().await;
                for device in &devices {
                    let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                        &env.pool,
                        &machine_id,
                        &device.device_id,
                        &job_id,
                    )
                    .await?;
                    assert!(snapshot.completed_at.is_some(), "{scenario}");
                }
            }
        }
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_operator_requests_finish_after_collection_cleanup(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        struct Case {
            scenario: &'static str,
            fail: bool,
            trigger_iterations: usize,
            cancel_error: Option<libredfish::RedfishError>,
            finish_collection: bool,
            claim_without_task: bool,
            task_missing: bool,
        }
        let cases = [
            Case {
                scenario: "waive before collection starts",
                fail: false,
                trigger_iterations: 2,
                cancel_error: None,
                finish_collection: false,
                claim_without_task: false,
                task_missing: false,
            },
            Case {
                scenario: "waive releases the claim when the task is already missing",
                fail: false,
                trigger_iterations: 3,
                cancel_error: None,
                finish_collection: false,
                claim_without_task: false,
                task_missing: true,
            },
            Case {
                scenario: "retry a transient cancellation failure, then wait for the BMC",
                fail: false,
                trigger_iterations: 3,
                cancel_error: Some(libredfish::RedfishError::GenericError {
                    error: "temporary cancellation failure".to_string(),
                }),
                finish_collection: true,
                claim_without_task: false,
                task_missing: false,
            },
            Case {
                scenario: "unsupported cancellation releases the lock only at the deadline",
                fail: false,
                trigger_iterations: 3,
                cancel_error: Some(libredfish::RedfishError::NotSupported(
                    "cancel task".to_string(),
                )),
                finish_collection: false,
                claim_without_task: false,
                task_missing: false,
            },
            Case {
                scenario: "a collection claim without a task ID uses the deadline",
                fail: false,
                trigger_iterations: 2,
                cancel_error: None,
                finish_collection: false,
                claim_without_task: true,
                task_missing: false,
            },
            Case {
                scenario: "fail unfinished work before collection starts",
                fail: true,
                trigger_iterations: 2,
                cancel_error: None,
                finish_collection: false,
                claim_without_task: false,
                task_missing: false,
            },
            Case {
                scenario: "fail releases the claim when the task is already missing",
                fail: true,
                trigger_iterations: 3,
                cancel_error: None,
                finish_collection: false,
                claim_without_task: false,
                task_missing: true,
            },
            Case {
                scenario: "fail retains the lock until the BMC confirms cleanup",
                fail: true,
                trigger_iterations: 3,
                cancel_error: None,
                finish_collection: true,
                claim_without_task: false,
                task_missing: false,
            },
            Case {
                scenario: "fail completes at the cleanup deadline when cancellation is unsupported",
                fail: true,
                trigger_iterations: 3,
                cancel_error: Some(libredfish::RedfishError::NotSupported(
                    "cancel task".to_string(),
                )),
                finish_collection: false,
                claim_without_task: false,
                task_missing: false,
            },
        ];
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        // Invalid and absent jobs retain the API's distinct error contracts.
        for (value, code) in [
            ("invalid".to_string(), tonic::Code::InvalidArgument),
            (uuid::Uuid::new_v4().to_string(), tonic::Code::NotFound),
        ] {
            let error = env
                .api
                .fail_attestation(Request::new(rpc::Uuid { value }))
                .await
                .unwrap_err();
            assert_eq!(error.code(), code);
        }
        // Host setup performs its own attestation before the scenario starts.
        env.redfish_sim.set_evidence_collection_running(false);
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();
        for case in cases {
            let expected_state = if case.fail {
                SpdmAttestationState::Failed(SpdmFailure::new(
                    SpdmFailureReason::FailedByOperator,
                    "Failed by operator",
                ))
            } else {
                SpdmAttestationState::Waived
            };
            let initial_cancel_requests = env.redfish_sim.task_cancellation_requests().len();
            env.redfish_sim.set_evidence_collection_running(true);
            let job_id = uuid::Uuid::try_from(
                env.api
                    .trigger_machine_attestation(Request::new(
                        SpdmMachineAttestationTriggerRequest {
                            machine_id: Some(machine_id.into()),
                            redfish_timeout_secs: u32::MAX,
                            attester_id_regex: None,
                        },
                    ))
                    .await?
                    .into_inner()
                    .job_id
                    .expect("scheduled attestation has a job ID"),
            )?;
            for _ in 0..case.trigger_iterations {
                env.run_spdm_controller_iteration_no_requeue().await;
            }
            if case.task_missing {
                // Exercise both missing-task responses for each operator target before cleanup begins.
                let devices =
                    db::attestation::spdm::get_attestations_for_job_id(&env.pool, &job_id).await?;
                for (device, status_code) in devices.iter().zip(
                    [http::StatusCode::NOT_FOUND, http::StatusCode::GONE]
                        .into_iter()
                        .cycle(),
                ) {
                    let SpdmAttestationState::PollEvidenceCollection { task_id, .. } =
                        &device.state
                    else {
                        panic!("{}: expected evidence collection polling", case.scenario);
                    };
                    env.redfish_sim.set_task_http_error(task_id, status_code);
                }
            }
            let completed_device = if case.trigger_iterations == 2 && !case.claim_without_task {
                // A terminal result in a mixed job must survive either operator request.
                let completed_state = if case.fail {
                    SpdmAttestationState::Passed
                } else {
                    SpdmAttestationState::Failed(SpdmFailure::unknown("verification failed"))
                };
                let device_id: String = sqlx::query_scalar("UPDATE spdm_machine_devices_attestation
                    SET state = $2, completed_at = now()
                    WHERE job_id = $1 AND device_id = (
                        SELECT min(device_id) FROM spdm_machine_devices_attestation WHERE job_id = $1)
                    RETURNING device_id")
                    .bind(job_id).bind(sqlx::types::Json(&completed_state))
                    .fetch_one(&env.pool).await?;
                Some((device_id, completed_state))
            } else {
                None
            };
            let expected_for_device = |device_id: &str| {
                completed_device
                    .as_ref()
                    .filter(|(completed_id, _)| completed_id == device_id)
                    .map_or(&expected_state, |(_, state)| state)
            };
            if case.claim_without_task {
                // Model a claim committed before a collection POST whose result was lost.
                sqlx::query("UPDATE spdm_machine_devices_attestation SET evidence_collection_locked = TRUE WHERE job_id = $1")
                    .bind(job_id).execute(&env.pool).await?;
            }
            let transient_failure = matches!(
                case.cancel_error,
                Some(libredfish::RedfishError::GenericError { .. })
            );
            if let Some(error) = case.cancel_error {
                env.redfish_sim.set_next_task_cancel_error(error);
            }
            if case.fail {
                if case.trigger_iterations == 2 {
                    // A later failure request replaces the pending waiver.
                    env.api
                        .waive_attestation(Request::new(job_id.into()))
                        .await?;
                }
                env.api
                    .fail_attestation(Request::new(job_id.into()))
                    .await?;
            } else {
                env.api
                    .waive_attestation(Request::new(job_id.into()))
                    .await?;
            }
            if case.trigger_iterations == 3 {
                // Include time spent waiting for the controller in the cleanup timeout.
                sqlx::query(
                    "UPDATE spdm_machine_devices_attestation
                    SET cancelled_at = cancelled_at - INTERVAL '1 second',
                        cancellation_cleanup_started_at = cancellation_cleanup_started_at - INTERVAL '1 second'
                    WHERE job_id = $1",
                )
                .bind(job_id)
                .execute(&env.pool)
                .await?;
            }
            env.run_spdm_controller_iteration_no_requeue().await;

            let devices =
                db::attestation::spdm::get_attestations_for_job_id(&env.pool, &job_id).await?;
            assert_eq!(devices.len(), 3, "{}", case.scenario);
            let cancelling = case.trigger_iterations == 3 && !case.task_missing;
            let waiting = cancelling || case.claim_without_task;
            let expected_task_ids = devices
                .iter()
                .filter_map(|device| {
                    if let SpdmAttestationState::WaitForTaskCancellation { task_id, .. }
                    | SpdmAttestationState::PollEvidenceCollection { task_id, .. } =
                        &device.state
                    {
                        Some(task_id.clone())
                    } else {
                        None
                    }
                })
                .collect::<std::collections::HashSet<_>>();
            let requests =
                env.redfish_sim.task_cancellation_requests()[initial_cancel_requests..].to_vec();
            assert_eq!(
                requests.len(),
                if cancelling { 3 } else { 0 },
                "{}",
                case.scenario
            );
            if cancelling {
                // Distinct task IDs prove cancellation targets each component's own task.
                assert_eq!(expected_task_ids.len(), 3, "{}", case.scenario);
                assert_eq!(
                    requests
                        .iter()
                        .cloned()
                        .collect::<std::collections::HashSet<_>>(),
                    expected_task_ids
                );
            }
            for device in &devices {
                let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                    &env.pool,
                    &machine_id,
                    &device.device_id,
                    &job_id,
                )
                .await?;
                assert_eq!(
                    snapshot.evidence_collection_locked, waiting,
                    "{}",
                    case.scenario
                );
                assert_eq!(
                    snapshot.completed_at.is_none(),
                    waiting,
                    "{}",
                    case.scenario
                );
            }
            if !waiting {
                assert!(
                    devices
                        .iter()
                        .all(|device| &device.state == expected_for_device(&device.device_id))
                );
                let response = env
                    .api
                    .get_attestation(Request::new(job_id.into()))
                    .await?
                    .into_inner();
                for device in response.attestations_details {
                    assert_eq!(
                        device.state,
                        format!("{:?}", expected_for_device(&device.device_id))
                    );
                }
                if !case.fail {
                    // Terminal overrides need no controller pass and preserve the attestation history.
                    let snapshot_query = "SELECT jsonb_agg(to_jsonb(a) - 'cancelled_at' - 'cancellation_target' ORDER BY device_id)
                        FROM spdm_machine_devices_attestation a WHERE job_id = $1";
                    let before: serde_json::Value = sqlx::query_scalar(snapshot_query)
                        .bind(job_id)
                        .fetch_one(&env.pool)
                        .await?;
                    env.api
                        .fail_attestation(Request::new(job_id.into()))
                        .await?;
                    assert_eq!(
                        db::attestation::spdm::get_attestation_job_status(&env.pool, &job_id)
                            .await?,
                        model::attestation::spdm::SpdmAttestationStatus::Failed
                    );
                    env.api
                        .waive_attestation(Request::new(job_id.into()))
                        .await?;
                    assert_eq!(
                        db::attestation::spdm::get_attestation_job_status(&env.pool, &job_id)
                            .await?,
                        model::attestation::spdm::SpdmAttestationStatus::Waived
                    );
                    let after: serde_json::Value = sqlx::query_scalar(snapshot_query)
                        .bind(job_id)
                        .fetch_one(&env.pool)
                        .await?;
                    assert_eq!(before, after);
                }
                continue;
            }

            // Retry only the injected failure; accepted and unsupported requests must
            // remain persisted across subsequent controller iterations.
            for _ in 0..2 {
                env.run_spdm_controller_iteration_no_requeue().await;
            }
            assert_eq!(
                env.redfish_sim.task_cancellation_requests().len(),
                initial_cancel_requests + requests.len() + usize::from(transient_failure),
                "{}",
                case.scenario
            );
            for device in &devices {
                let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                    &env.pool,
                    &machine_id,
                    &device.device_id,
                    &job_id,
                )
                .await?;
                assert!(snapshot.evidence_collection_locked, "{}", case.scenario);
                if cancelling {
                    let SpdmAttestationState::WaitForTaskCancellation {
                        cleanup_started_at, ..
                    } = snapshot.state
                    else {
                        panic!("{}: expected cancellation cleanup", case.scenario);
                    };
                    assert_eq!(
                        Some(cleanup_started_at),
                        snapshot.cancellation_cleanup_started_at,
                        "{}",
                        case.scenario
                    );
                }
            }

            if case.finish_collection {
                env.redfish_sim.set_evidence_collection_running(false);
            } else {
                // Advance the persisted deadline without a real two-minute sleep.
                sqlx::query("UPDATE spdm_machine_devices_attestation
                    SET cancelled_at = CASE WHEN cancelled_at IS NOT NULL THEN NOW() - INTERVAL '2 minutes' END,
                        cancellation_cleanup_started_at = CASE WHEN cancellation_cleanup_started_at IS NOT NULL THEN NOW() - INTERVAL '2 minutes' END,
                        state = CASE WHEN state ? 'WaitForTaskCancellation'
                            THEN jsonb_set(state, '{WaitForTaskCancellation,cleanup_started_at}', to_jsonb(NOW() - INTERVAL '2 minutes'))
                            ELSE state END
                    WHERE job_id = $1")
                    .bind(job_id).execute(&env.pool).await?;
            }
            let request_time_query = "SELECT cancelled_at
                FROM spdm_machine_devices_attestation WHERE job_id = $1 LIMIT 1";
            let requested_at: chrono::DateTime<Utc> = sqlx::query_scalar(request_time_query)
                .bind(job_id)
                .fetch_one(&env.pool)
                .await?;
            // Repeated user requests must not postpone the original deadline.
            if case.fail {
                env.api
                    .fail_attestation(Request::new(job_id.into()))
                    .await?;
            } else {
                env.api
                    .waive_attestation(Request::new(job_id.into()))
                    .await?;
            }
            let repeated_requested_at: chrono::DateTime<Utc> =
                sqlx::query_scalar(request_time_query)
                    .bind(job_id)
                    .fetch_one(&env.pool)
                    .await?;
            assert!(repeated_requested_at > requested_at, "{}", case.scenario);
            env.run_spdm_controller_iteration_no_requeue().await;
            for device in &devices {
                let snapshot = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                    &env.pool,
                    &machine_id,
                    &device.device_id,
                    &job_id,
                )
                .await?;
                assert_eq!(snapshot.state, expected_state, "{}", case.scenario);
                assert!(!snapshot.evidence_collection_locked, "{}", case.scenario);
                assert!(snapshot.completed_at.is_some(), "{}", case.scenario);
                assert!(
                    snapshot.evidence.is_none(),
                    "resolved jobs must not read evidence"
                );
            }
        }
        Ok(())
    }

    /// What a host's allocation gate makes of the attestation source. Each
    /// alert is stored on the machine it describes, and a DPU is a machine of
    /// its own, so a DPU's failure only reaches allocation through the host's
    /// aggregate. A coverage alert travels the same way and must not block,
    /// since a machine nobody can attest is not a machine that failed.
    #[crate::sqlx_test]
    async fn attestation_alerts_reach_the_hosts_allocation_gate(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        /// The host's attestation alerts, named by ID and target, and whether
        /// the host can still be allocated.
        async fn host_state(
            env: &TestEnv,
            host_id: &carbide_uuid::machine::HostMachineId,
        ) -> Result<(Vec<String>, bool), eyre::Error> {
            let snapshot = db::managed_host::load_snapshot(
                &mut *env.pool.acquire().await?,
                host_id,
                LoadSnapshotOptions::default().with_host_health(env.config.host_health),
            )
            .await?
            .expect("the managed host exists");
            let mut alerts: Vec<String> = snapshot
                .aggregate_health
                .alerts
                .iter()
                .filter(|alert| alert.id.as_str().starts_with("Attestation"))
                .chain(
                    snapshot
                        .aggregate_health
                        .alerts
                        .iter()
                        .filter(|alert| alert.id.as_str() == "SpdmAttestationFailed"),
                )
                .map(|alert| format!("{}:{:?}", alert.id.as_str(), alert.target))
                .collect();
            alerts.sort();
            Ok((alerts, snapshot.is_usable_as_instance(false).is_ok()))
        }

        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        env.redfish_sim.set_evidence_collection_running(false);
        let host = create_managed_host(&env).await;
        let dpu_id: MachineId = **host.dpu_ids.first().expect("the fixture host has a DPU");

        assert_eq!(
            host_state(&env, &host.id).await?,
            (Vec::new(), true),
            "a host whose attestation passed carries no alert and can be allocated"
        );

        // The DPU is attested against its own class, so give that class a
        // profile selecting the attester whose result is written below.
        let mut txn = env.pool.txn_begin().await?;
        let dpu_class = "nvidia_bluefield-3";
        let profile = db::attestation_profile::create(
            &mut txn,
            dpu_class,
            &AttestationPolicyDocument::new(AttesterSelection {
                mode: AttesterSelectionMode::Allowlist,
                component_ids: vec![ComponentIdMatch::Prefix("DPU_IRoT".to_string())],
            }),
            "test",
        )
        .await?;
        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO spdm_machine_devices_attestation \
             (machine_id, device_id, nonce, state, job_id, started_at, completed_at) \
             VALUES ($1, 'DPU_IRoT_0', gen_random_uuid(), $2, $3, now(), now())",
        )
        .bind(dpu_id)
        .bind(sqlx::types::Json(SpdmAttestationState::Failed(
            SpdmFailure::unknown("verification failed"),
        )))
        .bind(job_id)
        .execute(&mut *txn)
        .await?;
        db::machine::set_attestation_scheduling(
            &mut txn,
            &dpu_id,
            &model::attestation_scheduling::AttestationScheduling {
                decision: model::attestation_scheduling::SchedulingDecision {
                    outcome: SchedulingOutcome::Scheduled,
                    hardware_class: Some(dpu_class.to_string()),
                    used_any_fallback: false,
                    profile_version: Some(profile.version.to_string()),
                },
                unsatisfied: None,
                attester_override: None,
                job_id: Some(job_id),
            },
        )
        .await?;
        let report = db::attestation::health::build_health_report(&mut txn, &dpu_id).await?;
        db::machine::update_attestation_health_report(&mut txn, &dpu_id, &report).await?;
        txn.commit().await?;

        assert_eq!(
            host_state(&env, &host.id).await?,
            (
                vec!["SpdmAttestationFailed:Some(\"DPU_IRoT_0\")".to_string()],
                false
            ),
            "a failed DPU attester has to reach the host's gate and close it"
        );

        // Leave the DPU nothing to report, then give the host a profile asking
        // for an attester its BMC does not offer, which is a coverage gap
        // rather than a failure.
        let mut txn = env.pool.txn_begin().await?;
        sqlx::query("DELETE FROM spdm_machine_devices_attestation WHERE machine_id = $1")
            .bind(dpu_id)
            .execute(&mut *txn)
            .await?;
        let report = db::attestation::health::build_health_report(&mut txn, &dpu_id).await?;
        db::machine::update_attestation_health_report(&mut txn, &dpu_id, &report).await?;
        sqlx::query("DELETE FROM attestation_profiles WHERE hardware_class = $1")
            .bind(MOCK_HOST_HARDWARE_CLASS)
            .execute(&mut *txn)
            .await?;
        let mut selection = gpu_allowlist();
        selection
            .component_ids
            .push(ComponentIdMatch::Exact("NOT_PRESENT".to_string()));
        db::attestation_profile::create(
            &mut txn,
            MOCK_HOST_HARDWARE_CLASS,
            &AttestationPolicyDocument::new(selection),
            "test",
        )
        .await?;
        txn.commit().await?;

        env.api
            .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                machine_id: Some(host.id.into()),
                redfish_timeout_secs: u32::MAX,
                attester_id_regex: None,
            }))
            .await?;

        assert_eq!(
            host_state(&env, &host.id).await?,
            (
                vec![format!(
                    "AttestationPolicyUnsatisfied:Some({MOCK_HOST_HARDWARE_CLASS:?})"
                )],
                true
            ),
            "a coverage alert has to be reported without closing the gate"
        );
        Ok(())
    }

    /// An override on a device that already finished leaves the SPDM
    /// controller no transition to make, so only the handler itself can
    /// republish. For a machine NICo never attests on its own, nothing else
    /// would, and the overridden result would keep being reported.
    #[crate::sqlx_test]
    async fn an_operator_override_on_a_finished_job_republishes_its_alerts(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        struct Case {
            scenario: &'static str,
            settled: fn() -> SpdmAttestationState,
            fail: bool,
            failed_before: bool,
            failed_after: bool,
        }
        let cases = [
            Case {
                scenario: "a waiver drops the alerts of a job that already failed",
                settled: || {
                    SpdmAttestationState::Failed(SpdmFailure::unknown("verification failed"))
                },
                fail: false,
                failed_before: true,
                failed_after: false,
            },
            Case {
                scenario: "an operator failure raises alerts for a job that already passed",
                settled: || SpdmAttestationState::Passed,
                fail: true,
                failed_before: false,
                failed_after: true,
            },
        ];

        /// The failed attesters the machine is reporting, and the rest of its
        /// list, so an override that disturbed anything else would show.
        async fn alerts(
            pool: &sqlx::PgPool,
            machine_id: &MachineId,
        ) -> Result<(Vec<String>, Vec<String>), eyre::Error> {
            let published: Option<sqlx::types::Json<health_report::HealthReport>> =
                sqlx::query_scalar(
                    "SELECT health_reports->'merges'->'attestation' FROM machines WHERE id = $1",
                )
                .bind(machine_id)
                .fetch_one(pool)
                .await?;
            let (mut failed, mut other) = (Vec::new(), Vec::new());
            for alert in published.map_or_else(Vec::new, |json| json.0.alerts) {
                if alert.id.as_str() == "SpdmAttestationFailed" {
                    failed.push(alert.target.unwrap_or_default());
                } else {
                    other.push(format!("{}:{:?}", alert.id.as_str(), alert.target));
                }
            }
            failed.sort();
            other.sort();
            Ok((failed, other))
        }

        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        // Host setup performs its own attestation before the scenario starts.
        env.redfish_sim.set_evidence_collection_running(false);
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        for case in cases {
            let job_id = uuid::Uuid::try_from(
                env.api
                    .trigger_machine_attestation(Request::new(
                        SpdmMachineAttestationTriggerRequest {
                            machine_id: Some(machine_id.into()),
                            redfish_timeout_secs: u32::MAX,
                            attester_id_regex: None,
                        },
                    ))
                    .await?
                    .into_inner()
                    .job_id
                    .expect("scheduled attestation has a job ID"),
            )?;

            // Settle the job without running the controller, then publish that
            // result, so the override is the only thing that can move the
            // alerts from here on.
            let mut attesters: Vec<String> = sqlx::query_scalar(
                "UPDATE spdm_machine_devices_attestation
                 SET state = $2, completed_at = now() WHERE job_id = $1
                 RETURNING device_id",
            )
            .bind(job_id)
            .bind(sqlx::types::Json((case.settled)()))
            .fetch_all(&env.pool)
            .await?;
            assert!(!attesters.is_empty(), "{}", case.scenario);
            attesters.sort();

            let mut txn = env.db_txn().await;
            let report =
                db::attestation::health::build_health_report(&mut txn, &machine_id).await?;
            db::machine::update_attestation_health_report(&mut txn, &machine_id, &report).await?;
            txn.commit().await?;

            let (failed_before, other_before) = alerts(&env.pool, &machine_id).await?;
            assert_eq!(
                failed_before,
                if case.failed_before {
                    attesters.clone()
                } else {
                    Vec::new()
                },
                "{}: the result the operator is about to override",
                case.scenario
            );

            if case.fail {
                env.api
                    .fail_attestation(Request::new(job_id.into()))
                    .await?;
            } else {
                env.api
                    .waive_attestation(Request::new(job_id.into()))
                    .await?;
            }

            let (failed_after, other_after) = alerts(&env.pool, &machine_id).await?;
            assert_eq!(
                failed_after,
                if case.failed_after {
                    attesters
                } else {
                    Vec::new()
                },
                "{}: the override has to reach the alerts without a transition",
                case.scenario
            );
            assert_eq!(
                other_before, other_after,
                "{}: an override moves only the alerts for its own results",
                case.scenario
            );
        }
        Ok(())
    }

    /// A pattern that matched nothing must not become the machine's policy.
    /// Recording it would narrow the reported selection to nothing, dropping
    /// every failure alert and reopening the allocation gate on a machine that
    /// failed, for no better reason than a mistyped pattern.
    #[crate::sqlx_test]
    async fn an_override_that_matched_nothing_leaves_a_failure_alert_alone(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        env.redfish_sim.set_evidence_collection_running(false);
        let managed = create_managed_host(&env).await;
        let host_id = managed.host().id;
        let (machine_id, _dpu_id) = managed.into();

        // Fail every attester of a profile-driven job and publish that, so the
        // machine goes into the override carrying failures and a closed gate.
        let job_id = uuid::Uuid::try_from(
            env.api
                .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id.into()),
                    redfish_timeout_secs: u32::MAX,
                    attester_id_regex: None,
                }))
                .await?
                .into_inner()
                .job_id
                .expect("scheduled attestation has a job ID"),
        )?;
        sqlx::query(
            "UPDATE spdm_machine_devices_attestation
             SET state = $2, completed_at = now() WHERE job_id = $1",
        )
        .bind(job_id)
        .bind(sqlx::types::Json(SpdmAttestationState::Failed(
            SpdmFailure::unknown("verification failed"),
        )))
        .execute(&env.pool)
        .await?;
        let mut txn = env.db_txn().await;
        let report = db::attestation::health::build_health_report(&mut txn, &machine_id).await?;
        db::machine::update_attestation_health_report(&mut txn, &machine_id, &report).await?;
        txn.commit().await?;

        let failures = |alerts: Option<Vec<(String, Option<String>)>>| {
            alerts
                .unwrap_or_default()
                .into_iter()
                .filter(|(id, _)| id == "SpdmAttestationFailed")
                .collect::<Vec<_>>()
        };
        let failures_before = failures(attestation_alerts(&env.pool, &machine_id).await?);
        assert!(
            !failures_before.is_empty(),
            "the machine has to be reporting a failure before the override runs"
        );
        let recorded_before =
            db::machine::get_attestation_scheduling(&env.pool, &machine_id).await?;

        env.api
            .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                machine_id: Some(machine_id.into()),
                redfish_timeout_secs: u32::MAX,
                attester_id_regex: Some("^NOT_PRESENT$".to_string()),
            }))
            .await?;

        assert_eq!(
            (
                failures(attestation_alerts(&env.pool, &machine_id).await?),
                db::machine::get_attestation_scheduling(&env.pool, &machine_id).await?
            ),
            (failures_before, recorded_before),
            "a pattern that matched nothing must disturb neither the reported \
             failures nor the decision they are reported against"
        );
        let snapshot = db::managed_host::load_snapshot(
            &mut *env.pool.acquire().await?,
            &host_id,
            LoadSnapshotOptions::default().with_host_health(env.config.host_health),
        )
        .await?
        .expect("the managed host exists");
        assert!(
            snapshot.is_usable_as_instance(false).is_err(),
            "the failure has to keep blocking allocation"
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn overrides_and_standing_waiver_are_refused_when_spdm_is_disabled_for_the_site(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env(pool).await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        let job_id = uuid::Uuid::new_v4();
        let waive = env
            .api
            .waive_attestation(Request::new(job_id.into()))
            .await
            .expect_err("waive must be refused while SPDM is disabled");
        assert_eq!(tonic::Code::Unavailable, waive.code());
        let fail = env
            .api
            .fail_attestation(Request::new(job_id.into()))
            .await
            .expect_err("fail must be refused while SPDM is disabled");
        assert_eq!(tonic::Code::Unavailable, fail.code());

        let set = env
            .api
            .set_attestation_standing_waiver(Request::new(SetAttestationStandingWaiverRequest {
                machine_id: Some(machine_id.into()),
                reason: "known issue".to_string(),
            }))
            .await
            .expect_err("set must be refused while SPDM is disabled");
        assert_eq!(tonic::Code::Unavailable, set.code());
        let clear = env
            .api
            .clear_attestation_standing_waiver(Request::new(machine_id.into()))
            .await
            .expect_err("clear must be refused while SPDM is disabled");
        assert_eq!(tonic::Code::Unavailable, clear.code());
        assert_eq!(
            None,
            db::machine::get_attestation_standing_waiver(&env.pool, &machine_id).await?
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn standing_waiver_rpcs_republish_failure_alerts(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        env.redfish_sim.set_evidence_collection_running(false);
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        let job_id = uuid::Uuid::try_from(
            env.api
                .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id.into()),
                    redfish_timeout_secs: u32::MAX,
                    attester_id_regex: None,
                }))
                .await?
                .into_inner()
                .job_id
                .expect("scheduled attestation has a job ID"),
        )?;
        sqlx::query(
            "UPDATE spdm_machine_devices_attestation
             SET state = $2, completed_at = now() WHERE job_id = $1",
        )
        .bind(job_id)
        .bind(sqlx::types::Json(SpdmAttestationState::Failed(
            SpdmFailure::unknown("verification failed"),
        )))
        .execute(&env.pool)
        .await?;
        let mut txn = env.db_txn().await;
        let report = db::attestation::health::build_health_report(&mut txn, &machine_id).await?;
        db::machine::update_attestation_health_report(&mut txn, &machine_id, &report).await?;
        txn.commit().await?;

        /// The published failure alerts as `(waived, prevents allocations)`.
        async fn failures(
            pool: &sqlx::PgPool,
            machine_id: &MachineId,
        ) -> Result<Vec<(bool, bool)>, eyre::Error> {
            let published: Option<sqlx::types::Json<health_report::HealthReport>> =
                sqlx::query_scalar(
                    "SELECT health_reports->'merges'->'attestation' FROM machines WHERE id = $1",
                )
                .bind(machine_id)
                .fetch_one(pool)
                .await?;
            Ok(published
                .map_or_else(Vec::new, |json| json.0.alerts)
                .into_iter()
                .filter(|alert| alert.id.as_str() == "SpdmAttestationFailed")
                .map(|alert| {
                    (
                        alert.message.contains(". Waived by "),
                        alert.classifications.contains(
                            &health_report::HealthAlertClassification::prevent_allocations(),
                        ),
                    )
                })
                .collect())
        }
        let before = failures(&env.pool, &machine_id).await?;
        assert!(!before.is_empty());
        assert!(before.iter().all(|failure| *failure == (false, true)));

        let empty_reason = env
            .api
            .set_attestation_standing_waiver(Request::new(SetAttestationStandingWaiverRequest {
                machine_id: Some(machine_id.into()),
                reason: " ".to_string(),
            }))
            .await
            .expect_err("an empty reason must be rejected");
        assert_eq!(tonic::Code::InvalidArgument, empty_reason.code());

        let waiver = env
            .api
            .set_attestation_standing_waiver(Request::new(SetAttestationStandingWaiverRequest {
                machine_id: Some(machine_id.into()),
                reason: "known issue".to_string(),
            }))
            .await?
            .into_inner();
        assert_eq!(
            waiver.set_by,
            crate::handlers::attestation_profile::updated_by(None)
        );
        assert_eq!(waiver.reason, "known issue");
        assert_eq!(
            failures(&env.pool, &machine_id).await?,
            vec![(true, false); before.len()],
            "set has to republish the alerts without a transition"
        );

        env.api
            .clear_attestation_standing_waiver(Request::new(machine_id.into()))
            .await?;
        assert_eq!(
            failures(&env.pool, &machine_id).await?,
            before,
            "clear has to restore the alerts"
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn each_change_records_the_next_attestation_message(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        env.redfish_sim.set_evidence_collection_running(false);
        let (machine_id, dpu_id) = create_managed_host(&env).await.into();

        async fn last_message(
            pool: &sqlx::PgPool,
            machine_id: &MachineId,
        ) -> Result<Option<AttestationMessage>, eyre::Error> {
            let message: Option<sqlx::types::Json<AttestationMessage>> = sqlx::query_scalar(
                "SELECT message FROM attestation_last_messages WHERE machine_id = $1 \
                 ORDER BY machine_created_at DESC LIMIT 1",
            )
            .bind(machine_id)
            .fetch_optional(pool)
            .await?;
            Ok(message.map(|message| message.0))
        }
        let mut revision = last_message(&env.pool, &machine_id)
            .await?
            .map_or(0, |message| message.revision);
        let mut expect_next = async |what_changed: WhatChanged| -> Result<(), eyre::Error> {
            let message = last_message(&env.pool, &machine_id)
                .await?
                .expect("a message was recorded");
            revision += 1;
            assert_eq!(
                (message.revision, &message.what_changed),
                (revision, &what_changed)
            );
            Ok(())
        };

        let job_id = uuid::Uuid::try_from(
            env.api
                .trigger_machine_attestation(Request::new(SpdmMachineAttestationTriggerRequest {
                    machine_id: Some(machine_id.into()),
                    redfish_timeout_secs: u32::MAX,
                    attester_id_regex: None,
                }))
                .await?
                .into_inner()
                .job_id
                .expect("scheduled attestation has a job ID"),
        )?;
        expect_next(WhatChanged::JobStarted { job_id }).await?;

        for _ in 0..10 {
            env.run_spdm_controller_iteration().await;
        }
        expect_next(WhatChanged::JobFinished { job_id }).await?;

        env.api
            .set_attestation_standing_waiver(Request::new(SetAttestationStandingWaiverRequest {
                machine_id: Some(machine_id.into()),
                reason: "known issue".to_string(),
            }))
            .await?;
        expect_next(WhatChanged::StandingWaiverSet).await?;

        env.api
            .clear_attestation_standing_waiver(Request::new(machine_id.into()))
            .await?;
        expect_next(WhatChanged::StandingWaiverCleared).await?;

        env.api
            .waive_attestation(Request::new(job_id.into()))
            .await?;
        expect_next(WhatChanged::JobWaived { job_id }).await?;

        env.api
            .admin_force_delete_machine(Request::new(rpc::forge::AdminForceDeleteMachineRequest {
                host_query: machine_id.to_string(),
                ..Default::default()
            }))
            .await?;
        expect_next(WhatChanged::MachineRemoved).await?;
        assert_eq!(
            last_message(&env.pool, &dpu_id)
                .await?
                .map(|message| message.what_changed),
            Some(WhatChanged::MachineRemoved),
            "the host's DPU is removed with it"
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn clearing_an_absent_standing_waiver_records_no_message(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        let last_message = async || -> Result<Option<serde_json::Value>, eyre::Error> {
            Ok(sqlx::query_scalar(
                "SELECT message FROM attestation_last_messages WHERE machine_id = $1",
            )
            .bind(machine_id)
            .fetch_optional(&env.pool)
            .await?)
        };
        let before = last_message().await?;

        env.api
            .clear_attestation_standing_waiver(Request::new(machine_id.into()))
            .await?;
        assert_eq!(last_message().await?, before);
        Ok(())
    }

    #[crate::sqlx_test]
    async fn machine_attestation_state_returns_the_last_message(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use carbide_uuid::machine::{MachineIdSource, MachineType};

        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        let (machine_id, _) = create_managed_host(&env).await.into();
        env.api
            .set_attestation_standing_waiver(Request::new(SetAttestationStandingWaiverRequest {
                machine_id: Some(machine_id.into()),
                reason: "known issue".to_string(),
            }))
            .await?;
        let stored = env
            .api
            .get_machine_attestation_state(Request::new(machine_id.into()))
            .await?
            .into_inner();
        assert_eq!(
            (
                stored.what_changed.as_ref().map(|c| c.kind()),
                stored.standing_waiver.as_ref().map(|w| w.reason.as_str())
            ),
            (
                Some(AttestationChangeKind::StandingWaiverSet),
                Some("known issue")
            )
        );

        sqlx::query("DELETE FROM attestation_last_messages WHERE machine_id = $1")
            .bind(machine_id)
            .execute(&env.pool)
            .await?;
        let built = env
            .api
            .get_machine_attestation_state(Request::new(machine_id.into()))
            .await?
            .into_inner();
        assert_eq!(
            built,
            rpc::forge::MachineAttestationState {
                revision: 0,
                updated_at: None,
                what_changed: None,
                ..stored
            },
            "with no message, the state is built as the message would carry it"
        );

        let missing = MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [0xf1; 32],
            MachineType::Host,
        );
        let error = env
            .api
            .get_machine_attestation_state(Request::new(missing))
            .await
            .expect_err("an unknown machine has no state");
        assert_eq!(error.code(), tonic::Code::NotFound);
        Ok(())
    }

    /// Drives a new host through a failing host-init attestation with a standing
    /// waiver set before or after the failure, then checks that the host moves
    /// on without another attestation.
    async fn failed_attestation_under_standing_waiver(
        pool: sqlx::PgPool,
        waive_before_failure: bool,
    ) -> Result<(), eyre::Error> {
        let mut overrides = TestEnvOverrides::with_config(spdm_enabled_config());
        overrides.nras_appraisal_status = Some(Arc::new(std::sync::Mutex::new(
            nras::EarStatus::Contraindicated,
        )));
        let env = create_test_env_with_overrides(pool, overrides).await;
        let host_config = ManagedHostConfig::default();
        let dpu_id = create_dpu_machine(&env, &host_config).await;
        let interface_id = host_discover_dhcp(&env, &host_config, &dpu_id).await;
        let host_id = host_discover_machine(&env, &host_config, interface_id).await;
        let set_waiver = async || {
            env.api
                .set_attestation_standing_waiver(Request::new(
                    SetAttestationStandingWaiverRequest {
                        machine_id: Some(host_id.into()),
                        reason: "known issue".to_string(),
                    },
                ))
                .await
        };

        if waive_before_failure {
            set_waiver().await?;
        }
        env.run_machine_state_controller_iteration_until_state_condition(&host_id, 10, |machine| {
            matches!(
                machine.current_state(),
                ManagedHostState::HostInit {
                    machine_state: MachineState::SpdmMeasuring {
                        spdm_measuring_state: SpdmMeasuringState::PollResult(_),
                    },
                }
            )
        })
        .await;
        for _ in 0..10 {
            env.run_spdm_controller_iteration_no_requeue().await;
        }
        assert_eq!(
            db::attestation::spdm::list_single_machine_attestation_status(
                &env.pool, &host_id, None
            )
            .await?,
            model::attestation::spdm::SpdmAttestationStatus::Failed
        );

        if !waive_before_failure {
            env.run_machine_state_controller_iteration_until_state_condition(
                &host_id,
                5,
                |machine| {
                    matches!(
                        machine.current_state(),
                        ManagedHostState::Failed {
                            details: FailureDetails {
                                cause: FailureCause::SpdmAttestationFailed { .. },
                                ..
                            },
                            ..
                        }
                    )
                },
            )
            .await;
            set_waiver().await?;
        }

        // Without requeue, each iteration makes one transition, so a pass
        // through `Failed` is seen.
        env.run_machine_state_controller_iteration_until_state_condition_with_requeue(
            &host_id,
            10,
            false,
            |machine| {
                assert!(
                    !waive_before_failure
                        || !matches!(machine.current_state(), ManagedHostState::Failed { .. }),
                    "a waived failure in the poll state must not stop the host in Failed"
                );
                matches!(
                    machine.current_state(),
                    ManagedHostState::HostInit {
                        machine_state: MachineState::WaitingForDiscovery,
                    }
                )
            },
        )
        .await;
        assert!(
            list_machines_under_attestation(&env).await?.is_empty(),
            "a waived failure must not start another attestation"
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn a_standing_waiver_lets_the_poll_state_continue_past_a_failure(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        failed_attestation_under_standing_waiver(pool, true).await
    }

    #[crate::sqlx_test]
    async fn a_standing_waiver_lets_a_failed_host_recover(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        failed_attestation_under_standing_waiver(pool, false).await
    }

    #[crate::sqlx_test]
    async fn attestation_jobs_rpc_paginates_and_validates(pool: sqlx::PgPool) -> eyre::Result<()> {
        use base64::Engine;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use carbide_test_support::Outcome::FailsWith;
        use carbide_test_support::{Case, check_cases_async};
        use carbide_uuid::machine::{MachineIdSource, MachineType};

        let mut config = get_config();
        config.max_find_by_ids = 2;
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(config)),
                ..TestEnvOverrides::no_network_segments()
            },
        )
        .await;
        let mut machines = [0x81, 0x82].map(|seed| {
            MachineId::new(
                MachineIdSource::ProductBoardChassisSerial,
                [seed; 32],
                MachineType::Host,
            )
        });
        machines.sort();
        for machine_id in machines {
            sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
                .bind(machine_id)
                .execute(&env.pool)
                .await?;
        }
        let jobs = [10, 20, 30, 40, 50].map(uuid::Uuid::from_u128);
        // Insert out of order and interleave other statuses. Each matching job has
        // two machines, so pagination must follow complete job aggregation.
        for id in [50, 45, 40, 30, 25, 20, 10, 5] {
            for (index, machine_id) in machines.iter().enumerate() {
                let state = if index == 1 {
                    SpdmAttestationState::Passed
                } else if id % 10 == 0 {
                    SpdmAttestationState::FetchMetadata
                } else {
                    SpdmAttestationState::Failed(SpdmFailure::unknown("verification failed"))
                };
                sqlx::query(
                    "INSERT INTO spdm_machine_devices_attestation
                     (machine_id, device_id, nonce, state, job_id, started_at)
                     VALUES ($1, 'GPU_0', gen_random_uuid(), $2, $3, now())",
                )
                .bind(machine_id)
                .bind(sqlx::types::Json(state))
                .bind(uuid::Uuid::from_u128(id))
                .execute(&env.pool)
                .await?;
            }
        }

        let mut listed_jobs = Vec::new();
        let mut page_token = String::new();
        let mut first_token = String::new();
        // Zero defaults to the cap, oversized requests are capped, and the final
        // continuation changes page size. The last full page needs no token.
        for (page_size, expected_len) in [(0, 2), (u32::MAX, 2), (1, 1)] {
            let response = env
                .api
                .list_attestation(Request::new(SpdmListAttestationRequest {
                    page_size,
                    page_token,
                    ..Default::default()
                }))
                .await?
                .into_inner();
            assert_eq!(response.statuses.len(), expected_len);
            if first_token.is_empty() {
                first_token.clone_from(&response.next_page_token);
            }
            for status in response.statuses {
                listed_jobs.push(uuid::Uuid::try_from(status.job_id.unwrap())?);
                assert_eq!(status.machine_ids, machines);
                assert_eq!(
                    status.attestation_status,
                    i32::from(SpdmAttestationStatus::SpdmAttInProgress)
                );
            }
            page_token = response.next_page_token;
            assert_eq!(page_token.is_empty(), listed_jobs.len() == jobs.len());
        }
        assert_eq!(listed_jobs, jobs);

        let empty = env
            .api
            .list_attestation(Request::new(SpdmListAttestationRequest {
                selector: SpdmListAttestationRequestSelector::SpdmListWaived.into(),
                ..Default::default()
            }))
            .await?
            .into_inner();
        assert!(empty.statuses.is_empty());
        assert!(empty.next_page_token.is_empty());

        let invalid_requests = [
            (
                "unknown selector",
                SpdmListAttestationRequest {
                    selector: -1,
                    ..Default::default()
                },
            ),
            (
                "malformed base64",
                SpdmListAttestationRequest {
                    page_token: "!".into(),
                    ..Default::default()
                },
            ),
            (
                "invalid token schema",
                SpdmListAttestationRequest {
                    page_token: URL_SAFE_NO_PAD.encode(b"{}"),
                    ..Default::default()
                },
            ),
            (
                "unsupported token version",
                SpdmListAttestationRequest {
                    page_token: URL_SAFE_NO_PAD.encode(serde_json::to_vec(&serde_json::json!({
                        "version": 2, "after_job_id": jobs[0], "selector": 0,
                    }))?),
                    ..Default::default()
                },
            ),
            (
                "changed selector",
                SpdmListAttestationRequest {
                    selector: SpdmListAttestationRequestSelector::SpdmListPassed.into(),
                    page_token: first_token,
                    ..Default::default()
                },
            ),
        ];
        check_cases_async(
            invalid_requests.map(|(scenario, input)| Case {
                scenario,
                input,
                expect: FailsWith(tonic::Code::InvalidArgument),
            }),
            |request| {
                let api = &env.api;
                async move {
                    api.list_attestation(Request::new(request))
                        .await
                        .map(|_| ())
                        .map_err(|error| error.code())
                }
            },
        )
        .await;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn predicted_machine_attestation_rpc_paginates_and_validates(
        pool: sqlx::PgPool,
    ) -> eyre::Result<()> {
        use base64::Engine;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use carbide_uuid::machine::{MachineIdSource, MachineType};
        use rpc::forge::{MachineType as RpcMachineType, SpdmMachineAttestationFleetRequest};

        let host_type = Some(RpcMachineType::Host as i32);
        let dpu_type = Some(RpcMachineType::Dpu as i32);

        let fleet_request = |request| ListMachineAttestationStatusesRequest {
            target: Some(Target::Fleet(request)),
        };
        let mut config = get_config();
        config.max_find_by_ids = 2;
        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(config)),
                ..Default::default()
            },
        )
        .await;
        let mut machines = [0x91, 0x92, 0x93, 0x94, 0x95].map(|seed| {
            MachineId::new(
                MachineIdSource::ProductBoardChassisSerial,
                [seed; 32],
                MachineType::Host,
            )
        });
        machines.sort();
        let dpu = MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [0x96; 32],
            MachineType::Dpu,
        );
        sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
            .bind(dpu)
            .execute(&env.pool)
            .await?;
        let job_id = uuid::Uuid::new_v4();
        for (index, id) in machines.iter().enumerate() {
            sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
                .bind(id)
                .execute(&env.pool)
                .await?;
            // Interleaved unknown machines prove filtering precedes the page limit.
            if index % 2 == 0 {
                sqlx::query(
                    "INSERT INTO spdm_machine_devices_attestation
                     (machine_id, device_id, nonce, state, job_id, started_at, triggered_by_mh_controller)
                     VALUES ($1, 'GPU_0', gen_random_uuid(), $2, $3, now(), true)",
                )
                .bind(id).bind(sqlx::types::Json(SpdmAttestationState::Passed))
                .bind(job_id).execute(&env.pool).await?;
            }
        }
        // Fleet listing remains available without a BMC client or enabled SPDM controller.
        env.redfish_sim
            .set_create_client_error("fleet listing must not contact BMCs");
        // Omitting the type filter preserves all-machine membership.
        let all_machines = env
            .api
            .list_machine_attestation_statuses(Request::new(fleet_request(
                SpdmMachineAttestationFleetRequest::default(),
            )))
            .await?
            .into_inner();
        assert_eq!(all_machines.statuses[0].machine_id, Some(dpu));
        assert!(all_machines.statuses[0].attestation_status.is_none());
        // All-machine tokens keep the encoding accepted by older servers.
        let all_token: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(&all_machines.next_page_token)?)?;
        assert!(all_token.get("machine_type").is_none());
        // Existing tokens without a machine type still resume an all-machine search.
        let legacy_page = env
            .api
            .list_machine_attestation_statuses(Request::new(fleet_request(
                SpdmMachineAttestationFleetRequest {
                    page_token: URL_SAFE_NO_PAD.encode(serde_json::to_vec(&serde_json::json!({
                        "version": 1, "after_machine_id": dpu, "attestation_status": null,
                    }))?),
                    ..Default::default()
                },
            )))
            .await?
            .into_inner();
        assert_eq!(
            legacy_page
                .statuses
                .iter()
                .map(|row| row.machine_id.unwrap())
                .collect::<Vec<_>>(),
            machines[..2]
        );
        // Selecting DPUs exercises the second supported type through the public RPC.
        let dpu_page = env
            .api
            .list_machine_attestation_statuses(Request::new(fleet_request(
                SpdmMachineAttestationFleetRequest {
                    machine_type: dpu_type,
                    ..Default::default()
                },
            )))
            .await?
            .into_inner();
        assert_eq!(dpu_page.statuses.len(), 1);
        assert_eq!(dpu_page.statuses[0].machine_id, Some(dpu));
        assert!(dpu_page.statuses[0].attestation_status.is_none());
        assert!(dpu_page.next_page_token.is_empty());
        let mut statuses = Vec::new();
        let mut page_token = String::new();
        // Zero uses the configured cap, oversized values are capped, and continuation
        // permits changing page size. Five machines must produce pages of 2, 2, 1.
        for (page_size, expected_len) in [(0, 2), (u32::MAX, 2), (1, 1)] {
            let response = env
                .api
                .list_machine_attestation_statuses(Request::new(fleet_request(
                    SpdmMachineAttestationFleetRequest {
                        attestation_status: None,
                        page_size,
                        page_token,
                        machine_type: host_type,
                    },
                )))
                .await?
                .into_inner();
            assert_eq!(response.statuses.len(), expected_len);
            page_token = response.next_page_token;
            statuses.extend(response.statuses);
            assert_eq!(page_token.is_empty(), statuses.len() == machines.len());
        }
        assert_eq!(
            statuses
                .iter()
                .map(|row| row.machine_id.unwrap())
                .collect::<Vec<_>>(),
            machines
        );
        assert_eq!(
            statuses[0].attestation_status,
            Some(SpdmAttestationStatus::SpdmAttPassed.into())
        );
        assert!(statuses[1].attestation_status.is_none());
        assert!(
            statuses
                .iter()
                .all(|row| row.attester_selection_status.is_none())
        );

        let passed = Some(SpdmAttestationStatus::SpdmAttPassed.into());
        let first = env
            .api
            .list_machine_attestation_statuses(Request::new(fleet_request(
                SpdmMachineAttestationFleetRequest {
                    attestation_status: passed,
                    page_size: 1,
                    page_token: String::new(),
                    machine_type: host_type,
                },
            )))
            .await?
            .into_inner();
        assert_eq!(first.statuses[0].machine_id, Some(machines[0]));
        assert!(!first.next_page_token.is_empty());
        let last = env
            .api
            .list_machine_attestation_statuses(Request::new(fleet_request(
                SpdmMachineAttestationFleetRequest {
                    attestation_status: passed,
                    page_size: 2,
                    page_token: first.next_page_token.clone(),
                    machine_type: host_type,
                },
            )))
            .await?
            .into_inner();
        assert_eq!(
            last.statuses
                .iter()
                .map(|row| row.machine_id.unwrap())
                .collect::<Vec<_>>(),
            vec![machines[2], machines[4]]
        );
        assert!(
            last.next_page_token.is_empty(),
            "an exactly full final page needs no continuation"
        );
        let empty = env
            .api
            .list_machine_attestation_statuses(Request::new(fleet_request(
                SpdmMachineAttestationFleetRequest {
                    attestation_status: Some(SpdmAttestationStatus::SpdmAttFailed.into()),
                    ..Default::default()
                },
            )))
            .await?
            .into_inner();
        assert!(empty.statuses.is_empty() && empty.next_page_token.is_empty());

        let error = env
            .api
            .list_machine_attestation_statuses(Request::new(
                ListMachineAttestationStatusesRequest::default(),
            ))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::InvalidArgument);

        // Reject malformed encodings and changed search semantics at the RPC boundary.
        let invalid_requests = [
            ("invalid status", host_type, Some(-1), String::new()),
            (
                "status only messages compute",
                host_type,
                Some(SpdmAttestationStatus::SpdmAttNotAttested as i32),
                String::new(),
            ),
            ("invalid base64", host_type, None, "%%%".to_string()),
            ("invalid token payload", host_type, None, URL_SAFE_NO_PAD.encode(b"{}")),
            ("changed status", host_type, None, first.next_page_token.clone()),
            ("changed machine type", dpu_type, passed, first.next_page_token),
            ("unknown machine type", Some(RpcMachineType::Unknown as i32), None, String::new()),
            ("unsupported machine type", Some(RpcMachineType::PowerShelf as i32), None, String::new()),
            ("invalid machine type", Some(-1), None, String::new()),
            (
                "unsupported token version",
                host_type,
                passed,
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&serde_json::json!({
                    "version": 2, "after_machine_id": machines[0], "attestation_status": passed, "machine_type": host_type,
                }))?),
            ),
            (
                "invalid machine cursor",
                host_type,
                passed,
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&serde_json::json!({
                    "version": 1, "after_machine_id": "invalid", "attestation_status": passed, "machine_type": host_type,
                }))?),
            ),
        ];
        for (scenario, machine_type, attestation_status, page_token) in invalid_requests {
            let error = env
                .api
                .list_machine_attestation_statuses(Request::new(fleet_request(
                    SpdmMachineAttestationFleetRequest {
                        attestation_status,
                        page_token,
                        machine_type,
                        ..Default::default()
                    },
                )))
                .await
                .unwrap_err();
            assert_eq!(error.code(), tonic::Code::InvalidArgument, "{scenario}");
        }
        Ok(())
    }

    #[crate::sqlx_test]
    async fn definitive_machine_assessment_uses_current_selection_without_writes(
        pool: sqlx::PgPool,
    ) -> eyre::Result<()> {
        use carbide_uuid::machine::{MachineIdSource, MachineType};
        use rpc::forge::SpdmMachineAttestationFleetRequest;

        async fn snapshot(
            pool: &sqlx::PgPool,
            id: MachineId,
        ) -> Result<serde_json::Value, sqlx::Error> {
            sqlx::query_scalar("SELECT COALESCE(jsonb_agg(to_jsonb(a) ORDER BY device_id, job_id), '[]'::jsonb) FROM spdm_machine_devices_attestation a WHERE machine_id = $1")
                .bind(id).fetch_one(pool).await
        }

        let env = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new(spdm_enabled_config())),
                ..Default::default()
            },
        )
        .await;
        let (host_id, _) = create_managed_host(&env).await.into();
        let machine_id: MachineId = host_id.into();
        let mut txn = env.pool.txn_begin().await?;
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
            &AttestationPolicyDocument::new(gpu_allowlist()),
            "test",
        )
        .await?;
        let controller_job = uuid::Uuid::new_v4();
        let external_job = uuid::Uuid::new_v4();
        let time = Utc::now();
        // GPU_2 is selected by the live inventory but has no stored result. GPU_0's
        // external pass supersedes its controller failure; the obsolete device is excluded.
        // These historical jobs are complete so only the targeted rerun needs processing.
        for (device, state, job, seconds, controller) in [
            (
                "HGX_IRoT_GPU_0",
                SpdmAttestationState::Failed(SpdmFailure::unknown("superseded failure")),
                controller_job,
                -2,
                true,
            ),
            (
                "HGX_IRoT_GPU_1",
                SpdmAttestationState::Passed,
                controller_job,
                -2,
                true,
            ),
            (
                "obsolete-device",
                SpdmAttestationState::Failed(SpdmFailure::unknown("obsolete failure")),
                controller_job,
                -2,
                true,
            ),
            (
                "HGX_IRoT_GPU_0",
                SpdmAttestationState::Passed,
                external_job,
                -1,
                false,
            ),
        ] {
            sqlx::query("INSERT INTO spdm_machine_devices_attestation (machine_id, device_id, nonce, state, job_id, started_at, triggered_by_mh_controller, completed_at) VALUES ($1, $2, gen_random_uuid(), $3, $4, $5, $6, $5)")
                .bind(machine_id).bind(device).bind(sqlx::types::Json(state)).bind(job).bind(time + chrono::Duration::seconds(seconds)).bind(controller).execute(&mut *txn).await?;
        }
        txn.commit().await?;
        let fleet = env
            .api
            .list_machine_attestation_statuses(Request::new(
                ListMachineAttestationStatusesRequest {
                    target: Some(Target::Fleet(SpdmMachineAttestationFleetRequest {
                        attestation_status: Some(SpdmAttestationStatus::SpdmAttFailed.into()),
                        ..Default::default()
                    })),
                },
            ))
            .await?
            .into_inner();
        assert!(
            fleet
                .statuses
                .iter()
                .any(|row| row.machine_id == Some(machine_id))
        );

        for expected in [
            SpdmAttestationStatus::SpdmAttInProgress,
            SpdmAttestationStatus::SpdmAttPassed,
        ] {
            let before = snapshot(&env.pool, machine_id).await?;
            let response = env
                .api
                .list_machine_attestation_statuses(Request::new(machine_assessment_request(
                    machine_id,
                )))
                .await?
                .into_inner();
            assert_eq!(response.statuses.len(), 1);
            assert!(response.next_page_token.is_empty());
            let row = &response.statuses[0];
            assert_eq!(row.machine_id, Some(machine_id));
            assert_eq!(row.attestation_status, Some(expected.into()));
            assert_eq!(
                row.attester_selection_status(),
                SpdmAttesterSelectionStatus::Selected
            );
            assert_eq!(
                snapshot(&env.pool, machine_id).await?,
                before,
                "assessment must not change any attestation row"
            );
            if expected == SpdmAttestationStatus::SpdmAttInProgress {
                // Fill the missing result through the public trigger and real controller wiring.
                let pattern = "^HGX_IRoT_GPU_2$";
                let initial_requests = env.redfish_sim.evidence_collection_requests().len();
                let trigger = env
                    .api
                    .trigger_machine_attestation(Request::new(
                        SpdmMachineAttestationTriggerRequest {
                            machine_id: Some(machine_id),
                            redfish_timeout_secs: 60,
                            attester_id_regex: Some(pattern.to_string()),
                        },
                    ))
                    .await?
                    .into_inner();
                assert_eq!(
                    trigger.outcome(),
                    SpdmSchedulingOutcome::AttesterOverrideScheduled
                );
                assert_eq!(trigger.devices_under_attestation, 1);
                assert_eq!(trigger.attester_ids, ["HGX_IRoT_GPU_2"]);
                assert_eq!(trigger.attester_id_regex.as_deref(), Some(pattern));
                let job_id =
                    uuid::Uuid::try_from(trigger.job_id.expect("the target creates a job"))?;

                for _ in 0..10 {
                    env.run_spdm_controller_iteration_no_requeue().await;
                }
                let completed = db::attestation::spdm::load_snapshot_for_machine_and_device_id(
                    &env.pool,
                    &machine_id,
                    &"HGX_IRoT_GPU_2".to_string(),
                    &job_id,
                )
                .await?;
                assert_eq!(completed.state, SpdmAttestationState::Passed);
                assert!(completed.completed_at.is_some());

                // Only the target may collect evidence; its stored nonce identifies this request.
                let requests = env.redfish_sim.evidence_collection_requests();
                let expected_target = "/redfish/v1/ComponentIntegrity/HGX_IRoT_GPU_2/Actions/ComponentIntegrity.SPDMGetSignedMeasurements";
                assert_eq!(
                    &requests[initial_requests..],
                    &[(expected_target.to_string(), completed.nonce_hex())],
                );
                let previous_rows: serde_json::Value = sqlx::query_scalar(
                    "SELECT COALESCE(jsonb_agg(to_jsonb(a) ORDER BY device_id, job_id), '[]'::jsonb)
                     FROM spdm_machine_devices_attestation a WHERE machine_id = $1 AND job_id != $2",
                )
                .bind(machine_id)
                .bind(job_id)
                .fetch_one(&env.pool)
                .await?;
                assert_eq!(
                    before, previous_rows,
                    "targeted collection must preserve previous results"
                );
            }
        }
        // Partial policy coverage stays explicit even when all selected devices passed.
        let mut txn = env.pool.txn_begin().await?;
        sqlx::query("DELETE FROM attestation_profiles")
            .execute(&mut *txn)
            .await?;
        let mut selection = gpu_allowlist();
        selection
            .component_ids
            .push(ComponentIdMatch::Exact("NOT_PRESENT".to_string()));
        db::attestation_profile::create(
            &mut txn,
            MOCK_HOST_HARDWARE_CLASS,
            &AttestationPolicyDocument::new(selection),
            "test",
        )
        .await?;
        txn.commit().await?;
        let partial = env
            .api
            .list_machine_attestation_statuses(Request::new(machine_assessment_request(machine_id)))
            .await?
            .into_inner();
        assert_eq!(
            partial.statuses[0].attestation_status,
            Some(SpdmAttestationStatus::SpdmAttPassed.into())
        );
        assert_eq!(
            partial.statuses[0].attester_selection_status(),
            SpdmAttesterSelectionStatus::PartiallySatisfied
        );

        let missing = MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [0xf1; 32],
            MachineType::Host,
        );
        for (scenario, machine_id, timeout, expected) in [
            ("missing ID", None, None, tonic::Code::InvalidArgument),
            (
                "zero timeout",
                Some(machine_id),
                Some(0),
                tonic::Code::InvalidArgument,
            ),
            (
                "unknown machine",
                Some(missing),
                None,
                tonic::Code::NotFound,
            ),
        ] {
            let error = env
                .api
                .list_machine_attestation_statuses(Request::new(
                    ListMachineAttestationStatusesRequest {
                        target: Some(Target::Machine(SpdmMachineAttestationMachineRequest {
                            machine_id,
                            redfish_timeout_secs: timeout,
                        })),
                    },
                ))
                .await
                .unwrap_err();
            assert_eq!(error.code(), expected, "{scenario}");
        }
        // The deadline covers database waits too; inject one rather than relying on BMC timing.
        let mut blocker = env.pool.txn_begin().await?;
        sqlx::query("LOCK TABLE machines IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *blocker)
            .await?;
        let result = env
            .api
            .list_machine_attestation_statuses(Request::new(
                ListMachineAttestationStatusesRequest {
                    target: Some(Target::Machine(SpdmMachineAttestationMachineRequest {
                        machine_id: Some(machine_id),
                        redfish_timeout_secs: Some(1),
                    })),
                },
            ))
            .await;
        blocker.rollback().await?;
        assert_eq!(result.unwrap_err().code(), tonic::Code::DeadlineExceeded);
        Ok(())
    }

    async fn get_state_from_db(
        txn: &mut PgConnection,
        machine_id: &MachineId,
        device_id: &str,
        job_id: &uuid::Uuid,
    ) -> Result<(SpdmAttestationState, Option<chrono::DateTime<chrono::Utc>>), sqlx::Error> {
        let query = r#"
            SELECT state, failure_reason, completed_at
            FROM spdm_machine_devices_attestation
            WHERE machine_id = $1 AND device_id = $2 AND job_id = $3
        "#;

        let row = sqlx::query(query)
            .bind(machine_id)
            .bind(device_id)
            .bind(job_id)
            .fetch_one(txn)
            .await?;
        Ok((
            sqlx::FromRow::from_row(&row)?,
            sqlx::Row::try_get(&row, "completed_at")?,
        ))
    }

    async fn list_machines_under_attestation(
        env: &TestEnv,
    ) -> Result<Vec<SpdmAttestationJobStatus>, tonic::Status> {
        env.api
            .list_attestation(Request::new(SpdmListAttestationRequest {
                selector: SpdmListAttestationRequestSelector::SpdmListInProgress.into(),
                ..Default::default()
            }))
            .await
            .map(|response| response.into_inner().statuses)
    }
}
