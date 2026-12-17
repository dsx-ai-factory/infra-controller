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

//! RSA2048/SHA256 TPM evidence for an isolated test lab.
//!
//! The verifier must explicitly trust the lab CA. Each simulated TPM retains its
//! endorsement key and generates a fresh AK in memory for each attestation.
//! Modified to support selectable measurements and AWS-LC cryptographic operations.

mod boot;
mod certificates;

use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::{KeyPair as _, RSA_PSS_SHA256};
pub use boot::BootEvent;
pub use certificates::{EndorsementKey, LabCa};
pub use rustls_pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use thiserror::Error;
use tpm::{
    CREDENTIAL_SIZE, Credential, CredentialChallenge, MAX_PCR_COUNT, Rsa2048Block,
    TPM_RH_ENDORSEMENT, ak_public_area, ek_public_area,
};
pub use tpm::{Sha256Digest, TpmName, TpmsAttest, TpmtSignature};

use crate::boot::BootEvidence;

/// Errors exclude key material, challenges, and credentials from diagnostics.
#[derive(Debug, Error)]
pub enum Error {
    /// The certificate or private key failed validation.
    #[error("invalid TPM certificate or private key")]
    Certificate,
    /// The certificate library could not issue or load a certificate.
    #[error("TPM certificate generation failed: {0}")]
    CertificateGeneration(#[from] rcgen::Error),
    /// A software cryptographic operation failed.
    #[error("TPM cryptographic operation failed")]
    Crypto,
    /// The configured firmware measurement exceeded its length bound.
    #[error("the boot measurement may contain at most 128 bytes")]
    MeasurementTooLarge,
    /// TPM evidence encoding or credential activation failed.
    #[error(transparent)]
    Protocol(#[from] tpm::Error),
    /// The host cleared the TPM after this AK was created.
    #[error("TPM attestation key was cleared")]
    AttestationKeyCleared,
    /// The logical clock ran out of quote timestamps.
    #[error("TPM quote clock exhausted")]
    ClockExhausted,
}

impl From<aws_lc_rs::error::Unspecified> for Error {
    fn from(_: aws_lc_rs::error::Unspecified) -> Self {
        Self::Crypto
    }
}

/// A host's simulated TPM. Its clones share the endorsement key and AK lifecycle.
#[derive(Clone)]
pub struct Tpm(Arc<TpmState>);

struct TpmState {
    ek: EndorsementKey,
    generation: RwLock<Arc<AttestationGeneration>>,
}

struct AttestationGeneration;

/// A fresh AK and the boot evidence it can quote for a simulated TPM.
pub struct AttestationContext {
    tpm: Tpm,
    generation: Arc<AttestationGeneration>,
    ek_public: Vec<u8>,
    ak: KeyPair,
    ak_public: Vec<u8>,
    ak_name: TpmName,
    qualified_ak_name: TpmName,
    boot: BootEvidence,
    clock: u64,
}

/// An attestation context with a credential activated for its AK.
pub struct ActivatedAttestation<'a> {
    context: &'a mut AttestationContext,
    credential: Credential,
}

/// One signed TPM 2.0 quote and its selected bank.
pub struct Quote {
    /// Raw TPMS_ATTEST bytes.
    pub message: TpmsAttest,
    /// TPMT_SIGNATURE bytes for RSA-PSS with SHA256.
    pub signature: TpmtSignature,
    /// All configured SHA256 PCR values, starting at PCR0.
    pub pcrs: Vec<Sha256Digest>,
}

impl Tpm {
    /// Create a simulated TPM with the supplied endorsement key.
    pub fn new(ek: EndorsementKey) -> Self {
        Self(Arc::new(TpmState {
            ek,
            generation: RwLock::new(Arc::new(AttestationGeneration)),
        }))
    }

    /// Borrow the host's endorsement key and certificate.
    pub fn endorsement_key(&self) -> &EndorsementKey {
        &self.0.ek
    }

    /// Invalidate AKs created through this TPM or any of its clones.
    /// The endorsement identity and boot measurements are preserved.
    pub fn clear(&self) {
        // TPM2_Clear flushes loaded endorsement objects and preserves the endorsement primary seed.
        // https://trustedcomputinggroup.org/wp-content/uploads/TPM-Rev-2.0-Part-3-Commands-01.38.pdf#page=300
        let next = Arc::new(AttestationGeneration);
        // Replacing the generation token leaves a valid token on recovery.
        let mut generation = self
            .0
            .generation
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *generation = next;
    }

