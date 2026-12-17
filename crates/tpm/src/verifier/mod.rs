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

//! Decode TPM wire values and verify measured boot evidence.
//!
//! Linux decodes TPM structures with `tss-esapi`. Other targets accept the wire
//! profile emitted by machine-a-tron's simulated TPM, which uses RSA-2048 keys,
//! RSA-PSS signatures with SHA-256, and one SHA-256 PCR bank.
//!
//! Both decoders use the same RSA signature and PCR digest verification code.

use std::borrow::Cow;
use std::error::Error as StdError;

use rsa::{BoxedUint, PublicKey};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::Sha256Digest;

#[cfg(any(not(target_os = "linux"), test))]
mod mat;
#[cfg(all(test, target_os = "linux"))]
mod tests;
#[cfg(target_os = "linux")]
mod tss;

#[cfg(not(target_os = "linux"))]
use mat as decoder;
#[cfg(target_os = "linux")]
use tss as decoder;

/// The RSA public exponent represented by zero in a TPM RSA public area.
pub const RSA_DEFAULT_EXPONENT: u32 = 65537;

/// The underlying TPM wire decoder error.
pub type DecodeError = Box<dyn StdError + Send + Sync>;

/// An error decoding TPM evidence or constructing its verification key.
#[derive(Debug, Error)]
pub enum VerifyError {
    /// The endorsement key public area could not be decoded.
    #[error("could not unmarshall EK: {0}")]
    DecodeEk(#[source] DecodeError),
    /// The decoded endorsement key was not RSA.
    #[error("EK pub is not in RSA format")]
    NonRsaEk,
    /// The endorsement key modulus could not be used with the default exponent.
    #[error("could not create RsaPublicKey from TPM's EK pub: {0}")]
    InvalidEk(#[source] rsa::errors::Error),
    /// The attestation key public area could not be decoded.
    #[error("could not unmarshal AK pub: {0}")]
    DecodeAk(#[source] DecodeError),
    /// The decoded attestation key was not RSA.
    #[error("AK pub is not an RSA key")]
    NonRsaAk,
    /// The attestation key modulus could not be used with the default exponent.
    #[error("could not create RsaPublicKey: {0}")]
    InvalidAk(#[source] rsa::errors::Error),
    /// The TPM signature could not be decoded.
    #[error("could not unmarshall signature struct: {0}")]
    DecodeSignature(#[source] DecodeError),
    /// The signature was not RSA-PSS.
    #[error("unknown signature type")]
    NonRsaPssSignature,
    /// The TPM attestation could not be decoded.
    #[error("could not unmarshall attest struct: {0}")]
    DecodeAttestation(#[source] DecodeError),
    /// The attestation was not a quote.
    #[error("incorrect attestation type")]
    NonQuote,
}

#[derive(Clone, Copy)]
enum KeyKind {
    Ek,
    Ak,
}

struct QuoteDigest<'a> {
    digest: Cow<'a, [u8]>,
    // The MAT profile also requires one register value per selected PCR.
    pcr_count: Option<usize>,
}

/// Reconstructs the RSA endorsement key from its marshalled `TPMT_PUBLIC`,
/// using the TPM default RSA exponent and the decoded modulus.
///
/// # Errors
/// Returns an error if decoding fails or the public area cannot supply a valid
/// RSA key.
pub fn ek_public_key(ek_pub: &[u8]) -> Result<PublicKey, VerifyError> {
    let modulus = decoder::public_modulus(ek_pub, KeyKind::Ek)
        .map_err(VerifyError::DecodeEk)?
        .ok_or(VerifyError::NonRsaEk)?;
    rsa_public_key(modulus.as_ref()).map_err(VerifyError::InvalidEk)
}

/// Verifies a marshalled `TPMT_SIGNATURE` over the original attestation bytes
/// using the attestation key's `TPMT_PUBLIC`, RSA-PSS, and SHA-256.
///
/// Returns `Ok(false)` if the signature does not verify.
///
/// # Errors
/// Returns an error if decoding fails, the key cannot be used as an RSA key,
/// or the signature type is unsupported.
pub fn verify_signature(
    ak_pub: &[u8],
    attest_vec: &[u8],
    signature: &[u8],
) -> Result<bool, VerifyError> {
    let modulus = decoder::public_modulus(ak_pub, KeyKind::Ak).map_err(VerifyError::DecodeAk)?;
    let signature = decoder::rsa_pss_signature(signature).map_err(VerifyError::DecodeSignature)?;
    verify_decoded_signature(modulus.as_deref(), attest_vec, signature.as_deref())
}

/// Checks the quote's PCR digest against SHA-256 of the supplied PCR values
/// concatenated in their given order.
///
/// The simulated TPM profile also requires one 32-byte value per selected
/// register. A digest or PCR value mismatch returns `Ok(false)`.
///
/// # Errors
/// Returns an error if decoding fails or the attestation is not a quote.
pub fn verify_pcr_hash(attestation: &[u8], pcr_values: &[Vec<u8>]) -> Result<bool, VerifyError> {
    let quote = decoder::quote_pcr_digest(attestation).map_err(VerifyError::DecodeAttestation)?;
    verify_decoded_pcr_hash(quote, pcr_values)
}

fn rsa_public_key(modulus: &[u8]) -> Result<PublicKey, rsa::errors::Error> {
    PublicKey::new(
        BoxedUint::from_be_slice_vartime(modulus),
        BoxedUint::from(RSA_DEFAULT_EXPONENT),
    )
}

fn verify_decoded_signature(
    modulus: Option<&[u8]>,
    attestation: &[u8],
    signature: Option<&[u8]>,
) -> Result<bool, VerifyError> {
    let modulus = modulus.ok_or(VerifyError::NonRsaAk)?;
    let key = rsa_public_key(modulus).map_err(VerifyError::InvalidAk)?;
    let signature = signature.ok_or(VerifyError::NonRsaPssSignature)?;
    let digest = Sha256::digest(attestation);
    Ok(key
        .verify(rsa::Pss::<Sha256>::new(), &digest, signature)
        .is_ok())
}

fn verify_decoded_pcr_hash(
    quote: Option<QuoteDigest<'_>>,
    pcr_values: &[Vec<u8>],
) -> Result<bool, VerifyError> {
    let quote = quote.ok_or(VerifyError::NonQuote)?;
    if quote.pcr_count.is_some_and(|count| {
        count != pcr_values.len()
            || pcr_values
                .iter()
                .any(|pcr| pcr.len() != Sha256Digest::size())
    }) {
        return Ok(false);
    }

    let mut hasher = Sha256::new();
    for pcr in pcr_values {
        hasher.update(pcr);
    }
    Ok(quote.digest.as_ref() == hasher.finalize().as_slice())
}
