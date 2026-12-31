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

use std::sync::Arc;
use std::time::Duration;

use ::measured_boot::pcr::PcrRegisterValue;
use carbide_api_core::test_support::default_config;
use carbide_api_core::test_support::fixture_config::FixtureDefault as _;
use carbide_api_core::test_support::tpm::{OTHER_TPM, TEST_TPM, TestQuote};
use carbide_test_harness::prelude::*;
use carbide_uuid::machine::MachineId;
use carbide_uuid::measured_boot::TrustedMachineId;
use data_encoding::HEXLOWER;
use db::attestation::{ek_cert_verification_status, secret_ak_pub};
use db::measured_boot::interface::site::{
    get_approval_for_machine_id, insert_into_approved_machines,
};
use model::hardware_info::{HardwareInfo, TpmEkCertificate};
use model::machine::machine_id::from_hardware_info;
use model::machine::{CURRENT_STATE_MODEL_VERSION, ManagedHostState};
use model::test_support::ManagedHostConfig;
use rpc::forge::AttestQuoteRequest;
use sha2::{Digest, Sha256};
use tonic::{Code, Request};
use x509_parser::parse_x509_certificate;

use super::tpm_common::DiscoveryNetwork;

const PCR_COUNT: u8 = 12;

async fn attestation_env(pool: PgPool, enabled: bool) -> TestHarness {
    let mut config = default_config::get();
    config.attestation_enabled = enabled;
    TestHarness::builder(pool)
        .with_api_builder_fn(move |builder| builder.with_runtime_config(Arc::new(config)))
        .build()
        .await
}

#[sqlx_test]
async fn discovery_rejects_a_non_rsa_ek_certificate(pool: PgPool) {
    // The default test host certificate has a non-RSA public key.
    let env = attestation_env(pool, true).await;
    let request = DiscoveryNetwork::new(&env)
        .await
        .host_request(ManagedHostConfig::default(), Some(TEST_TPM.key_info()))
        .await;
    let error = env
        .api()
        .discover_machine(Request::new(request))
        .await
        .expect_err("discovery should reject the endorsement key");
    assert_eq!(error.code(), Code::Internal);
    assert_eq!(
        error.message(),
        "attest bind key error: TPM EK is not in RSA format"
    );
}

#[cfg(target_os = "linux")]
#[sqlx_test]
async fn test_discover_machine_key_ek_unmarshall_returns_error(pool: PgPool) {
    let host_config = ManagedHostConfig {
        tpm_ek_cert: TpmEkCertificate::from(TEST_TPM.ek_cert().to_vec()),
        ..ManagedHostConfig::default()
    };
    let mut key_info = TEST_TPM.key_info();
    // Keep the declared modulus length but truncate the EK public area.
    key_info.ek_pub.pop();
    let env = attestation_env(pool, true).await;
    let request = DiscoveryNetwork::new(&env)
        .await
        .host_request(host_config, Some(key_info))
        .await;
    let error = env
        .api()
        .discover_machine(Request::new(request))
        .await
        .expect_err("discovery should reject the endorsement key");
    assert_eq!(error.code(), Code::Internal);
    assert_eq!(
        error.message(),
        "attest bind key error: could not unmarshall EK: response code not recognized"
    );
}

#[sqlx_test]
async fn test_discover_machine_key_pub_key_does_not_match_cert_returns_error(pool: PgPool) {
    let host_config = ManagedHostConfig {
        tpm_ek_cert: TpmEkCertificate::from(TEST_TPM.ek_cert().to_vec()),
        ..ManagedHostConfig::default()
    };
    let env = attestation_env(pool, true).await;
    let request = DiscoveryNetwork::new(&env)
        .await
        .host_request(host_config, Some(OTHER_TPM.key_info()))
        .await;
    let error = env
        .api()
        .discover_machine(Request::new(request))
        .await
        .expect_err("discovery should reject the endorsement key");
    assert_eq!(error.code(), Code::Internal);
    assert_eq!(
        error.message(),
        "attest bind key error: certificate's public key did not match EK pub key"
    );
}

#[sqlx_test]
async fn approved_quote_receives_a_certificate(pool: PgPool) -> eyre::Result<()> {
    check_certificate_decision(pool, true, true).await
}

#[sqlx_test]
async fn unapproved_quote_is_denied(pool: PgPool) -> eyre::Result<()> {
    check_certificate_decision(pool, true, false).await
}

