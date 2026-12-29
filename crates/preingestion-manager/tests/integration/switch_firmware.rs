// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Switch firmware and NVOS updates between TLS setup and firmware checks.

use std::time::Duration;

use api_test_helper::mock_rms::MockRmsApi;
use carbide_preingestion_manager::test_support::set_switch_firmware_request_timeout;
use carbide_secrets::credentials::Credentials;
use carbide_test_harness::prelude::*;
use db::TransactionVending as _;
use librms::protos::rack_manager as rms;
use model::machine_interface_address::MachineInterfaceAssociation;
use model::rack_type::RackFirmwareObjectConfig;
use model::site_explorer::{PreingestionState, SwitchFirmwareUpdateState};
use model::switch::{NewSwitch, SwitchConfig};

use crate::nvos_password_rotation::{Fixture, TestResult};

const ROTATED_PASSWORD: &str = "Rotated-Nvos-Password-1!";
const TOKEN_NAME: &str = "switch-artifacts";
const TOKEN: &str = "switch-artifact-token";

fn firmware_object() -> Option<RackFirmwareObjectConfig> {
    Some(RackFirmwareObjectConfig {
        url: "https://firmware.example.invalid/sot.json"
            .parse()
            .expect("firmware object URL"),
        access_token_credential: Some(TOKEN_NAME.to_string()),
        fetch_timeout: Duration::from_secs(30),
    })
}

fn firmware_update_state(update_state: SwitchFirmwareUpdateState) -> PreingestionState {
    PreingestionState::SwitchFirmwareUpdate { update_state }
}

/// Names the fixture's switch BMC, as every failure reason and error does.
fn bmc_prefix(fixture: &Fixture) -> String {
    format!("switch BMC {} at {}: ", fixture.bmc_mac, fixture.bmc_ip)
}

fn firmware_object_state(job_id: Option<&str>) -> PreingestionState {
    firmware_update_state(SwitchFirmwareUpdateState::FirmwareObject {
        job_id: job_id.map(str::to_owned),
    })
}

fn nvos_state(job_id: Option<&str>, backend_job_submitted: bool) -> PreingestionState {
    firmware_update_state(SwitchFirmwareUpdateState::Nvos {
        job_id: job_id.map(str::to_owned),
        backend_job_submitted,
    })
}

fn recovery_state(job_id: Option<&str>, nvos_failure: Option<&str>) -> PreingestionState {
    firmware_update_state(SwitchFirmwareUpdateState::PasswordRecovery {
        job_id: job_id.map(str::to_owned),
        nvos_failure: nvos_failure.map(str::to_owned),
    })
}

/// A switch whose rotated NVOS password is stored and whose preingestion is at `state`.
async fn fixture_at(pool: &PgPool, state: PreingestionState) -> TestResult<Fixture> {
    let fixture = Fixture::new(pool, true).await?;
    fixture
        .store_credentials(&Credentials::new("admin", ROTATED_PASSWORD))
        .await;
    set_state(&fixture, pool, state).await?;
    Ok(fixture)
}

async fn set_state(fixture: &Fixture, pool: &PgPool, state: PreingestionState) -> TestResult {
    let mut txn = pool.txn_begin().await?;
    db::explored_endpoints::set_preingestion_for_addresses(&[fixture.bmc_ip], state, txn.as_mut())
        .await?;
    txn.commit().await?;
    Ok(())
}

/// Runs one iteration on a fresh manager, so every phase resumes from the
/// persisted state as it would after a restart.
async fn step(fixture: &Fixture, pool: &PgPool) -> TestResult<PreingestionState> {
    fixture
        .manager_with_switch_firmware(pool, firmware_object())
        .run_single_iteration()
        .await?;
    fixture.state(pool).await
}

async fn enqueue_password_recovery(fixture: &Fixture, job_id: &str) {
    fixture
        .rms
        .enqueue_update_switch_system_password(Ok(rms::UpdateSwitchSystemPasswordResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: job_id.to_string(),
                ..Default::default()
            }),
        }))
        .await;
}

