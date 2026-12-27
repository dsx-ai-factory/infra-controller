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

mod common;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use carbide_test_support::{Case, Outcome, check_cases_async, scenarios};
use common::fixtures::*;
use nras::{EarStatus, NrasError, VerifierClient, VerifierResponseJwt};
use serde_json::json;

#[tokio::test]
async fn verify_preserves_device_records_and_returns_a_signed_negative_ear() {
    let mut server = mockito::Server::new_async().await;
    let fixture = SignedEarFixture::new();
    let mut claims = ear_claims();
    claims["ear_status"] = json!("contraindicated");
    claims["submods"]["gpu_1"] = claims["submods"]["gpu_0"].clone();
    claims["submods"]["gpu_1"]["ear_status"] = json!("contraindicated");
    // An early appraisal failure may omit claims extracted from the evidence.
    for field in ["ear_attester_claims", "evidence_profile", "eat_nonce"] {
        claims["submods"]["gpu_1"]
            .as_object_mut()
            .unwrap()
            .remove(field);
    }
    claims["submods"]["gpu_1"]["ear_nvidia_error_details"] = json!({"reason": "test appraisal"});
    let token = fixture.sign(&claims, Some(KEY_ID));

    // Match the complete wire request, including both labels, encoding alphabets,
    // chain ordering and the smallest/largest permitted nonces.
    let record = |nonce: &[u8]| {
        json!({
            "__cmwc_t": "tag:nvidia.com,2026:evidence-item/v1",
            "evidence": ["application/vnd.nvidia.spdm-measurement-transcript", "-_8"],
            "certificate": ["application/vnd.nvidia.pem-cert-chain", URL_SAFE_NO_PAD.encode(CERTIFICATE_CHAIN)],
            "nonce": ["application/octet-stream", URL_SAFE_NO_PAD.encode(nonce)],
        })
    };
    let verify = server
        .mock("POST", "/v1/verify")
        .match_header("content-type", "application/cmw+json")
        .match_header("accept", "application/eat+jwt")
        .match_body(mockito::Matcher::Json(json!({
            "__cmwc_t": "tag:nvidia.com,2026:verifier-input/profiles/base/pre-1.0.0",
            "gpu_0": record(&[0xfb; 32]),
            "gpu_1": record(&[0xfd; 96]),
        })))
        .with_status(200)
        .with_header("content-type", "application/eat+jwt")
        .with_body(&token)
        .create_async()
        .await;
    let jwks = server
        .mock("GET", "/.well-known/jwks.json")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(&fixture.jwks)
        .create_async()
        .await;
    let config = nras::Config {
        // A trailing slash must not introduce a second slash before v1/verify.
        nras_url: format!("{}/", server.url()),
        nras_jwks_url: format!("{}/.well-known/jwks.json", server.url()),
        ..Default::default()
    };
    let instrumentation = carbide_instrument::Instrumentation::noop();
    let client = nras::NrasVerifierClient::new_with_config(&config, instrumentation.clone());
    let mut second_device = device("gpu_1");
    second_device.nonce = "fd".repeat(96);
    let response = client
        .attest(vec![device("gpu_0"), second_device])
        .await
        .unwrap();
    assert_eq!(response.as_ref(), token);
    let keystore = nras::NrasKeyStore::new_with_config(&config, &instrumentation)
        .await
        .unwrap();
    let parsed = response.validate_and_parse(&keystore, true, None).unwrap();

    // A negative appraisal is still a successfully validated EAR. Preserve the
    // structured claims instead of flattening nested values into strings.
    assert_eq!(parsed.ear_status, EarStatus::Contraindicated);
    assert_eq!(parsed.jti, "test-ear");
    assert_eq!(parsed.submods.len(), 2);
    assert_eq!(parsed.submods["gpu_0"].ear_status, EarStatus::Affirming);
    assert_eq!(
        parsed.submods["gpu_1"].ear_status,
        EarStatus::Contraindicated
    );
    assert!(parsed.eat_nonce.is_none());
    assert_eq!(
        parsed.submods["gpu_0"].evidence_profile,
        Some(json!("test-spdm-profile"))
    );
    assert_eq!(
        parsed.submods["gpu_0"].eat_nonce,
        Some(json!(URL_SAFE_NO_PAD.encode([0xfb; 32])))
    );
    assert_eq!(
        parsed.submods["gpu_0"].ear_attester_claims,
        Some(json!({"model": "test-gpu"}))
    );
    assert!(parsed.submods["gpu_1"].evidence_profile.is_none());
    assert!(parsed.submods["gpu_1"].eat_nonce.is_none());
    assert!(parsed.submods["gpu_1"].ear_attester_claims.is_none());
    assert_eq!(parsed.additional_claims["ear-extension"], "preserved");
    assert_eq!(
        parsed.ear_nvidia_inputs.additional_claims["input-extension"],
        true
    );
    assert_eq!(
        parsed.submods["gpu_0"].additional_claims["submodule-extension"],
        json!([1, 2])
    );
    assert_eq!(
        parsed.submods["gpu_1"].ear_nvidia_error_details,
        Some(json!({"reason": "test appraisal"}))
    );
    verify.assert_async().await;
    jwks.assert_async().await;
}