    /// Begin attestation with a fresh AK under this TPM's endorsement identity.
    ///
    /// The configured PCR0 firmware measurement accepts up to 128 UTF-8 bytes.
    /// The SHA256 bank has one boot event per register, from PCR0 up to but excluding
    /// `pcr_count`. The count must be between 1 and 32.
    pub fn begin_attestation(
        &self,
        measurement: &str,
        pcr_count: u8,
    ) -> Result<AttestationContext, Error> {
        if measurement.len() > 128 {
            return Err(Error::MeasurementTooLarge);
        }
        if !(1..=MAX_PCR_COUNT).contains(&pcr_count) {
            return Err(tpm::Error::InvalidPcrCount(usize::from(pcr_count)).into());
        }
        let ek_public = ek_public_area(&self.endorsement_key().modulus);
        let ak = KeyPair::generate(KeySize::Rsa2048)?;
        let ak_public = ak_public_area(&rsa_modulus(ak.public_key())?);
        let ak_name = TpmName::from_public_area(&ak_public);
        let ek_name = TpmName::from_public_area(&ek_public);
        let qualified_ek = ek_name.qualified_by(&TPM_RH_ENDORSEMENT.to_be_bytes());
        let qualified_ak_name = ak_name.qualified_by(qualified_ek.as_ref());
        let boot = BootEvidence::new(measurement, pcr_count);
        let generation = Arc::clone(&self.generation());
        Ok(AttestationContext {
            tpm: self.clone(),
            generation,
            ek_public,
            ak,
            ak_public,
            ak_name,
            qualified_ak_name,
            boot,
            clock: 0,
        })
    }

    fn generation(&self) -> RwLockReadGuard<'_, Arc<AttestationGeneration>> {
        self.0
            .generation
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    // Hold the read lock throughout the operation so clear cannot intervene after the check.
    fn lock_attestation_key(
        &self,
        generation: &Arc<AttestationGeneration>,
    ) -> Result<RwLockReadGuard<'_, Arc<AttestationGeneration>>, Error> {
        let current = self.generation();
        if !Arc::ptr_eq(&current, generation) {
            return Err(Error::AttestationKeyCleared);
        }
        Ok(current)
    }
}

impl AttestationContext {
    /// Raw TPMT_PUBLIC for the EK.
    pub fn ek_public(&self) -> &[u8] {
        &self.ek_public
    }

    /// DER-encoded lab certificate for the EK.
    pub fn ek_certificate_der(&self) -> CertificateDer<'_> {
        self.tpm.endorsement_key().certificate_der()
    }

    /// Raw TPMT_PUBLIC for the AK.
    pub fn ak_public(&self) -> &[u8] {
        &self.ak_public
    }

    /// The AK Name, including the two-byte TPM_ALG_SHA256 prefix.
    pub const fn ak_name(&self) -> &TpmName {
        &self.ak_name
    }

    /// Binary TCG2 event log for independent replay.
    pub fn eventlog(&self) -> &[u8] {
        &self.boot.eventlog
    }

    /// Boot measurements in event log order.
    pub fn boot_events(&self) -> impl Iterator<Item = &BootEvent> {
        self.boot.events.iter()
    }

    /// Activate a 32-byte credential using the native RPC fields, with their outer
    /// TPM2B sizes stripped. The result borrows this context for quote signing.
    /// A cleared AK returns [`Error::AttestationKeyCleared`].
    pub fn activate(
        &mut self,
        blob: &[u8],
        encrypted_seed: &[u8],
    ) -> Result<ActivatedAttestation<'_>, Error> {
        let credential = {
            let _generation = self.tpm.lock_attestation_key(&self.generation)?;
            let challenge = CredentialChallenge::parse(blob, encrypted_seed)?;
            challenge.activate(&self.tpm.endorsement_key().decrypting_key, &self.ak_name)?
        };
        Ok(ActivatedAttestation {
            context: self,
            credential,
        })
    }
}

impl ActivatedAttestation<'_> {
    /// Credential recovered from the challenge for this AK.
    pub fn credential(&self) -> &[u8; CREDENTIAL_SIZE] {
        self.credential.as_bytes()
    }

    /// Sign the configured SHA256 bank with up to 64 bytes of qualifying data.
    /// The TPM selection uses a three-byte bitmap for up to 24 PCRs and four bytes
    /// for larger banks.
    /// A cleared AK returns [`Error::AttestationKeyCleared`].
    pub fn quote(&mut self, qualification: &[u8]) -> Result<Quote, Error> {
        let context = &mut *self.context;
        let _generation = context.tpm.lock_attestation_key(&context.generation)?;
        let next = context.clock.checked_add(1).ok_or(Error::ClockExhausted)?;
        let message = TpmsAttest::quote(
            &context.qualified_ak_name,
            qualification,
            next,
            &context.boot.pcrs,
        )?;
        let mut raw_signature = Rsa2048Block::ZERO;
        context.ak.sign(
            &RSA_PSS_SHA256,
            &SystemRandom::new(),
            message.as_ref(),
            raw_signature.as_mut(),
        )?;
        context.clock = next;
        Ok(Quote {
            message,
            signature: TpmtSignature::rsa_pss_sha256(&raw_signature),
            pcrs: context.boot.pcrs.clone(),
        })
    }
}