#[sqlx_test]
async fn updates_firmware_then_nvos_then_recovers_password(pool: PgPool) -> TestResult {
    let fixture = fixture_at(&pool, PreingestionState::CheckFirmware).await?;
    fixture.store_firmware_access_token(TOKEN_NAME, TOKEN).await;
    let node_id = fixture.bmc_mac.to_string();

    fixture
        .rms
        .enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(&node_id, "fw-job")))
        .await;
    let firmware_wait = firmware_object_state(Some("fw-job"));
    assert_eq!(step(&fixture, &pool).await?, firmware_wait);
    let calls = fixture.rms.apply_firmware_object_calls().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].rack_id, "preingestion-switch");
    assert_eq!(calls[0].firmware_type, "prod");
    assert_eq!(calls[0].config_json, r#"{"switch":"firmware"}"#);
    assert_eq!(calls[0].access_token.as_deref(), Some(TOKEN));
    assert!(!calls[0].force_update);
    let nodes = &calls[0].nodes.as_ref().unwrap().nodes;
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].node_id, node_id);
    assert!(
        fixture
            .rms
            .apply_switch_system_image_calls()
            .await
            .is_empty(),
        "NVOS must wait for the firmware object"
    );

    fixture
        .rms
        .enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
            "fw-job",
            rms::JobExecutionState::Running,
        )))
        .await;
    assert_eq!(step(&fixture, &pool).await?, firmware_wait);
    fixture
        .rms
        .enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
            "fw-job",
            rms::JobExecutionState::Completed,
        )))
        .await;
    assert_eq!(step(&fixture, &pool).await?, nvos_state(None, false));

    fixture
        .rms
        .enqueue_apply_switch_system_image(Ok(MockRmsApi::switch_system_image_apply_ok(
            &node_id, "nvos-job",
        )))
        .await;
    let nvos_wait = nvos_state(Some("nvos-job"), true);
    assert_eq!(step(&fixture, &pool).await?, nvos_wait);
    let calls = fixture.rms.apply_switch_system_image_calls().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].software_type, "prod");
    assert_eq!(calls[0].access_token.as_deref(), Some(TOKEN));
    let node = &calls[0].nodes.as_ref().unwrap().nodes[0];
    assert_eq!(node.node_id, node_id);
    let host = node.host_endpoint.as_ref().unwrap();
    assert_eq!(
        host.interface.as_ref().unwrap().ip_address,
        fixture.nvos_ip.to_string()
    );
    let Some(rms::credentials::Auth::UserPass(nvos)) = &host.credentials.as_ref().unwrap().auth
    else {
        panic!("the NVOS update must authenticate with the rotated password");
    };
    assert_eq!(nvos.password, ROTATED_PASSWORD);

    fixture
        .rms
        .enqueue_get_switch_system_image_job_status(Ok(
            MockRmsApi::switch_system_image_job_status_ok("completed"),
        ))
        .await;
    assert_eq!(step(&fixture, &pool).await?, recovery_state(None, None));

    enqueue_password_recovery(&fixture, "recovery-job").await;
    assert_eq!(
        step(&fixture, &pool).await?,
        recovery_state(Some("recovery-job"), None)
    );
    let calls = fixture.rms.update_switch_system_password_calls().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].password, ROTATED_PASSWORD);
    let host = calls[0].nodes.as_ref().unwrap().nodes[0]
        .host_endpoint
        .as_ref()
        .unwrap();
    let Some(rms::credentials::Auth::UserPass(current)) = &host.credentials.as_ref().unwrap().auth
    else {
        panic!("recovery must present the rotated password as the current password");
    };
    assert_eq!(current.password, ROTATED_PASSWORD);

    // A recovery job the backend lost is submitted again with the same password.
    fixture
        .rms
        .enqueue_get_job_status(Err(tonic::Status::not_found("lost recovery job").into()))
        .await;
    assert_eq!(step(&fixture, &pool).await?, recovery_state(None, None));
    enqueue_password_recovery(&fixture, "recovery-job-2").await;
    assert_eq!(
        step(&fixture, &pool).await?,
        recovery_state(Some("recovery-job-2"), None)
    );
    let calls = fixture.rms.update_switch_system_password_calls().await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].password, ROTATED_PASSWORD);

    fixture
        .rms
        .enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
            "recovery-job-2",
            rms::JobExecutionState::Completed,
        )))
        .await;
    assert_eq!(step(&fixture, &pool).await?, PreingestionState::Complete);
    assert_eq!(fixture.rms.apply_firmware_object_calls().await.len(), 1);
    assert_eq!(fixture.rms.apply_switch_system_image_calls().await.len(), 1);
    Ok(())
}