#[sqlx_test]
async fn disabled_attestation_accepts_a_valid_quote(pool: PgPool) -> eyre::Result<()> {
    check_certificate_decision(pool, false, false).await
}

async fn check_certificate_decision(
    pool: PgPool,
    attestation_enabled: bool,
    approve_report: bool,
) -> eyre::Result<()> {
    let env = attestation_env(pool, attestation_enabled).await;
    let mut txn = env.db_txn().await;
    let id = create_quote_machine(&mut txn).await?;
    let request = store_quote(&mut txn, id, TEST_TPM.signed_quote(PCR_COUNT)).await?;
    if approve_report {
        approve_quote_pcr0(&mut txn, id, &request.pcr_values[0]).await?;
    }
    txn.commit().await?;

    let response = env
        .api()
        .attest_quote(Request::new(request))
        .await?
        .into_inner();
    let expect_certificate = !attestation_enabled || approve_report;
    assert_eq!(response.success, expect_certificate);
    assert_eq!(response.machine_certificate.is_some(), expect_certificate);
    Ok(())
}

async fn approve_quote_pcr0(
    txn: &mut db::Transaction<'_>,
    id: MachineId,
    pcr0: &[u8],
) -> eyre::Result<()> {
    let values = [PcrRegisterValue {
        pcr_register: 0,
        sha_any: HEXLOWER.encode(pcr0),
    }];
    let report = db::measured_boot::report::new(txn, id, &values).await?;
    db::measured_boot::report::create_active_bundle(txn, &report, &None).await?;
    Ok(())
}

fn quote_hardware_info() -> HardwareInfo {
    HardwareInfo::from(&ManagedHostConfig {
        tpm_ek_cert: TpmEkCertificate::from(TEST_TPM.ek_cert().to_vec()),
        ..ManagedHostConfig::default()
    })
}

