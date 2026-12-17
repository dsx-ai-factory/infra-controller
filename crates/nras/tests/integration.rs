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

use std::collections as stdcol;

use common::fixtures::*;
use common::{mock_keystore as mks, mock_server as ms};
use nras::{DeviceAttestationInfo, NrasError, VerifierClient};

// --> NrasVerifierClient <--
#[tokio::test]
async fn nras_comm_failure_returns_comm_err() {
    // set up - do nothing
    let config = nras::Config {
        nras_url: "invalidurl".to_string(),
        nras_gpu_url_suffix: "invalid_urls_suffix".to_string(),
        nras_jwks_url: "invalid_jwks_url".to_string(),
        validate_jwt_expiry: false,
    };
    // execute
    let client = nras::NrasVerifierClient::new_with_config(
        &config,
        carbide_instrument::Instrumentation::noop(),
    );
    let device_att_info: DeviceAttestationInfo = Default::default();

    let actual_err = client
        .attest_gpu(&device_att_info)
        .await
        .expect_err("Expected NrasError to be returned");

    // verify
    assert!(matches!(actual_err, NrasError::Communication(_)));
}

#[tokio::test]
async fn nras_response_parsing_failure_returns_parsing_err() {
    // set up - create mockito http server
    let mut server = ms::create_mock_http_server().await;
    let url = ms::add_mock(
        &mut server,
        "/client",
        MALFORMED_VERIFIER_RESPONSE,
        &ms::Method::Post,
        200,
    );

    let config = nras::Config {
        nras_url: url,
        nras_gpu_url_suffix: String::new(),
        nras_jwks_url: String::new(),
        validate_jwt_expiry: false,
    };

    // execute
    let client = nras::NrasVerifierClient::new_with_config(
        &config,
        carbide_instrument::Instrumentation::noop(),
    );
    let device_att_info: DeviceAttestationInfo = Default::default();

    let actual_err = client
        .attest_gpu(&device_att_info)
        .await
        .expect_err("Expected NrasError to be returned");

    // verify
    assert!(matches!(actual_err, NrasError::Serde(_)));
}

#[tokio::test]
async fn nras_response_not_200_returns_comm_error() {
    let mut server = ms::create_mock_http_server().await;
    let url = ms::add_mock(&mut server, "/client", "", &ms::Method::Post, 404);

    let config = nras::Config {
        nras_url: url,
        nras_gpu_url_suffix: String::new(),
        nras_jwks_url: String::new(),
        validate_jwt_expiry: false,
    };

    // execute
    let client = nras::NrasVerifierClient::new_with_config(
        &config,
        carbide_instrument::Instrumentation::noop(),
    );
    let device_att_info: DeviceAttestationInfo = Default::default();

    let actual_err = client
        .attest_gpu(&device_att_info)
        .await
        .expect_err("Expected NrasError to be returned");

    // verify
    assert!(matches!(actual_err, NrasError::Communication(_)));
}

// --> NrasKeyStore <--
#[tokio::test]
async fn keystore_comm_failure_returns_comm_error() {
    // set up
    let mut server = ms::create_mock_http_server().await;
    let url = ms::add_mock(&mut server, "/keystore", "", &ms::Method::Post, 404);

    let config = nras::Config {
        nras_url: String::new(),
        nras_gpu_url_suffix: String::new(),
        nras_jwks_url: url,
        validate_jwt_expiry: false,
    };

    // execute
    let actual_err =
        nras::NrasKeyStore::new_with_config(&config, &carbide_instrument::Instrumentation::noop())
            .await
            .expect_err("Expected NrasError to be returned");

    // verify
    assert!(matches!(actual_err, NrasError::Communication(_)));
}

#[tokio::test]
async fn keystore_status_code_not_200_returns_comm_error() {
    // set up
    let mut server = ms::create_mock_http_server().await;
    let url = ms::add_mock(
        &mut server,
        "/keystore",
        GOOD_JWKS_RESPONSE,
        &ms::Method::Get,
        500,
    );

    let config = nras::Config {
        nras_url: String::new(),
        nras_gpu_url_suffix: String::new(),
        nras_jwks_url: url,
        validate_jwt_expiry: false,
    };

    // execute
    let actual_err =
        nras::NrasKeyStore::new_with_config(&config, &carbide_instrument::Instrumentation::noop())
            .await
            .expect_err("Expected NrasError to be returned");

    // verify
    assert!(matches!(actual_err, NrasError::Communication(_)));
}