#[sqlx_test]
async fn skips_updates_without_a_firmware_object(pool: PgPool) -> TestResult {
    let fixture = fixture_at(&pool, PreingestionState::CheckFirmware).await?;
    fixture
        .manager_with_switch_firmware(&pool, None)
        .run_single_iteration()
        .await?;
    assert_eq!(fixture.state(&pool).await?, PreingestionState::Complete);
    assert!(fixture.rms.apply_firmware_object_calls().await.is_empty());
    assert!(
        fixture
            .rms
            .apply_switch_system_image_calls()
            .await
            .is_empty()
    );
    Ok(())
}

#[sqlx_test]
async fn firmware_object_failure_fails_before_nvos(pool: PgPool) -> TestResult {
    let fixture = fixture_at(&pool, firmware_object_state(Some("fw-job"))).await?;
    fixture
        .rms
        .enqueue_get_job_status(Ok(MockRmsApi::job_status_ok(
            "fw-job",
            rms::JobExecutionState::Failed,
        )))
        .await;
    let state = step(&fixture, &pool).await?;
    assert!(
        matches!(
            &state,
            PreingestionState::Failed { reason }
                if reason.starts_with(&format!(
                    "{}switch firmware-object job fw-job failed",
                    bmc_prefix(&fixture)
                ))
        ),
        "unexpected state {state:?}"
    );
    assert!(
        fixture
            .rms
            .apply_switch_system_image_calls()
            .await
            .is_empty()
    );
    assert!(
        fixture
            .rms
            .update_switch_system_password_calls()
            .await
            .is_empty()
    );
    Ok(())
}

/// RMS reports a job it lost as failed although the install may have reset
/// the password, so the desired password is recovered before the NVOS failure
/// fails preingestion.
#[sqlx_test]
async fn nvos_failure_recovers_password_then_fails(pool: PgPool) -> TestResult {
    let fixture = fixture_at(&pool, nvos_state(Some("nvos-job"), true)).await?;
    // RMS answers a status request for a lost job with a failure response.
    fixture
        .rms
        .enqueue_get_switch_system_image_job_status(Ok(
            rms::GetSwitchSystemImageJobStatusResponse {
                message: "job nvos-job not found".to_string(),
                ..Default::default()
            },
        ))
        .await;
    let nvos_failure = "switch NVOS job nvos-job failed: job nvos-job not found";
    assert_eq!(
        step(&fixture, &pool).await?,
        recovery_state(None, Some(nvos_failure))
    );
    enqueue_password_recovery(&fixture, "recovery-job").await;
    assert_eq!(
        step(&fixture, &pool).await?,
        recovery_state(Some("recovery-job"), Some(nvos_failure))
    );
    assert_eq!(
        fixture
            .rms
            .update_switch_system_password_calls()
            .await
            .len(),
        1
    );
    // Resubmitting a recovery job the backend lost keeps the NVOS failure.
    fixture
        .rms
        .enqueue_get_job_status(Err(tonic::Status::not_found("lost recovery job").into()))
        .await;
    assert_eq!(
        step(&fixture, &pool).await?,
        recovery_state(None, Some(nvos_failure))
    );

    let prefix = bmc_prefix(&fixture);
    for (recovery, reason) in [
        (
            rms::JobExecutionState::Completed,
            format!("{prefix}{nvos_failure}"),
        ),
        (
            rms::JobExecutionState::Failed,
            format!("{prefix}NVOS password recovery job recovery-job failed after {nvos_failure}"),
        ),
    ] {
        set_state(
            &fixture,
            &pool,
            recovery_state(Some("recovery-job"), Some(nvos_failure)),
        )
        .await?;
        fixture
            .rms
            .enqueue_get_job_status(Ok(MockRmsApi::job_status_ok("recovery-job", recovery)))
            .await;
        assert_eq!(
            step(&fixture, &pool).await?,
            PreingestionState::Failed { reason },
            "{recovery:?}"
        );
    }
    Ok(())
}