async fn create_quote_machine(txn: &mut db::Transaction<'_>) -> eyre::Result<MachineId> {
    let hardware_info = quote_hardware_info();
    let id = from_hardware_info(&hardware_info)?;
    let (_, ek) = parse_x509_certificate(TEST_TPM.ek_cert())?;
    let (_, ca) = parse_x509_certificate(TEST_TPM.ca_cert())?;
    ek.verify_signature(Some(ca.public_key()))?;

    db::machine::create(
        txn.as_mut(),
        None,
        &id,
        ManagedHostState::Ready,
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    db::machine_topology::create_or_update(txn, &id, &hardware_info).await?;
    ek_cert_verification_status::insert(
        txn.as_mut(),
        &Sha256::digest(TEST_TPM.ek_cert()),
        &ek.raw_serial_as_string(),
        true,
        None,
        ek.issuer().as_raw(),
        "",
        id,
    )
    .await?;
    Ok(id)
}

async fn store_quote(
    txn: &mut db::Transaction<'_>,
    id: MachineId,
    test_quote: TestQuote,
) -> eyre::Result<AttestQuoteRequest> {
    let TestQuote {
        ak_pub,
        credential,
        quote,
    } = test_quote;
    secret_ak_pub::insert(txn.as_mut(), &credential, &ak_pub).await?;
    Ok(AttestQuoteRequest {
        attestation: quote.message.into(),
        signature: quote.signature.into(),
        credential,
        pcr_values: quote.pcrs.into_iter().map(Vec::from).collect(),
        machine_id: Some(id),
        event_log: None,
    })
}

#[sqlx_test]
async fn quote_nonce_binds_the_single_use_challenge(pool: PgPool) -> eyre::Result<()> {
    let env = attestation_env(pool, true).await;
    let (test_quote, legacy_quote) = TEST_TPM.signed_quote_with_legacy_nonce(PCR_COUNT);
    let mut other_credential = test_quote.credential.clone();
    other_credential[0] ^= 1;

    let mut setup = env.db_txn().await;
    let id = create_quote_machine(&mut setup).await?;
    // Both challenges use the same AK, so signature verification succeeds with either one.
    secret_ak_pub::insert(setup.as_mut(), &other_credential, &test_quote.ak_pub).await?;
    let request = store_quote(&mut setup, id, test_quote).await?;
    approve_quote_pcr0(&mut setup, id, &request.pcr_values[0]).await?;
    setup.commit().await?;

    let legacy_request = AttestQuoteRequest {
        attestation: legacy_quote.message.into(),
        signature: legacy_quote.signature.into(),
        credential: request.credential.clone(),
        pcr_values: legacy_quote.pcrs.into_iter().map(Vec::from).collect(),
        machine_id: Some(id),
        event_log: None,
    };
    let request_for_other_challenge = AttestQuoteRequest {
        credential: other_credential.clone(),
        ..request.clone()
    };
    for (scenario, quote) in [
        ("legacy nonce", legacy_request),
        ("nonce for another challenge", request_for_other_challenge),
    ] {
        let error = env
            .api()
            .attest_quote(Request::new(quote))
            .await
            .unwrap_err();
        assert_eq!(error.code(), Code::Internal, "{scenario}");
        assert_eq!(
            error.message(),
            "attest quote error: TPM quote nonce does not match the attestation challenge",
            "{scenario}"
        );
    }

    let mut observer = env.db_txn().await;
    assert_eq!(
        db::measured_boot::report::get_all_for_machine_id(&mut observer, id)
            .await?
            .len(),
        1,
        "only the seeded PCR0 report should exist"
    );
    assert!(
        secret_ak_pub::get_by_secret(&mut observer, &other_credential)
            .await?
            .is_some()
    );
    observer.rollback().await?;

    let response = env
        .api()
        .attest_quote(Request::new(request.clone()))
        .await?
        .into_inner();
    assert!(response.success);
    assert!(response.machine_certificate.is_some());
    assert_quote_failure(
        &env,
        request,
        "no attestation key found for the provided credential",
    )
    .await;

    let mut observer = env.db_txn().await;
    assert_eq!(
        db::measured_boot::report::get_all_for_machine_id(&mut observer, id)
            .await?
            .len(),
        2,
        "the seeded report and one full quote report should exist"
    );
    observer.rollback().await?;
    Ok(())
}

#[sqlx_test]
async fn discovery_update_aborts_quote_without_consuming_approval(
    pool: PgPool,
) -> eyre::Result<()> {
    use ::measured_boot::records::MeasurementApprovedType;

    let env = attestation_env(pool, true).await;
    let mut setup = env.db_txn().await;
    let id = create_quote_machine(&mut setup).await?;
    let request = store_quote(&mut setup, id, TEST_TPM.signed_quote(PCR_COUNT)).await?;
    let trusted = TrustedMachineId::MachineId(id);
    let approval = insert_into_approved_machines(
        &mut setup,
        trusted,
        MeasurementApprovedType::Oneshot,
        None,
        None,
    )
    .await?;
    setup.commit().await?;

    let mut discovery = env.db_txn().await;
    db::machine_topology::update_firmware_version_by_machine_id(
        discovery.as_mut(),
        &id,
        "new-bmc",
        "new-bios",
    )
    .await?;
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        env.api().attest_quote(Request::new(request)),
    )
    .await
    .expect("quote waited for the topology writer")
    .unwrap_err();
    assert_eq!(error.code(), Code::Aborted);
    assert!(error.metadata().get("nico-error-code").is_some());
    discovery.commit().await?;

    let mut observer = env.db_txn().await;
    assert!(
        db::measured_boot::report::get_all_for_machine_id(&mut observer, id)
            .await?
            .is_empty()
    );
    assert!(
        db::measured_boot::journal::get_latest_for_machine_id(&mut observer, id)
            .await?
            .is_none()
    );
    assert_eq!(
        get_approval_for_machine_id(&mut *observer, trusted)
            .await?
            .unwrap()
            .approval_id,
        approval.approval_id
    );
    assert!(
        db::measured_boot::bundle::get_all(&mut observer)
            .await?
            .is_empty()
    );
    observer.rollback().await?;
    Ok(())
}

async fn prepare_quote(
    env: &TestHarness,
    test_quote: TestQuote,
) -> eyre::Result<AttestQuoteRequest> {
    let id = from_hardware_info(&quote_hardware_info())?;
    let mut txn = env.db_txn().await;
    let request = store_quote(&mut txn, id, test_quote).await?;
    txn.commit().await?;
    Ok(request)
}

async fn assert_quote_failure(env: &TestHarness, request: AttestQuoteRequest, detail: &str) {
    let error = env
        .api()
        .attest_quote(Request::new(request))
        .await
        .expect_err("API should reject the quote");
    assert_eq!(error.code(), Code::Internal);
    assert_eq!(error.message(), format!("attest quote error: {detail}"));
}

