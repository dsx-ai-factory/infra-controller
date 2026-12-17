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
//! The verifier must explicitly trust the lab CA. The caller supplies the EK for
//! each run, and the simulated TPM generates a fresh AK in memory.
//! Modified to support selectable measurements and AWS-LC cryptographic operations.

mod activation;
mod certificates;
mod wire;

use std::array::TryFromSliceError;
use std::sync::Arc;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::{KeyPair as _, RSA_PSS_SHA256};
pub use certificates::{EndorsementKey, LabCa};
pub use rustls_pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use thiserror::Error;
pub use wire::{TpmName, TpmsAttest, TpmtSignature};
use zeroize::Zeroize;

use crate::wire::{
    BootEvidence, CREDENTIAL_SIZE, Credential, CredentialChallenge, MAX_PCR_COUNT,
    TPM_RH_ENDORSEMENT,
};

/// A raw SHA-256 digest for measured boot.
///
/// Any 32-byte sequence is a valid representation. The type keeps digest values
/// distinct from TPM credentials of the same length.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    /// All-zero initial value for a policy digest or a simulated PCR.
    pub const ZERO: Self = Self([0; Self::size()]);

    /// The size of the digest in bytes.
    pub const fn size() -> usize {
        size_of::<Self>()
    }
}

impl AsRef<[u8]> for Sha256Digest {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Sha256Digest> for Vec<u8> {
    fn from(digest: Sha256Digest) -> Self {
        Vec::from(digest.0)
    }
}

/// Modulus-width storage for RSA-2048 values and operation buffers.
#[repr(transparent)]
#[derive(Zeroize)]
struct Rsa2048Block([u8; Rsa2048Block::size()]);

impl Rsa2048Block {
    const BITS: u16 = 2048;
    const ZERO: Self = Self([0; Self::size()]);

    const fn size() -> usize {
        Self::BITS as usize / u8::BITS as usize
    }
}

impl AsRef<[u8]> for Rsa2048Block {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl AsMut<[u8]> for Rsa2048Block {
    fn as_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

impl TryFrom<&[u8]> for Rsa2048Block {
    type Error = TryFromSliceError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        bytes.try_into().map(Self)
    }
}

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
    /// The configured number of PCRs is outside the supported range.
    #[error("TPM PCR count must be between 1 and {max}, got {0}", max = MAX_PCR_COUNT)]
    InvalidPcrCount(u8),
    /// The sizes in the incoming credential challenge did not match the RSA2048/SHA256 format.
    #[error("malformed TPM credential challenge")]
    ChallengeFormat,
    /// The incoming credential challenge could not authenticate against this EK and AK.
    #[error("TPM credential activation failed")]
    Activation,
    /// Caller-provided qualifying data exceeded its TPM2B_DATA bound.
    #[error("the quote qualification may contain at most 64 bytes")]
    QualificationTooLarge,
    /// The logical clock ran out of quote timestamps.
    #[error("TPM quote clock exhausted")]
    ClockExhausted,
}

impl From<aws_lc_rs::error::Unspecified> for Error {
    fn from(_: aws_lc_rs::error::Unspecified) -> Self {
        Self::Crypto
    }
}

/// A simulated TPM for one run with a supplied EK and a fresh AK.
pub struct Tpm {
    ek: Arc<EndorsementKey>,
    ek_public: Vec<u8>,
    ak: KeyPair,
    ak_public: Vec<u8>,
    ak_name: TpmName,
    qualified_ak_name: TpmName,
    boot: BootEvidence,
    clock: u64,
}

/// An activated credential bound to this run's AK.
pub struct ActivatedTpm<'a> {
    tpm: &'a mut Tpm,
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
    /// Start a simulated TPM with the endorsement key shared across this host's boots.
    ///
    /// The configured PCR0 firmware measurement accepts up to 128 UTF-8 bytes.
    /// The SHA256 bank has one boot event per register, from PCR0 up to but excluding
    /// `pcr_count`. The count must be between 1 and 32.
    pub fn new(ek: Arc<EndorsementKey>, measurement: &str, pcr_count: u8) -> Result<Self, Error> {
        if measurement.len() > 128 {
            return Err(Error::MeasurementTooLarge);
        }
        if !(1..=MAX_PCR_COUNT).contains(&pcr_count) {
            return Err(Error::InvalidPcrCount(pcr_count));
        }
        let ek_public = wire::ek_public_area(&ek.modulus);
        let ak = KeyPair::generate(KeySize::Rsa2048)?;
        let ak_public = wire::ak_public_area(&rsa_modulus(ak.public_key())?);
        let ak_name = TpmName::from_public_area(&ak_public);
        let ek_name = TpmName::from_public_area(&ek_public);
        let qualified_ek = ek_name.qualified_by(&TPM_RH_ENDORSEMENT.to_be_bytes());
        let qualified_ak_name = ak_name.qualified_by(qualified_ek.as_ref());
        Ok(Self {
            ek,
            ek_public,
            ak,
            ak_public,
            ak_name,
            qualified_ak_name,
            boot: BootEvidence::new(measurement, pcr_count),
            clock: 0,
        })
    }

