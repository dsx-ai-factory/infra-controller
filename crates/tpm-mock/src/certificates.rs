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

//! Lab issuer and host endorsement certificates.

use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::rsa::{KeySize, OaepPrivateDecryptingKey, PrivateDecryptingKey, PublicKey};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_RSA_SHA256, SerialNumber,
};
use rustls_pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use x509_parser::certificate::X509Certificate;
use x509_parser::parse_x509_certificate;
use zeroize::Zeroizing;

use crate::{Error, Rsa2048Block, rsa_modulus};

// The X.509 extended key usage tcg-kp-EKCertificate identifies a TPM endorsement key certificate.
// TCG EK Credential Profile v2.7, §3.2.16
// https://cdn.trustedcomputinggroup.org/production/TCG_EK_Credential_Profile_for_TPM_Family_2_0_Level_0_Version_2_7_Pub_cafa3d55b0.pdf#page=36
const TCG_KP_EK_CERTIFICATE_OID: &[u64] = &[2, 23, 133, 8, 1];

/// A test CA that signs simulated TPM endorsement certificates.
pub struct LabCa {
    issuer: Issuer<'static, KeyPair>,
    certificate: CertificateDer<'static>,
    not_after: OffsetDateTime,
}

/// An RSA-2048 TPM endorsement key and its lab-issued certificate.
pub struct EndorsementKey {
    pub(super) decrypting_key: OaepPrivateDecryptingKey,
    pub(super) modulus: Rsa2048Block,
    private_key: Zeroizing<PrivatePkcs8KeyDer<'static>>,
    certificate: CertificateDer<'static>,
}

impl LabCa {
    /// Generate a signing key and its self-signed lab CA certificate.
    pub fn generate() -> Result<Self, Error> {
        let key = generate_rsa()?;
        let not_after = OffsetDateTime::now_utc() + Duration::days(3650);
        let mut params = ca_params(&key);
        set_certificate_lifetime(&mut params, not_after)?;
        Self::self_signed(params, key)
    }

    /// Derive a self-signed lab CA certificate from an RSA PKCS#8 DER private key.
    ///
    /// Fixed validity dates, a public-key-derived serial, and deterministic RSA
    /// signing produce the same certificate each time the key is loaded.
    pub fn from_key_der(key: &PrivatePkcs8KeyDer<'_>) -> Result<Self, Error> {
        let key = parse_rsa(key)?;
        // rcgen's default validity dates are fixed. When no serial is supplied,
        // it derives the serial from the SHA-256 hash of the public key.
        Self::self_signed(ca_params(&key), key)
    }

    fn self_signed(params: CertificateParams, key: KeyPair) -> Result<Self, Error> {
        let not_after = params.not_after;
        let certificate = params.self_signed(&key)?.into();
        Ok(Self {
            issuer: Issuer::new(params, key),
            certificate,
            not_after,
        })
    }

    /// Reconstruct a lab CA from its PKCS#8 private key and DER certificate.
    /// The certificate must be valid, self-signed, and match the key. Its subject
    /// must use an encoding supported by rcgen and becomes the issuer of newly
    /// signed endorsement certificates.
    pub fn from_der(
        key: &PrivatePkcs8KeyDer<'_>,
        certificate: CertificateDer<'_>,
    ) -> Result<Self, Error> {
        let key = parse_rsa(key)?;
        let ca = parse_certificate(&certificate, &key)?;
        if !ca.is_ca() || ca.issuer().as_raw() != ca.subject().as_raw() {
            return Err(Error::Certificate);
        }
        ca.verify_signature(None).map_err(|_| Error::Certificate)?;
        let not_after = ca.validity().not_after.to_datetime();
        let issuer = Issuer::from_ca_cert_der(&certificate, key).map_err(|_| Error::Certificate)?;
        Ok(Self {
            issuer,
            certificate: certificate.into_owned(),
            not_after,
        })
    }