#[tokio::test]
async fn nras_comm_failure_returns_comm_err() {
    let client = nras::NrasVerifierClient::new_with_config(
        &nras::Config {
            nras_url: "invalidurl".to_string(),
            ..Default::default()
        },
        carbide_instrument::Instrumentation::noop(),
    );
    let error = client.attest(vec![device("gpu_0")]).await.unwrap_err();
    assert!(matches!(error, NrasError::Communication(_)));
}

#[tokio::test]
async fn nras_responses_check_status_and_compact_jwt_structure_without_exposing_the_body() {
    use carbide_test_support::Outcome::*;

    // Error bodies can contain attestation material. Exact errors prove that none is exposed.
    let sensitive_body = r#"{"errorCode":4,"message":"sensitive-evidence"}"#;
    let malformed = || {
        FailsWith(NrasError::InvalidResult {
            kind: nras::InvalidResultKind::Malformed,
            detail: "expected a compact JWT with three non-empty Base64url segments".to_string(),
        })
    };
    let cases = [
        (
            "client error",
            400,
            sensitive_body,
            FailsWith(NrasError::Communication(
                "NRAS returned status code 400 Bad Request".to_string(),
            )),
        ),
        (
            "service error",
            503,
            sensitive_body,
            FailsWith(NrasError::Communication(
                "NRAS returned status code 503 Service Unavailable".to_string(),
            )),
        ),
        ("empty body", 200, "", malformed()),
        ("JSON body", 200, sensitive_body, malformed()),
        ("missing segment", 200, "e30.e30", malformed()),
        ("extra segment", 200, "e30.e30.AA.AA", malformed()),
        ("empty header", 200, ".e30.AA", malformed()),
        ("empty payload", 200, "e30..AA", malformed()),
        ("empty signature", 200, "e30.e30.", malformed()),
        ("wrong alphabet", 200, "e30.e30.+w", malformed()),
        ("padding", 200, "e30=.e30.AA", malformed()),
        ("invalid encoded length", 200, "e30.A.AA", malformed()),
        // The caller owns signature and claim validation, even for a correctly shaped token.
        (
            "structure only",
            200,
            "e30.e30.-_8",
            Yields("e30.e30.-_8".to_string()),
        ),
    ];
    check_cases_async(
        cases
            .into_iter()
            .map(|(scenario, status, body, expect)| Case {
                scenario,
                input: (status, body),
                expect,
            }),
        |(status, body)| async move {
            let mut server = mockito::Server::new_async().await;
            let response = server
                .mock("POST", "/v1/verify")
                .with_status(status)
                .with_body(body)
                .create_async()
                .await;
            let client = nras::NrasVerifierClient::new_with_config(
                &nras::Config {
                    nras_url: server.url(),
                    ..Default::default()
                },
                carbide_instrument::Instrumentation::noop(),
            );
            let result = client
                .attest(vec![device("gpu_0")])
                .await
                .map(|response| response.as_ref().to_string());
            response.assert_async().await;
            result
        },
    )
    .await;
}

