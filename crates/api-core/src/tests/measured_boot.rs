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
    use carbide_test_support::{Check, check_values};
    use model::hardware_info::TpmEkCertificate;
    use tpm::Rsa2048Block;
    use tss_esapi::abstraction::{AsymmetricAlgorithmSelection, ek};
    use tss_esapi::interface_types::ecc::EccCurve;
    use tss_esapi::structures::{Public, PublicKeyRsa, Signature};
    use tss_esapi::traits::{Marshall, UnMarshall};

    use crate::CarbideError::{AttestBindKeyError, AttestQuoteError};
    use crate::attestation::linux_build::do_compare_pub_key_against_cert;
    use crate::attestation::{parse_attestation, verify_pcr_hash, verify_signature};
    use crate::test_support::tpm::{OTHER_TPM, TEST_TPM, TestQuote};

    fn ek_certificate() -> TpmEkCertificate {
        TpmEkCertificate::from(TEST_TPM.ek_cert().to_vec())
    }

    fn ecc_public_area() -> Vec<u8> {
        ek::create_ek_public_from_default_template_2(
            AsymmetricAlgorithmSelection::Ecc(EccCurve::NistP256),
            None,
        )
        .unwrap()
        .marshall()
        .unwrap()
    }

    fn rsa_public_area_with_modulus(public_area: &[u8], modulus: Vec<u8>) -> Vec<u8> {
        let mut public = Public::unmarshall(public_area).unwrap();
        let Public::Rsa { unique, .. } = &mut public else {
            panic!("expected an RSA public area");
        };
        *unique = PublicKeyRsa::try_from(modulus).unwrap();
        public.marshall().unwrap()
    }

    #[test]
    fn test_compare_pub_key_against_cert_corrupt_ek_pub_returns_error() {
        let mut ek_pub = TEST_TPM.key_info().ek_pub;
        // Truncate the modulus while retaining the original TPM2B length.
        ek_pub.pop();

        let result = do_compare_pub_key_against_cert(&ek_certificate(), &ek_pub);
        let Err(AttestBindKeyError(detail)) = result else {
            panic!("unexpected key validation result: {result:?}");
        };
        assert_eq!(
            detail,
            "could not unmarshall EK: response code not recognized"
        );
    }

    #[test]
    fn test_compare_pub_key_against_cert_ek_pub_not_rsa_returns_error() {
        let result = do_compare_pub_key_against_cert(&ek_certificate(), &ecc_public_area());
        let Err(AttestBindKeyError(detail)) = result else {
            panic!("unexpected key validation result: {result:?}");
        };
        assert_eq!(detail, "EK pub is not in RSA format");
    }

    #[test]
    fn test_compare_pub_key_against_cert_invalid_modulus_returns_error() {
        let ek_cert = ek_certificate();
        let ek_pub = TEST_TPM.key_info().ek_pub;

        check_values(
            [
                Check {
                    scenario: "a 2048-bit even modulus reaches the parity check",
                    input: vec![0x80; Rsa2048Block::size()],
                    expect: "could not create RsaPublicKey from TPM's EK pub: invalid modulus"
                        .to_string(),
                },
                Check {
                    scenario: "an odd 512-bit modulus is too small",
                    input: vec![0x81; 64],
                    expect: "could not create RsaPublicKey from TPM's EK pub: modulus too small"
                        .to_string(),
                },
            ],
            |modulus| {
                let public_area = rsa_public_area_with_modulus(&ek_pub, modulus);
                match do_compare_pub_key_against_cert(&ek_cert, &public_area) {
                    Err(AttestBindKeyError(detail)) => detail,
                    result => panic!("unexpected key validation result: {result:?}"),
                }
            },
        );
    }

    #[test]
    fn test_compare_pub_key_against_cert_invalid_cert_returns_error() {
        let cert = TEST_TPM.ek_cert();
        let truncated_cert = TpmEkCertificate::from(cert[..cert.len() - 1].to_vec());
        let ek_pub = TEST_TPM.key_info().ek_pub;

        let result = do_compare_pub_key_against_cert(&truncated_cert, &ek_pub);
        let Err(AttestBindKeyError(detail)) = result else {
            panic!("unexpected certificate validation result: {result:?}");
        };
        assert!(
            detail.starts_with("could not unmarshall EK cert: "),
            "{detail}"
        );
    }

    #[test]
    fn test_compare_pub_key_against_cert_different_cert_returns_false() {
        let other_ek_pub = OTHER_TPM.key_info().ek_pub;
        let (matches, _) =
            do_compare_pub_key_against_cert(&ek_certificate(), &other_ek_pub).unwrap();
        assert!(!matches);
    }

    #[test]
    fn test_compare_pub_key_against_cert_success_returns_true() {
        let ek_pub = TEST_TPM.key_info().ek_pub;
        let (matches, _) = do_compare_pub_key_against_cert(&ek_certificate(), &ek_pub).unwrap();
        assert!(matches);
    }

    #[test]
    fn test_cli_make_cred_success_returns_cred_and_secret() {
        use rsa::PublicKey as RsaPublicKey;
        use rsa::pkcs1::{DecodeRsaPublicKey, EncodeRsaPublicKey};

        use crate::attestation::cli_make_cred;

        let key_info = TEST_TPM.key_info();
        let (matches, ek_pub) =
            do_compare_pub_key_against_cert(&ek_certificate(), &key_info.ek_pub).unwrap();
        assert!(matches);
        let der = ek_pub.to_pkcs1_der().unwrap();
        assert_eq!(
            RsaPublicKey::from_pkcs1_der(der.as_bytes()).unwrap(),
            ek_pub
        );

        let (credential, secret) = cli_make_cred(ek_pub, &key_info.ak_name, b"test challenge")
            .expect("generate TPM credential");
        assert_eq!(credential.len(), 50);
        assert_eq!(secret.len(), Rsa2048Block::size());
    }

    #[test]
    fn test_verify_signature_ak_pub_not_rsa_returns_error() {
        let TestQuote { quote, .. } = TEST_TPM.signed_quote(2);
        let result = verify_signature(
            &ecc_public_area(),
            quote.message.as_ref(),
            quote.signature.as_ref(),
        );
        let Err(AttestQuoteError(detail)) = result else {
            panic!("unexpected quote verification result: {result:?}");
        };
        assert_eq!(detail, "AK pub is not an RSA key");
    }

    #[test]
    fn test_verify_signature_ak_pub_invalid_modulus_returns_error() {
        let TestQuote { ak_pub, quote, .. } = TEST_TPM.signed_quote(2);
        check_values(
            [
                Check {
                    scenario: "a 2048-bit even modulus reaches the parity check",
                    input: vec![0x80; Rsa2048Block::size()],
                    expect: "could not create RsaPublicKey: invalid modulus".to_string(),
                },
                Check {
                    scenario: "an odd 512-bit modulus is too small",
                    input: vec![0x81; 64],
                    expect: "could not create RsaPublicKey: modulus too small".to_string(),
                },
            ],
            |modulus| {
                let public_area = rsa_public_area_with_modulus(&ak_pub, modulus);
                match verify_signature(
                    &public_area,
                    quote.message.as_ref(),
                    quote.signature.as_ref(),
                ) {
                    Err(AttestQuoteError(detail)) => detail,
                    result => panic!("unexpected quote verification result: {result:?}"),
                }
            },
        );
    }

    #[test]
    fn test_verify_signature_invalid_signature_type_returns_error() {
        let TestQuote { ak_pub, quote, .. } = TEST_TPM.signed_quote(2);
        let Signature::RsaPss(signature) = Signature::unmarshall(quote.signature.as_ref()).unwrap()
        else {
            panic!("expected an RSA-PSS signature");
        };
        let signature = Signature::RsaSsa(signature).marshall().unwrap();

        let result = verify_signature(&ak_pub, quote.message.as_ref(), &signature);
        let Err(AttestQuoteError(detail)) = result else {
            panic!("unexpected quote verification result: {result:?}");
        };
        assert_eq!(detail, "unknown signature type");
    }

    #[test]
    fn test_verify_signature_invalid_attestation_returns_false() {
        let TestQuote { ak_pub, quote, .. } = TEST_TPM.signed_quote(2);
        let mut changed_attestation = Vec::from(quote.message);
        *changed_attestation.last_mut().unwrap() ^= 1;

        assert!(
            !verify_signature(&ak_pub, &changed_attestation, quote.signature.as_ref()).unwrap()
        );
    }

    #[test]
    fn test_verify_signature_success_returns_true() {
        let TestQuote { ak_pub, quote, .. } = TEST_TPM.signed_quote(2);
        assert!(
            verify_signature(&ak_pub, quote.message.as_ref(), quote.signature.as_ref()).unwrap()
        );
    }

    #[test]
    fn test_verify_pcr_hash_attest_not_match_returns_false() {
        let TestQuote { quote, .. } = TEST_TPM.signed_quote(2);
        let attest = parse_attestation(quote.message.as_ref()).unwrap();
        let mut pcr_values = quote.pcrs.into_iter().map(Vec::from).collect::<Vec<_>>();
        pcr_values[0][0] ^= 1;

        assert!(!verify_pcr_hash(&attest, &pcr_values).unwrap());
    }

    #[test]
    fn test_verify_pcr_hash_success_returns_true() {
        let TestQuote { quote, .. } = TEST_TPM.signed_quote(2);
        let attest = parse_attestation(quote.message.as_ref()).unwrap();
        let pcr_values = quote.pcrs.into_iter().map(Vec::from).collect::<Vec<_>>();

        assert!(verify_pcr_hash(&attest, &pcr_values).unwrap());
    }
}
