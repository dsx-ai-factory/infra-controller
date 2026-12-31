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

//! Measured boot fixtures shared by Core and its in-process API tests.

use std::sync::LazyLock;

use rpc::machine_discovery::AttestKeyInfo;
use rustls_pki_types::CertificateDer;
use tpm_mock::{AttestationContext, LabCa, Tpm};

/// A stable identity for tests that register a host and then rediscover it.
pub static TEST_TPM: LazyLock<TestTpm> = LazyLock::new(|| TestTpm::new("test-host"));

/// An independent issuer and host for key and certificate mismatch tests.
pub static OTHER_TPM: LazyLock<TestTpm> = LazyLock::new(|| TestTpm::new("other-host"));

/// A simulated host with a matching lab CA, EK certificate and public key.
pub struct TestTpm {
    ca: CertificateDer<'static>,
    ek: CertificateDer<'static>,
    tpm: Tpm,
    discovery_keys: AttestKeyInfo,
}

impl TestTpm {
    fn new(host: &str) -> Self {
        let ca = LabCa::generate().expect("generate test CA");
        let tpm = Tpm::new(ca.issue_ek(host).expect("issue test EK"));
        // Discovery-only callers never activate a credential. Reuse their public
        // fields so routine host setup does not generate an RSA key per request.
        let attestation = tpm.begin_attestation("firmware", 1).unwrap();
        Self {
            ca: ca.certificate_der().into_owned(),
            ek: attestation.ek_certificate_der().into_owned(),
            tpm,
            discovery_keys: AttestKeyInfo {
                ek_pub: attestation.ek_public().to_vec(),
                ak_pub: attestation.ak_public().to_vec(),
                ak_name: attestation.ak_name().as_ref().to_vec(),
            },
        }
    }

    /// DER certificate of the issuing lab CA.
    pub fn ca_cert(&self) -> &[u8] {
        self.ca.as_ref()
    }

    /// DER certificate of the host's endorsement key.
    pub fn ek_cert(&self) -> &[u8] {
        self.ek.as_ref()
    }

    /// Public fields for a discovery request that stops before activation.
    pub fn key_info(&self) -> AttestKeyInfo {
        self.discovery_keys.clone()
    }

    /// Start a new enrollment with its own AK and the requested PCR bank.
    pub fn attestation(&self, pcr_count: u8) -> AttestationContext {
        self.tpm.begin_attestation("firmware", pcr_count).unwrap()
    }

    /// Sign a quote with the nonce derived from its activated credential.
    #[cfg(feature = "linux-build")]
    pub fn signed_quote(&self, pcr_count: u8) -> TestQuote {
        self.with_signed_quote(pcr_count, |quote, _| quote)
    }

    /// Sign a challenge-bound quote and a quote using the legacy qualification
    /// with the same activated credential and AK.
    #[cfg(feature = "linux-build")]
    pub fn signed_quote_with_legacy_nonce(&self, pcr_count: u8) -> (TestQuote, tpm_mock::Quote) {
        self.with_signed_quote(pcr_count, |quote, activated| {
            // Scout used this fixed qualification before deriving a nonce from the credential.
            let legacy_quote = activated.quote(&[0xff; 16]).unwrap();
            (quote, legacy_quote)
        })
    }

    #[cfg(feature = "linux-build")]
    fn with_signed_quote<T>(
        &self,
        pcr_count: u8,
        finish: impl FnOnce(TestQuote, &mut tpm_mock::ActivatedAttestation<'_>) -> T,
    ) -> T {
        use model::hardware_info::TpmEkCertificate;
        use sha2::{Digest, Sha256};

        use crate::attestation::linux_build::do_compare_pub_key_against_cert;

        let mut attestation = self.attestation(pcr_count);
        let ek_cert = TpmEkCertificate::from(self.ek_cert().to_vec());
        let (matches, ek) =
            do_compare_pub_key_against_cert(&ek_cert, attestation.ek_public()).unwrap();
        assert!(matches);
        let secret = rand::random::<[u8; ::tpm::CREDENTIAL_SIZE]>();
        let (blob, seed) = crate::attestation::cli_make_cred(
            ek,
            &attestation.ak_name().as_ref().to_vec(),
            &secret,
        )
        .unwrap();
        let ak_pub = attestation.ak_public().to_vec();
        let mut activated = attestation.activate(&blob, &seed).unwrap();
        assert_eq!(activated.credential(), &secret);
        // Derive the nonce independently so a change to Core's quote_nonce cannot
        // silently change both sides of the verification tests.
        let nonce = Sha256::digest(activated.credential());
        let signed_quote = TestQuote {
            ak_pub,
            credential: activated.credential().to_vec(),
            quote: activated.quote(&nonce).unwrap(),
        };
        finish(signed_quote, &mut activated)
    }
}

/// A signed quote and the challenge record expected by the verifier.
#[cfg(feature = "linux-build")]
pub struct TestQuote {
    /// Marshalled public area of the key that signed this quote.
    pub ak_pub: Vec<u8>,
    /// Credential activated with the endorsement key and the signing key's Name.
    pub credential: Vec<u8>,
    /// Signed attestation, TPM signature and corresponding PCR values.
    pub quote: tpm_mock::Quote,
}