#[sqlx_test]
async fn linked_switch_stops_updates_with_an_error_naming_the_bmc(pool: PgPool) -> TestResult {
    let state = PreingestionState::CheckFirmware;
    let fixture = fixture_at(&pool, state.clone()).await?;
    // Switch creation links the BMC interface in the same transaction.
    let switch_id = "sw100nsner0op5osl6n85t7772j010jmhafm934n7oej4mlome3okrn9b60";
    let mut txn = pool.txn_begin().await?;
    db::switch::create(
        txn.as_mut(),
        &NewSwitch {
            id: switch_id.parse()?,
            config: SwitchConfig {
                name: "ingested switch".to_string(),
                enable_nmxc: false,
                fabric_manager_config: None,
            },
            bmc_mac_address: Some(fixture.bmc_mac),
            metadata: None,
            rack_id: None,
            slot_number: None,
            tray_index: None,
        },
    )
    .await?;
    let interface = db::machine_interface::find_by_ip(txn.as_mut(), fixture.bmc_ip)
        .await?
        .expect("switch BMC interface");
    db::machine_interface::associate_bmc_interface(
        &interface.id,
        MachineInterfaceAssociation::Switch(switch_id.parse()?),
        txn.as_mut(),
    )
    .await?;
    txn.commit().await?;

    assert_error_keeps_state(
        &fixture,
        &pool,
        &state,
        &format!(
            "switch {switch_id} already exists; firmware preingestion must finish before switch creation"
        ),
    )
    .await?;
    assert!(fixture.rms.apply_firmware_object_calls().await.is_empty());
    Ok(())
}

/// Runs one iteration and asserts that it returned exactly one error, naming
/// the switch BMC and starting with `detail`, and left `state` for a retry.
async fn assert_error_keeps_state(
    fixture: &Fixture,
    pool: &PgPool,
    state: &PreingestionState,
    detail: &str,
) -> TestResult {
    let manager = fixture.manager_with_switch_firmware(pool, firmware_object());
    let (result, logs) =
        carbide_instrument::testing::capture_logs_async(manager.run_single_iteration()).await;
    result?;
    let errors = logs
        .iter()
        .filter(|log| log.message == "Error handling preingestion update")
        .map(|log| log.field("error").expect("preingestion error field"))
        .collect::<Vec<_>>();
    assert_eq!(errors.len(), 1, "expected one error, got {logs:?}");
    let expected = format!("internal error: {}{detail}", bmc_prefix(fixture));
    assert!(
        errors[0].starts_with(&expected),
        "expected an error starting with {expected:?}, got {:?}",
        errors[0]
    );
    assert_eq!(&fixture.state(pool).await?, state);
    Ok(())
}

/// A missing access token, or an internal error such as RMS being
/// unreachable, restores the state saved before submission, so the next
/// iteration resubmits.
#[sqlx_test]
async fn submission_errors_keep_the_state_and_resubmit(pool: PgPool) -> TestResult {
    let firmware_submit = PreingestionState::CheckFirmware;
    let fixture = fixture_at(&pool, firmware_submit.clone()).await?;
    let node_id = fixture.bmc_mac.to_string();

    // The firmware object names an access token that is not stored yet.
    assert_error_keeps_state(
        &fixture,
        &pool,
        &firmware_submit,
        "firmware artifact access-token credential switch-artifacts is not stored",
    )
    .await?;
    assert!(fixture.rms.apply_firmware_object_calls().await.is_empty());
    fixture.store_firmware_access_token(TOKEN_NAME, TOKEN).await;

    fixture
        .rms
        .enqueue_apply_firmware_object(Err(tonic::Status::unavailable("RMS restarting").into()))
        .await;
    assert_error_keeps_state(
        &fixture,
        &pool,
        &firmware_submit,
        "component manager operation failed: internal error: failed to submit firmware object JSON apply to RMS: ",
    )
    .await?;
    fixture
        .rms
        .enqueue_apply_firmware_object(Ok(MockRmsApi::firmware_object_apply_ok(&node_id, "fw-job")))
        .await;
    assert_eq!(
        step(&fixture, &pool).await?,
        firmware_object_state(Some("fw-job"))
    );
    assert_eq!(fixture.rms.apply_firmware_object_calls().await.len(), 2);

    let nvos_submit = nvos_state(None, false);
    set_state(&fixture, &pool, nvos_submit.clone()).await?;
    fixture
        .rms
        .enqueue_apply_switch_system_image(Err(tonic::Status::unavailable("RMS restarting").into()))
        .await;
    assert_error_keeps_state(
        &fixture,
        &pool,
        &nvos_submit,
        "component manager operation failed: internal error: failed to submit NVOS update to RMS: ",
    )
    .await?;
    fixture
        .rms
        .enqueue_apply_switch_system_image(Ok(MockRmsApi::switch_system_image_apply_ok(
            &node_id, "nvos-job",
        )))
        .await;
    assert_eq!(
        step(&fixture, &pool).await?,
        nvos_state(Some("nvos-job"), true)
    );
    assert_eq!(fixture.rms.apply_switch_system_image_calls().await.len(), 2);
    Ok(())
}