#[sqlx_test]
async fn test_verify_quote_no_secret_in_db_returns_error(pool: PgPool) -> eyre::Result<()> {
    let env = TestHarness::builder(pool).build().await;
    let mut request = prepare_quote(&env, TEST_TPM.signed_quote(PCR_COUNT)).await?;
    request.credential[3] ^= 1;
    assert_quote_failure(
        &env,
        request,
        "no attestation key found for the provided credential",
    )
    .await;
    Ok(())
}

#[cfg(target_os = "linux")]
#[sqlx_test]
async fn test_verify_quote_invalid_ak_pub_in_db_returns_error(pool: PgPool) -> eyre::Result<()> {
    let env = TestHarness::builder(pool).build().await;
    let mut test_quote = TEST_TPM.signed_quote(PCR_COUNT);
    test_quote.ak_pub.pop();
    let request = prepare_quote(&env, test_quote).await?;
    assert_quote_failure(
        &env,
        request,
        "could not unmarshal AK pub: response code not recognized",
    )
    .await;
    Ok(())
}

#[cfg(target_os = "linux")]
#[sqlx_test]
async fn test_verify_quote_cannot_unmarshall_attest_returns_error(
    pool: PgPool,
) -> eyre::Result<()> {
    let env = TestHarness::builder(pool).build().await;
    let mut request = prepare_quote(&env, TEST_TPM.signed_quote(PCR_COUNT)).await?;
    // Corrupt the attestation type following the four-byte magic value.
    request.attestation[5] = 54;
    assert_quote_failure(
        &env,
        request,
        "could not unmarshall attest struct: not currently used",
    )
    .await;
    Ok(())
}

#[cfg(target_os = "linux")]
#[sqlx_test]
async fn test_verify_quote_cannot_unmarshall_signature_returns_error(
    pool: PgPool,
) -> eyre::Result<()> {
    let env = TestHarness::builder(pool).build().await;
    let mut request = prepare_quote(&env, TEST_TPM.signed_quote(PCR_COUNT)).await?;
    // Keep the declared signature length but truncate the payload.
    request.signature.pop();
    assert_quote_failure(
        &env,
        request,
        "could not unmarshall signature struct: response code not recognized",
    )
    .await;
    Ok(())
}

#[cfg(target_os = "linux")]
#[sqlx_test]
async fn test_verify_quote_cannot_verify_signature_fails_returns_error(
    pool: PgPool,
) -> eyre::Result<()> {
    use tss_esapi::structures::Signature;
    use tss_esapi::traits::{Marshall, UnMarshall};

    let env = TestHarness::builder(pool).build().await;
    let mut request = prepare_quote(&env, TEST_TPM.signed_quote(PCR_COUNT)).await?;
    let Signature::RsaPss(signature) = Signature::unmarshall(&request.signature)? else {
        panic!("the fixture should generate an RSA-PSS signature");
    };
    request.signature = Signature::RsaSsa(signature).marshall()?;
    assert_quote_failure(&env, request, "unknown signature type").await;
    Ok(())
}

#[sqlx_test]
async fn test_verify_quote_signature_mismatch_returns_false(pool: PgPool) -> eyre::Result<()> {
    let env = TestHarness::builder(pool).build().await;
    let mut request = prepare_quote(&env, TEST_TPM.signed_quote(PCR_COUNT)).await?;
    *request.signature.last_mut().unwrap() ^= 1;
    assert_quote_failure(
        &env,
        request,
        "PCR signature invalid (see logs for full event log)",
    )
    .await;
    Ok(())
}

#[sqlx_test]
async fn test_verify_quote_pcr_hash_mismatch_returns_false(pool: PgPool) -> eyre::Result<()> {
    let env = TestHarness::builder(pool).build().await;
    let mut request = prepare_quote(&env, TEST_TPM.signed_quote(PCR_COUNT)).await?;
    request.pcr_values[0][3] ^= 1;
    assert_quote_failure(
        &env,
        request,
        "PCR hash does not match (see logs for full event log)",
    )
    .await;
    Ok(())
}

#[sqlx_test]
async fn test_verify_quote_signature_and_pcr_hash_mismatch_returns_false(
    pool: PgPool,
) -> eyre::Result<()> {
    let env = TestHarness::builder(pool).build().await;
    let mut request = prepare_quote(&env, TEST_TPM.signed_quote(PCR_COUNT)).await?;
    *request.signature.last_mut().unwrap() ^= 1;
    request.pcr_values[0][3] ^= 1;
    assert_quote_failure(
        &env,
        request,
        "PCR signature invalid and PCR hash mismatch (see logs for full event log)",
    )
    .await;
    Ok(())
}