#[tokio::test]
async fn malformed_collections_fail_before_http() {
    let client = nras::NrasVerifierClient::new_with_config(
        &nras::Config {
            nras_url: "invalidurl".to_string(),
            ..Default::default()
        },
        carbide_instrument::Instrumentation::noop(),
    );
    let changed = |field: &str, value: &str| {
        let mut input = device("gpu_0");
        match field {
            "evidence" => input.evidence = value.to_string(),
            "certificate" => input.certificate = value.to_string(),
            "nonce" => input.nonce = value.to_string(),
            _ => unreachable!(),
        }
        vec![input]
    };
    // Distinguish label collisions from encoding errors. The invalid URL exposes
    // any case that unexpectedly reaches the HTTP request.
    let cases = [
        ("empty collection", vec![], "Serde"),
        (
            "duplicate labels",
            vec![device("gpu_0"), device("gpu_0")],
            "Bmc",
        ),
        ("reserved profile label", vec![device("__cmwc_t")], "Bmc"),
        ("reserved nonce label", vec![device("nonce")], "Bmc"),
        (
            "reserved appraisal settings label",
            vec![device("appraisal-settings")],
            "Bmc",
        ),
        ("malformed evidence", changed("evidence", "!"), "Bmc"),
        ("malformed certificate", changed("certificate", "!"), "Bmc"),
        ("odd hex length", changed("nonce", "a"), "Serde"),
        ("non-ASCII hex", changed("nonce", "é"), "Serde"),
        (
            "nonce below minimum",
            changed("nonce", &"fb".repeat(31)),
            "Serde",
        ),
        (
            "nonce above maximum",
            changed("nonce", &"fb".repeat(97)),
            "Serde",
        ),
    ];
    check_cases_async(
        cases.into_iter().map(|(scenario, input, error_kind)| Case {
            scenario,
            input,
            expect: Outcome::FailsWith(error_kind),
        }),
        |input| async {
            client
                .attest(input)
                .await
                .map(drop)
                .map_err(|error| match error {
                    NrasError::Bmc(_) => "Bmc",
                    NrasError::Serde(_) => "Serde",
                    _ => "unexpected error kind",
                })
        },
    )
    .await;
}

#[test]
fn signed_ear_validation_checks_structure_keys_signature_and_times() {
    use carbide_test_support::Outcome::*;

    let fixture = SignedEarFixture::new();
    let claims = ear_claims();
    let token = fixture.sign(&claims, Some(KEY_ID));
    let mut expired = claims.clone();
    expired["exp"] = json!(jsonwebtoken::get_current_timestamp() - 3600);
    let mut future = claims.clone();
    future["nbf"] = json!(jsonwebtoken::get_current_timestamp() + 3600);
    let mut missing_claim = claims.clone();
    missing_claim.as_object_mut().unwrap().remove("iss");
    let mut malformed_submod = claims.clone();
    malformed_submod["submods"]["gpu_0"]["ear_status"] = json!(42);
    let mut unknown_overall = claims.clone();
    unknown_overall["ear_status"] = json!("unexpected-overall");
    let mut unknown_submod = claims.clone();
    unknown_submod["submods"]["gpu_0"]["ear_status"] = json!("unexpected-device");
    let mut expired_unknown = unknown_overall.clone();
    expired_unknown["exp"] = expired["exp"].clone();
    let mut warning = claims.clone();
    warning["ear_status"] = json!("warning");
    warning["submods"]["gpu_0"]["ear_status"] = json!("warning");
    let other_key = SignedEarFixture::new();

    // Preserve unknown verdicts for policy rejection, while still requiring valid
    // signatures and times before exposing any appraisal to the caller.
    scenarios!(run = |(token, validate_expiry): (String, bool)| {
        VerifierResponseJwt::from(token).validate_and_parse(&fixture, validate_expiry, None)
            .map(|parsed| (parsed.ear_status, parsed.submods["gpu_0"].ear_status.clone()))
            .map_err(drop)
    };
        "valid signed results" {
            (token, true) => Yields((EarStatus::Affirming, EarStatus::Affirming)),
            (fixture.sign(&warning, Some(KEY_ID)), true) => Yields((EarStatus::Warning, EarStatus::Warning)),
            (fixture.sign(&expired, Some(KEY_ID)), false) => Yields((EarStatus::Affirming, EarStatus::Affirming)),
            (fixture.sign(&unknown_overall, Some(KEY_ID)), true) => Yields((EarStatus::Unknown("unexpected-overall".to_string()), EarStatus::Affirming)),
            (fixture.sign(&unknown_submod, Some(KEY_ID)), true) => Yields((EarStatus::Affirming, EarStatus::Unknown("unexpected-device".to_string()))),
        }
        "invalid JWTs and claims" {
            ("malformed-token".to_string(), true) => Fails,
            (fixture.sign(&claims, None), true) => Fails,
            (fixture.sign(&claims, Some("unknown-key")), true) => Fails,
            (other_key.sign(&unknown_overall, Some(KEY_ID)), true) => Fails,
            (fixture.sign(&missing_claim, Some(KEY_ID)), true) => Fails,
            (fixture.sign(&malformed_submod, Some(KEY_ID)), true) => Fails,
            (fixture.sign(&expired_unknown, Some(KEY_ID)), true) => Fails,
            (fixture.sign(&future, Some(KEY_ID)), false) => Fails,
        }
    );
}