/// RMS answering a submission without a job for the switch may have accepted
/// work that cannot be polled, so preingestion fails instead of submitting an
/// overlapping update.
#[sqlx_test]
async fn submissions_without_a_switch_job_fail(pool: PgPool) -> TestResult {
    let fixture = fixture_at(&pool, PreingestionState::CheckFirmware).await?;
    fixture.store_firmware_access_token(TOKEN_NAME, TOKEN).await;
    let node_id = fixture.bmc_mac.to_string();
    let prefix = bmc_prefix(&fixture);

    // A parent job without a child job for the switch.
    let mut firmware_response = MockRmsApi::firmware_object_apply_ok(&node_id, "unused");
    firmware_response.jobs.clear();
    if let Some(batch) = firmware_response.response.as_mut() {
        batch.job_id = "parent-job".to_string();
    }
    fixture
        .rms
        .enqueue_apply_firmware_object(Ok(firmware_response))
        .await;
    let firmware_failed = PreingestionState::Failed {
        reason: format!(
            "{prefix}RMS returned no job for the switch firmware-object update: RMS did not return a child firmware job for this device; RMS returned parent job parent-job; reconcile the RMS job before retrying pre-ingestion"
        ),
    };
    assert_eq!(step(&fixture, &pool).await?, firmware_failed);
    assert_eq!(step(&fixture, &pool).await?, firmware_failed);
    assert_eq!(fixture.rms.apply_firmware_object_calls().await.len(), 1);

    set_state(&fixture, &pool, nvos_state(None, false)).await?;
    fixture
        .rms
        .enqueue_apply_switch_system_image(Ok(rms::ApplySwitchSystemImageResponse {
            jobs: Vec::new(),
            ..MockRmsApi::switch_system_image_apply_ok(&node_id, "unused")
        }))
        .await;
    let nvos_failed = PreingestionState::Failed {
        reason: format!(
            "{prefix}RMS returned no job for the switch NVOS update: RMS did not return a switch system image job for this switch; reconcile the RMS job before retrying pre-ingestion"
        ),
    };
    assert_eq!(step(&fixture, &pool).await?, nvos_failed);
    assert_eq!(step(&fixture, &pool).await?, nvos_failed);
    assert_eq!(fixture.rms.apply_switch_system_image_calls().await.len(), 1);
    Ok(())
}

/// RMS rejecting a submission, or refusing it as invalid, fails preingestion
/// without resubmitting. RMS does not say whether a rejection, such as an
/// unknown inventory profile, is permanent, and an invalid request fails every
/// resubmission.
#[sqlx_test]
async fn rejected_and_invalid_submissions_fail(pool: PgPool) -> TestResult {
    let fixture = fixture_at(&pool, PreingestionState::CheckFirmware).await?;
    fixture.store_firmware_access_token(TOKEN_NAME, TOKEN).await;
    let node_id = fixture.bmc_mac.to_string();
    let prefix = bmc_prefix(&fixture);

    let firmware_cases = [
        (
            Ok(MockRmsApi::firmware_object_apply_fail(
                &node_id,
                "unknown inventory profile",
            )),
            "switch firmware-object submission failed: operation rejected before dispatch: RMS returned failure for ApplyFirmwareObject",
        ),
        (
            Err(tonic::Status::invalid_argument("unknown hardware type").into()),
            "switch firmware-object submission failed: invalid argument: failed to submit firmware object JSON apply to RMS: ",
        ),
    ];
    for (response, expected) in firmware_cases {
        set_state(&fixture, &pool, PreingestionState::CheckFirmware).await?;
        let calls = fixture.rms.apply_firmware_object_calls().await.len();
        fixture.rms.enqueue_apply_firmware_object(response).await;
        let failed = step(&fixture, &pool).await?;
        assert_failed_starting_with(&failed, &format!("{prefix}{expected}"));
        assert_eq!(step(&fixture, &pool).await?, failed);
        assert_eq!(
            fixture.rms.apply_firmware_object_calls().await.len(),
            calls + 1
        );
    }

    let nvos_cases = [
        (
            Ok(MockRmsApi::switch_system_image_apply_fail(
                &node_id,
                "unknown inventory profile",
            )),
            "switch NVOS submission failed: operation rejected before dispatch: RMS returned failure for ApplySwitchSystemImage",
        ),
        (
            Err(tonic::Status::invalid_argument("unknown hardware type").into()),
            "switch NVOS submission failed: invalid argument: failed to submit NVOS update to RMS: ",
        ),
    ];
    for (response, expected) in nvos_cases {
        set_state(&fixture, &pool, nvos_state(None, false)).await?;
        let calls = fixture.rms.apply_switch_system_image_calls().await.len();
        fixture
            .rms
            .enqueue_apply_switch_system_image(response)
            .await;
        let failed = step(&fixture, &pool).await?;
        assert_failed_starting_with(&failed, &format!("{prefix}{expected}"));
        assert_eq!(step(&fixture, &pool).await?, failed);
        assert_eq!(
            fixture.rms.apply_switch_system_image_calls().await.len(),
            calls + 1
        );
    }
    Ok(())
}