    /// Borrow the lab CA's secret PKCS#8 private key in DER format.
    pub fn private_key_der(&self) -> PrivatePkcs8KeyDer<'_> {
        self.issuer.key().serialized_der().into()
    }

    /// Borrow the public DER certificate for importing the lab CA.
    pub fn certificate_der(&self) -> CertificateDer<'_> {
        CertificateDer::from_slice(&self.certificate)
    }

    /// Generate an endorsement key and sign a certificate with `host_id` as the common name.
    pub fn issue_ek(&self, host_id: &str) -> Result<EndorsementKey, Error> {
        let key = generate_rsa()?;
        let mut params = certificate_params(host_id);
        set_certificate_lifetime(&mut params, self.not_after)?;
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::KeyEncipherment];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::Other(
            TCG_KP_EK_CERTIFICATE_OID.to_vec(),
        )];
        let certificate = params.signed_by(&key, &self.issuer)?;
        self.endorse(host_id, &key, certificate.into())
    }

    /// Reconstruct an endorsement key from its PKCS#8 private key and DER certificate.
    /// The certificate must match the key, this CA, and the same `host_id` used at issuance.
    pub fn load_ek(
        &self,
        host_id: &str,
        key: &PrivatePkcs8KeyDer<'_>,
        certificate: CertificateDer<'_>,
    ) -> Result<EndorsementKey, Error> {
        let key = parse_rsa(key)?;
        self.endorse(host_id, &key, certificate)
    }

    fn endorse(
        &self,
        host_id: &str,
        key: &KeyPair,
        certificate: CertificateDer<'_>,
    ) -> Result<EndorsementKey, Error> {
        let cert = parse_certificate(&certificate, key)?;
        let (_, ca) =
            parse_x509_certificate(self.certificate.as_ref()).map_err(|_| Error::Certificate)?;
        let subject = cert
            .subject()
            .iter_common_name()
            .next()
            .ok_or(Error::Certificate)?;
        if cert.is_ca()
            || subject.as_str().map_err(|_| Error::Certificate)? != host_id
            || cert.issuer().as_raw() != ca.subject().as_raw()
        {
            return Err(Error::Certificate);
        }
        cert.verify_signature(Some(ca.public_key()))
            .map_err(|_| Error::Certificate)?;
        let public = PublicKey::from_der(key.public_key_raw()).map_err(|_| Error::Certificate)?;
        let modulus = rsa_modulus(&public)?;
        let key_der = PrivatePkcs8KeyDer::from(key.serialized_der());
        let decrypting_key = PrivateDecryptingKey::from_pkcs8(key_der.secret_pkcs8_der())
            .map_err(|_| Error::Certificate)?;
        Ok(EndorsementKey {
            decrypting_key: OaepPrivateDecryptingKey::new(decrypting_key)?,
            modulus,
            private_key: Zeroizing::new(key_der.clone_key()),
            certificate: certificate.into_owned(),
        })
    }
}

impl EndorsementKey {
    /// Borrow the endorsement key's secret PKCS#8 private key in DER format.
    pub fn private_key_der(&self) -> PrivatePkcs8KeyDer<'_> {
        self.private_key.secret_pkcs8_der().into()
    }

    /// Borrow the DER endorsement certificate.
    pub fn certificate_der(&self) -> CertificateDer<'_> {
        CertificateDer::from_slice(&self.certificate)
    }
}

fn generate_rsa() -> Result<KeyPair, Error> {
    let key = aws_lc_rs::rsa::KeyPair::generate(KeySize::Rsa2048)?;
    let key_der = key.as_der()?;
    parse_rsa(&PrivatePkcs8KeyDer::from(key_der.as_ref()))
}

fn parse_rsa(key: &PrivatePkcs8KeyDer<'_>) -> Result<KeyPair, Error> {
    KeyPair::from_pkcs8_der_and_sign_algo(key, &PKCS_RSA_SHA256).map_err(|_| Error::Certificate)
}

fn parse_certificate<'a>(
    certificate: &'a CertificateDer<'_>,
    key: &KeyPair,
) -> Result<X509Certificate<'a>, Error> {
    let (remaining, cert) =
        parse_x509_certificate(certificate.as_ref()).map_err(|_| Error::Certificate)?;
    if !remaining.is_empty()
        || !cert.validity().is_valid()
        || cert.public_key().subject_public_key.data.as_ref() != key.public_key_raw()
    {
        return Err(Error::Certificate);
    }
    Ok(cert)
}

fn ca_params(key: &KeyPair) -> CertificateParams {
    let name = hex::encode(Sha256::digest(key.public_key_raw()));
    let mut params = certificate_params(&name);
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params
}

fn certificate_params(name: &str) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name.push(DnType::CommonName, name);
    params.distinguished_name.push(
        DnType::OrganizationalUnitName,
        "Carbide machine-a-tron test lab",
    );
    params
}