fn rsa_modulus(public: &aws_lc_rs::rsa::PublicKey) -> Result<Rsa2048Block, Error> {
    if public.exponent().big_endian_without_leading_zero() != [1, 0, 1] {
        return Err(Error::Certificate);
    }
    public
        .modulus()
        .big_endian_without_leading_zero()
        .try_into()
        .map_err(|_| Error::Certificate)
}

#[cfg(test)]
mod tests {
    use rustls_pki_types::SubjectPublicKeyInfoDer;
    use tpm::{Credential, EncryptedCredential, make_credential};
    use x509_parser::parse_x509_certificate;

    use super::{AttestationContext, Error, LabCa, Tpm};

    fn challenge(attestation: &AttestationContext, credential: &Credential) -> EncryptedCredential {
        let certificate_der = attestation.ek_certificate_der();
        let (_, certificate) = parse_x509_certificate(certificate_der.as_ref()).unwrap();
        let ek = SubjectPublicKeyInfoDer::from(certificate.public_key().raw);
        make_credential(&ek, attestation.ak_name(), credential).unwrap()
    }

    #[test]
    fn clear_invalidates_issued_attestation_keys_for_one_host() {
        let ca = LabCa::generate().unwrap();
        let tpm = Tpm::new(ca.issue_ek("host").unwrap());
        let clear_handle = tpm.clone();
        let other_tpm = Tpm::new(ca.issue_ek("other host").unwrap());
        let mut attestation = tpm.begin_attestation("firmware", 2).unwrap();
        let mut pending = tpm.begin_attestation("firmware", 2).unwrap();
        let mut other = other_tpm.begin_attestation("firmware", 2).unwrap();

        let credential = Credential::generate().unwrap();
        let original = challenge(&attestation, &credential);
        let pending_challenge = challenge(&pending, &credential);
        let other_challenge = challenge(&other, &credential);
        let eventlog = attestation.eventlog().to_vec();
        let pcrs = {
            let mut activated = attestation
                .activate(&original.cred_blob, &original.encrypted_secret)
                .unwrap();
            let before = activated.quote(b"qualification").unwrap();

            clear_handle.clear();

            assert!(matches!(
                activated.quote(b"qualification"),
                Err(Error::AttestationKeyCleared)
            ));
            before.pcrs
        };
        assert!(matches!(
            pending.activate(
                &pending_challenge.cred_blob,
                &pending_challenge.encrypted_secret
            ),
            Err(Error::AttestationKeyCleared)
        ));
        other
            .activate(
                &other_challenge.cred_blob,
                &other_challenge.encrypted_secret,
            )
            .unwrap()
            .quote(b"qualification")
            .unwrap();
        assert_eq!(attestation.eventlog(), eventlog);

        let mut reenrolled = tpm.begin_attestation("firmware", 2).unwrap();
        assert_eq!(reenrolled.ek_public(), attestation.ek_public());
        assert_eq!(
            reenrolled.ek_certificate_der(),
            attestation.ek_certificate_der()
        );
        assert_ne!(reenrolled.ak_name(), attestation.ak_name());
        assert_eq!(reenrolled.eventlog(), eventlog);
        assert!(matches!(
            reenrolled.activate(&original.cred_blob, &original.encrypted_secret),
            Err(Error::Protocol(tpm::Error::Activation))
        ));

        let fresh = challenge(&reenrolled, &credential);
        let mut activated = reenrolled
            .activate(&fresh.cred_blob, &fresh.encrypted_secret)
            .unwrap();
        assert_eq!(activated.credential(), credential.as_bytes());
        assert_eq!(activated.quote(b"qualification").unwrap().pcrs, pcrs);
    }

    #[test]
    fn invalid_pcr_counts_are_rejected() {
        let tpm = Tpm::new(LabCa::generate().unwrap().issue_ek("host").unwrap());
        for pcr_count in [0, 33] {
            assert!(matches!(
                tpm.begin_attestation("firmware1", pcr_count),
                Err(Error::Protocol(tpm::Error::InvalidPcrCount(count)))
                    if count == usize::from(pcr_count)
            ));
        }
    }
}