#[test]
fn signed_ear_validation_failures_name_why_the_result_cannot_be_trusted() {
    use carbide_test_support::Outcome::*;
    use nras::InvalidResultKind::*;

    let fixture = SignedEarFixture::new();
    let claims = ear_claims();
    let mut expired = claims.clone();
    expired["exp"] = json!(jsonwebtoken::get_current_timestamp() - 3600);
    let mut no_expiry = claims.clone();
    no_expiry.as_object_mut().unwrap().remove("exp");
    let mut future = claims.clone();
    future["nbf"] = json!(jsonwebtoken::get_current_timestamp() + 3600);
    let mut malformed_submod = claims.clone();
    malformed_submod["submods"]["gpu_0"]["ear_status"] = json!(42);
    let issuer = claims["iss"].as_str().unwrap();

    scenarios!(run = |(token, issuer): (String, Option<&str>)| {
        VerifierResponseJwt::from(token)
            .validate_and_parse(&fixture, true, issuer)
            .map(drop)
            .map_err(|error| match error {
                NrasError::InvalidResult { kind, .. } => Some(kind),
                _ => None,
            })
    };
        "the configured issuer" {
            (fixture.sign(&claims, Some(KEY_ID)), Some(issuer)) => Yields(()),
            (fixture.sign(&claims, Some(KEY_ID)), Some("https://other.example.test")) => FailsWith(Some(IssuerMismatch)),
        }
        "times" {
            (fixture.sign(&expired, Some(KEY_ID)), None) => FailsWith(Some(Expired)),
            (fixture.sign(&future, Some(KEY_ID)), None) => FailsWith(Some(Expired)),
        }
        "signature and key" {
            (SignedEarFixture::new().sign(&claims, Some(KEY_ID)), None) => FailsWith(Some(SignatureInvalid)),
            (fixture.sign(&claims, Some("unknown-key")), None) => FailsWith(Some(SignatureInvalid)),
            (fixture.sign(&claims, None), None) => FailsWith(Some(SignatureInvalid)),
        }
        "unreadable results" {
            ("malformed-token".to_string(), None) => FailsWith(Some(Malformed)),
            (fixture.sign(&malformed_submod, Some(KEY_ID)), None) => FailsWith(Some(Malformed)),
            (fixture.sign(&no_expiry, Some(KEY_ID)), None) => FailsWith(Some(Malformed)),
        }
    );
}

#[tokio::test]
async fn coordinate_only_jwks_verifies_a_signed_ear() {
    let mut server = mockito::Server::new_async().await;
    let fixture = SignedEarFixture::new();
    let mut jwks: serde_json::Value = serde_json::from_str(&fixture.jwks).unwrap();
    jwks["keys"][0].as_object_mut().unwrap().remove("x5c");
    let response = server
        .mock("GET", "/keystore")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(jwks.to_string())
        .create_async()
        .await;
    let keystore = nras::NrasKeyStore::new_with_config(
        &nras::Config {
            nras_jwks_url: format!("{}/keystore", server.url()),
            ..Default::default()
        },
        &carbide_instrument::Instrumentation::noop(),
    )
    .await
    .expect("load coordinate-only key");
    let claims = ear_claims();
    let parsed = VerifierResponseJwt::from(fixture.sign(&claims, Some(KEY_ID)))
        .validate_and_parse(&keystore, true, None)
        .expect("verify ES384 signature from JWK coordinates");
    assert_eq!(parsed.jti, claims["jti"].as_str().unwrap());
    assert_eq!(parsed.ear_status, EarStatus::Affirming);
    response.assert_async().await;
}

#[tokio::test]
async fn keystore_reports_transport_http_and_decoding_failures() {
    let mut server = mockito::Server::new_async().await;
    for (scenario, status, body, expected_kind) in [
        ("HTTP error", 503, "", "communication"),
        ("malformed JSON", 200, "not-json", "serde"),
        (
            "malformed EC key",
            200,
            r#"{"keys":[{"kty":"EC","kid":"broken","x5c":["invalid"]}]}"#,
            "jwk",
        ),
    ] {
        let response = server
            .mock("GET", "/keystore")
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;
        let url = format!("{}/keystore", server.url());
        let result = nras::NrasKeyStore::new_with_config(
            &nras::Config {
                nras_jwks_url: url,
                ..Default::default()
            },
            &carbide_instrument::Instrumentation::noop(),
        )
        .await;
        let kind = match result.unwrap_err() {
            NrasError::Communication(_) => "communication",
            NrasError::Serde(_) => "serde",
            NrasError::Jwk(_) => "jwk",
            other => panic!("{scenario}: unexpected error {other:?}"),
        };
        assert_eq!(kind, expected_kind, "{scenario}");
        response.assert_async().await;
        response.remove_async().await;
    }
}