#[tokio::test]
async fn keystore_parsing_error_returns_jwk_err() {
    // set up
    let mut server = ms::create_mock_http_server().await;
    let url = ms::add_mock(
        &mut server,
        "/keystore",
        MALFORMED_JWK_RESPONSE,
        &ms::Method::Get,
        200,
    );

    let config = nras::Config {
        nras_url: String::new(),
        nras_gpu_url_suffix: String::new(),
        nras_jwks_url: url,
        validate_jwt_expiry: false,
    };

    // execute
    let actual_err =
        nras::NrasKeyStore::new_with_config(&config, &carbide_instrument::Instrumentation::noop())
            .await
            .expect_err("Expected NrasError to be returned");

    // verify
    assert!(matches!(actual_err, NrasError::Jwk(_)));
}

// --> parser <--
#[test]
fn parser_rejects_invalid_signatures_and_expired_tokens() {
    let tamper_signature = |token: &str| {
        let start = token.rfind('.').expect("JWT signature separator") + 1;
        let mut bytes = token.as_bytes().to_vec();
        bytes[start] = if bytes[start] == b'A' { b'B' } else { b'A' };
        String::from_utf8(bytes).expect("JWT remains ASCII")
    };
    let invalid_overall = tamper_signature(GOOD_JWT);
    let invalid_device = tamper_signature(GOOD_DEVICES_JWT);
    let keystore = mks::MockKeyStore::new_with_key(JWK_X, JWK_Y);

    for (name, overall, device, validate_expiry, expected) in [
        (
            "overall signature",
            invalid_overall.as_str(),
            GOOD_DEVICES_JWT,
            false,
            "InvalidSignature",
        ),
        (
            "device signature",
            GOOD_JWT,
            invalid_device.as_str(),
            false,
            "InvalidSignature",
        ),
        (
            "expired signed token",
            GOOD_JWT,
            GOOD_DEVICES_JWT,
            nras::Config::default().validate_jwt_expiry,
            "ExpiredSignature",
        ),
    ] {
        let config = nras::Config {
            validate_jwt_expiry: validate_expiry,
            ..Default::default()
        };
        let outcome = nras::RawAttestationOutcome {
            overall_outcome: ("JWT".to_string(), overall.to_string()),
            devices_outcome: stdcol::HashMap::from([("GPU-0".to_string(), device.to_string())]),
        };
        let error = nras::Parser::new_with_config(&config)
            .parse_attestation_outcome(&outcome, &keystore)
            .expect_err(name);
        assert!(
            matches!(&error, NrasError::Jwt(message) if message.ends_with(expected)),
            "{name}: expected {expected}, got {error:?}"
        );
    }
}

#[test]
fn parser_malformed_jwt_returns_jwt_error() {
    // set up
    let mock_keystore = mks::MockKeyStore::new_with_key(JWK_X, JWK_Y);

    let raw_outcome = nras::RawAttestationOutcome {
        overall_outcome: ("JWT".to_string(), MALFORMED_JWT.to_string()),
        devices_outcome: stdcol::HashMap::from([(
            "GPU-0".to_string(),
            GOOD_DEVICES_JWT.to_string(),
        )]),
    };

    let config = nras::Config {
        validate_jwt_expiry: false,
        ..Default::default()
    };

    let parser = nras::Parser::new_with_config(&config);

    // execute

    let actual_err = parser
        .parse_attestation_outcome(&raw_outcome, &mock_keystore)
        .expect_err("Expected NrasError to be returned");

    // verify
    assert!(matches!(actual_err, NrasError::Jwt(_)));
}

#[test]
fn parser_malformed_devices_jwt_returns_jwt_error() {
    // set up
    let mock_keystore = mks::MockKeyStore::new_with_key(JWK_X, JWK_Y);

    let raw_outcome = nras::RawAttestationOutcome {
        overall_outcome: ("JWT".to_string(), GOOD_JWT.to_string()),
        devices_outcome: stdcol::HashMap::from([(
            "GPU-0".to_string(),
            MALFORMED_DEVICES_JWT.to_string(),
        )]),
    };

    let config = nras::Config {
        validate_jwt_expiry: false,
        ..Default::default()
    };

    let parser = nras::Parser::new_with_config(&config);

    // execute

    let actual_err = parser
        .parse_attestation_outcome(&raw_outcome, &mock_keystore)
        .expect_err("Expected NrasError to be returned");

    // verify
    assert!(matches!(actual_err, NrasError::Jwt(_)));
}