fn set_certificate_lifetime(
    params: &mut CertificateParams,
    not_after: OffsetDateTime,
) -> Result<(), Error> {
    let mut serial = [0_u8; 16];
    SystemRandom::new().fill(&mut serial)?;
    serial[0] |= 0x01;
    params.serial_number = Some(SerialNumber::from_slice(&serial));
    params.not_before = OffsetDateTime::now_utc() - Duration::minutes(5);
    params.not_after = not_after;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rcgen::{CertificateParams, DnType, DnValue, KeyPair};
    use rustls_pki_types::PrivatePkcs8KeyDer;

    use super::{Error, LabCa, ca_params, generate_rsa, parse_certificate};

    #[test]
    fn loading_a_key_produces_a_repeatable_ca_certificate() {
        let key = generate_rsa().unwrap();
        let key_der = PrivatePkcs8KeyDer::from(key.serialized_der());
        let first = LabCa::from_key_der(&key_der).unwrap();
        let second = LabCa::from_key_der(&key_der).unwrap();
        assert_eq!(first.certificate_der(), second.certificate_der());

        let certificate_der = first.certificate_der();
        let certificate = parse_certificate(&certificate_der, &key).unwrap();
        let default_params = CertificateParams::default();
        assert_eq!(
            certificate.validity().not_before.to_datetime(),
            default_params.not_before
        );
        assert_eq!(
            certificate.validity().not_after.to_datetime(),
            default_params.not_after
        );

        let ek = first.issue_ek("host").unwrap();
        assert!(
            second
                .load_ek("host", &ek.private_key_der(), ek.certificate_der())
                .is_ok()
        );
    }

    #[test]
    fn key_only_ca_rejects_invalid_and_non_rsa_keys() {
        let ec_key = KeyPair::generate().unwrap();
        for key in [b"invalid DER".as_slice(), ec_key.serialized_der()] {
            let key = PrivatePkcs8KeyDer::from(key);
            assert!(matches!(LabCa::from_key_der(&key), Err(Error::Certificate)));
        }
    }

    #[test]
    fn lab_ca_and_endorsement_key_round_trip_der() {
        let ca = LabCa::generate().unwrap();
        let restored_ca = LabCa::from_der(&ca.private_key_der(), ca.certificate_der()).unwrap();
        assert_eq!(restored_ca.certificate_der(), ca.certificate_der());

        let ek = restored_ca.issue_ek("host").unwrap();
        let ek_key = ek.private_key_der();
        let restored_ek = ca.load_ek("host", &ek_key, ek.certificate_der()).unwrap();
        assert_eq!(restored_ek.certificate_der(), ek.certificate_der());
        assert!(restored_ek.private_key_der() == ek_key);
    }

    #[test]
    fn restored_lab_ca_issues_ek_with_the_supplied_subject() {
        let key = generate_rsa().unwrap();
        let mut params = ca_params(&key);
        params.distinguished_name.push(
            DnType::CommonName,
            DnValue::PrintableString("other test lab".try_into().unwrap()),
        );
        let certificate = params.self_signed(&key).unwrap();
        let key_der = PrivatePkcs8KeyDer::from(key.serialized_der());

        let ca = LabCa::from_der(&key_der, certificate.into()).unwrap();
        let ek = ca.issue_ek("host").unwrap();
        assert!(
            ca.load_ek("host", &ek.private_key_der(), ek.certificate_der())
                .is_ok()
        );
    }

    #[test]
    fn loading_der_checks_the_key_issuer_and_host() {
        let ca = LabCa::generate().unwrap();
        let other_ca = LabCa::generate().unwrap();
        let ek = ca.issue_ek("host").unwrap();
        let ca_key = ca.private_key_der();
        let ek_key = ek.private_key_der();
        assert!(matches!(
            LabCa::from_der(&ca_key, other_ca.certificate_der()),
            Err(Error::Certificate)
        ));
        assert!(matches!(
            ca.load_ek("host", &ca_key, ek.certificate_der()),
            Err(Error::Certificate)
        ));
        assert!(matches!(
            other_ca.load_ek("host", &ek_key, ek.certificate_der()),
            Err(Error::Certificate)
        ));
        assert!(matches!(
            ca.load_ek("other-host", &ek_key, ek.certificate_der()),
            Err(Error::Certificate)
        ));
    }
}