/// The firmware object is saved as submitted before RMS receives it, and a
/// submission that outlives its deadline fails, since RMS may still accept it.
#[sqlx_test]
async fn submission_past_its_deadline_fails(pool: PgPool) -> TestResult {
    let fixture = fixture_at(&pool, PreingestionState::CheckFirmware).await?;
    fixture.store_firmware_access_token(TOKEN_NAME, TOKEN).await;
    let (arrived, release) = fixture.rms.block_next_apply_firmware_object().await;
    let mut manager = fixture.manager_with_switch_firmware(&pool, firmware_object());
    set_switch_firmware_request_timeout(&mut manager, Duration::from_secs(1));
    let iteration = tokio::spawn(async move { manager.run_single_iteration().await });

    // RMS now holds the request; a restart here would find the marker.
    tokio::time::timeout(Duration::from_secs(10), arrived).await??;
    assert_eq!(fixture.state(&pool).await?, firmware_object_state(None));

    tokio::time::timeout(Duration::from_secs(10), iteration).await???;
    assert!(
        release.is_closed(),
        "the timed-out submission must be cancelled"
    );
    let failed = PreingestionState::Failed {
        reason: format!(
            "{}switch firmware-object submission failed: operation outcome unknown: RMS switch firmware-object submission exceeded the 1-second deadline; reconcile the RMS job before retrying pre-ingestion",
            bmc_prefix(&fixture)
        ),
    };
    assert_eq!(fixture.state(&pool).await?, failed);
    assert_eq!(step(&fixture, &pool).await?, failed);
    assert_eq!(fixture.rms.apply_firmware_object_calls().await.len(), 1);
    Ok(())
}

/// A restart that finds an update saved as submitted without a job ID fails
/// preingestion instead of resubmitting an update RMS may be running.
#[sqlx_test]
async fn unsaved_submissions_fail_without_resubmitting(pool: PgPool) -> TestResult {
    let fixture = fixture_at(&pool, PreingestionState::CheckFirmware).await?;
    for (state, update) in [
        (firmware_object_state(None), "firmware-object"),
        (nvos_state(None, true), "NVOS"),
    ] {
        set_state(&fixture, &pool, state).await?;
        assert_eq!(
            step(&fixture, &pool).await?,
            PreingestionState::Failed {
                reason: format!(
                    "{}switch {update} submission outcome is ambiguous because no job ID was persisted; reconcile the RMS job before retrying pre-ingestion",
                    bmc_prefix(&fixture)
                ),
            },
            "{update}"
        );
    }
    assert!(fixture.rms.apply_firmware_object_calls().await.is_empty());
    assert!(
        fixture
            .rms
            .apply_switch_system_image_calls()
            .await
            .is_empty()
    );
    Ok(())
}

fn assert_failed_starting_with(state: &PreingestionState, expected: &str) {
    assert!(
        matches!(state, PreingestionState::Failed { reason } if reason.starts_with(expected)),
        "expected a failure starting with {expected:?}, got {state:?}"
    );
}

#[sqlx_test]
async fn updates_start_only_from_check_firmware(pool: PgPool) -> TestResult {
    // The firmware check also runs from this state; only `CheckFirmware`
    // follows password and TLS setup.
    let fixture = fixture_at(&pool, PreingestionState::FirmwareCheckRefreshWait).await?;
    assert_eq!(step(&fixture, &pool).await?, PreingestionState::Complete);
    assert!(fixture.rms.apply_firmware_object_calls().await.is_empty());
    Ok(())
}