#[test]
fn parser_decoding_key_not_found_returns_decoding_key_error() {
    // set up
    let mock_keystore = mks::MockKeyStore::new_with_no_key();

    let raw_outcome = nras::RawAttestationOutcome {
        overall_outcome: ("JWT".to_string(), GOOD_JWT.to_string()),
        devices_outcome: stdcol::HashMap::from([(
            "GPU-0".to_string(),
            GOOD_DEVICES_JWT.to_string(),
        )]),
    };

    let config = nras::Config {
        validate_jwt_expiry: false,
        ..Default::default()
    };

    let parser = nras::Parser::new_with_config(&config);

    // execute
    let actual_err = parser
        .parse_attestation_outcome(&raw_outcome, &mock_keystore)
        .expect_err("Expected NrasError to be returned");

    // verify
    assert!(matches!(actual_err, NrasError::DecodingKeyNotFound(_)));
}

#[test]
fn parser_submod_has_missing_device_returns_verifier_error() {
    // set up
    let mock_keystore = mks::MockKeyStore::new_with_key(JWK_X, JWK_Y);

    let raw_outcome = nras::RawAttestationOutcome {
        overall_outcome: ("JWT".to_string(), GOOD_JWT.to_string()),
        devices_outcome: stdcol::HashMap::from([(
            "GPU-1".to_string(),
            GOOD_DEVICES_JWT.to_string(),
        )]),
    };

    let config = nras::Config {
        validate_jwt_expiry: false,
        ..Default::default()
    };

    let parser = nras::Parser::new_with_config(&config);

    // execute

    let actual_err = parser
        .parse_attestation_outcome(&raw_outcome, &mock_keystore)
        .expect_err("Expected NrasError to be returned");

    // verify
    assert!(matches!(actual_err, NrasError::ParsingVerifierResponse(_)));
}

#[tokio::test]
async fn happy_path_one_gpu_returns_processed_attestation_outcome() {
    // set up - create mockito http server
    let mut server = ms::create_mock_http_server().await;
    let url_client = ms::add_mock(
        &mut server,
        "/client",
        GOOD_VERIFIER_RESPONSE,
        &ms::Method::Post,
        200,
    );
    let url_keystore = ms::add_mock(
        &mut server,
        "/keystore",
        GOOD_JWKS_RESPONSE,
        &ms::Method::Get,
        200,
    );

    let config = nras::Config {
        nras_url: url_client,
        nras_gpu_url_suffix: String::new(),
        nras_jwks_url: url_keystore,
        validate_jwt_expiry: false,
    };

    let client = nras::NrasVerifierClient::new_with_config(
        &config,
        carbide_instrument::Instrumentation::noop(),
    );

    let keystore =
        nras::NrasKeyStore::new_with_config(&config, &carbide_instrument::Instrumentation::noop())
            .await
            .expect("Unexpected error creating KeyStore");

    let device_att_info: DeviceAttestationInfo = Default::default();

    let parser = nras::Parser::new_with_config(&config);

    // execute
    let raw_outcome = client
        .attest_gpu(&device_att_info)
        .await
        .expect("Unexpected error attesting GPU");

    let parsed_outcome = parser
        .parse_attestation_outcome(&raw_outcome, &keystore)
        .expect("Unexpected error parsing raw attestation outcome");

    // verify
    assert!(parsed_outcome.attestation_passed);
}

/// Removing `x5c` forces both signed fixture tokens to use the JWK coordinates.
/// Their historical expiry is ignored; signature verification still runs.
#[tokio::test]
async fn coordinate_only_jwks_verifies_signed_attestation() {
    let mut server = mockito::Server::new_async().await;
    let mut jwks: serde_json::Value = serde_json::from_str(GOOD_JWKS_RESPONSE).unwrap();
    assert_eq!(jwks["keys"].as_array().unwrap().len(), 1);
    jwks["keys"][0]
        .as_object_mut()
        .unwrap()
        .remove("x5c")
        .expect("fixture includes a certificate chain");
    let response = server
        .mock("GET", "/keystore")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(jwks.to_string())
        .create_async()
        .await;
    let config = nras::Config {
        nras_jwks_url: format!("{}/keystore", server.url()),
        validate_jwt_expiry: false,
        ..Default::default()
    };
    let keystore =
        nras::NrasKeyStore::new_with_config(&config, &carbide_instrument::Instrumentation::noop())
            .await
            .expect("load coordinate-only key");
    let raw_outcome = nras::RawAttestationOutcome {
        overall_outcome: ("JWT".to_string(), GOOD_JWT.to_string()),
        devices_outcome: stdcol::HashMap::from([(
            "GPU-0".to_string(),
            GOOD_DEVICES_JWT.to_string(),
        )]),
    };

    let parsed = nras::Parser::new_with_config(&config)
        .parse_attestation_outcome(&raw_outcome, &keystore)
        .expect("verify ES384 signatures from JWK coordinates");

    assert!(parsed.attestation_passed);
    assert_eq!(parsed.devices["GPU-0"]["ueid"], "0x1234567890ABCDEF");
    response.assert_async().await;
}