    /// Raw TPMT_PUBLIC for the EK.
    pub fn ek_public(&self) -> &[u8] {
        &self.ek_public
    }

    /// DER-encoded lab certificate for the EK.
    pub fn ek_certificate_der(&self) -> CertificateDer<'_> {
        self.ek.certificate_der()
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

    /// Measurements underlying the event log, in PCR order.
    pub fn measurements(&self) -> impl Iterator<Item = (&str, &Sha256Digest)> {
        self.boot
            .events
            .iter()
            .map(|e| (e.measurement.as_str(), &e.digest))
    }

    /// Activate a 32-byte credential using the native RPC fields, with their outer
    /// TPM2B sizes stripped. The result borrows the TPM for quote signing.
    pub fn activate(
        &mut self,
        blob: &[u8],
        encrypted_seed: &[u8],
    ) -> Result<ActivatedTpm<'_>, Error> {
        let challenge = CredentialChallenge::parse(blob, encrypted_seed)?;
        let credential = challenge.activate(&self.ek.decrypting_key, &self.ak_name)?;
        Ok(ActivatedTpm {
            tpm: self,
            credential,
        })
    }
}

impl ActivatedTpm<'_> {
    /// Credential recovered from the challenge for this AK.
    pub fn credential(&self) -> &[u8; CREDENTIAL_SIZE] {
        self.credential.as_bytes()
    }

    /// Sign the configured SHA256 bank with up to 64 bytes of qualifying data.
    /// The TPM selection uses a three-byte bitmap for up to 24 PCRs and four bytes
    /// for larger banks.
    pub fn quote(&mut self, qualification: &[u8]) -> Result<Quote, Error> {
        if qualification.len() > 64 {
            return Err(Error::QualificationTooLarge);
        }
        let tpm = &mut *self.tpm;
        let next = tpm.clock.checked_add(1).ok_or(Error::ClockExhausted)?;
        let message =
            TpmsAttest::quote(&tpm.qualified_ak_name, qualification, next, &tpm.boot.pcrs);
        let mut raw_signature = Rsa2048Block::ZERO;
        tpm.ak.sign(
            &RSA_PSS_SHA256,
            &SystemRandom::new(),
            message.as_ref(),
            raw_signature.as_mut(),
        )?;
        tpm.clock = next;
        Ok(Quote {
            message,
            signature: TpmtSignature::rsa_pss_sha256(&raw_signature),
            pcrs: tpm.boot.pcrs.clone(),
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
    use std::sync::Arc;

    use super::{Error, LabCa, Tpm};

    #[test]
    fn invalid_pcr_counts_are_rejected() {
        let ek = Arc::new(LabCa::generate().unwrap().issue_ek("host").unwrap());
        for pcr_count in [0, 33] {
            assert!(matches!(
                Tpm::new(Arc::clone(&ek), "firmware1", pcr_count),
                Err(Error::InvalidPcrCount(count)) if count == pcr_count
            ));
        }
    }
}
