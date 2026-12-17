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

//! TPM 2.0 measured boot protocol primitives for RSA and SHA-256.

mod activation;
#[cfg(feature = "verifier")]
pub mod verifier;
mod wire;

use std::array::TryFromSliceError;

pub use activation::{EncryptedCredential, make_credential};
use thiserror::Error;
pub use wire::{
    CREDENTIAL_SIZE, Credential, CredentialChallenge, MAX_PCR_COUNT, TPM_ALG_SHA256,
    TPM_RH_ENDORSEMENT, TpmBuffer, TpmName, TpmsAttest, TpmtSignature, ak_public_area,
    ek_public_area,
};
use zeroize::Zeroize;

/// A raw SHA-256 digest for measured boot.
///
/// Any 32-byte sequence is a valid representation. The type keeps digest values
/// distinct from TPM credentials of the same length.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    /// Wraps the 32 bytes of a SHA-256 digest.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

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
pub struct Rsa2048Block([u8; Rsa2048Block::size()]);

impl Rsa2048Block {
    /// The modulus size in bits.
    pub const BITS: u16 = 2048;

    /// An empty buffer for a full-width RSA operation.
    pub const ZERO: Self = Self([0; Self::size()]);

    /// The modulus size in bytes.
    pub const fn size() -> usize {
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

/// Protocol errors without key material, challenges, or credentials in diagnostics.
#[derive(Debug, Error)]
pub enum Error {
    /// The incoming challenge has invalid RSA-2048/SHA-256 field lengths.
    #[error("malformed TPM credential challenge")]
    ChallengeFormat,
    /// The Name is not a raw SHA-256 TPM object Name.
    #[error("invalid SHA-256 TPM object name")]
    InvalidName,
    /// The EK does not encode a supported RSA public key.
    #[error("invalid or unsupported RSA TPM endorsement key")]
    InvalidEndorsementKey(#[source] aws_lc_rs::error::KeyRejected),
    /// The incoming challenge could not authenticate against the EK and AK.
    #[error("TPM credential activation failed")]
    Activation,
    /// A software cryptographic operation failed.
    #[error("TPM cryptographic operation failed")]
    Crypto,
    /// Caller-provided qualifying data exceeded the TPM2B_DATA bound.
    #[error("the quote qualification may contain at most 64 bytes")]
    QualificationTooLarge,
    /// The selected PCR count is outside the supported range.
    #[error("TPM PCR count must be between 1 and {max}, got {0}", max = MAX_PCR_COUNT)]
    InvalidPcrCount(usize),
}

impl From<aws_lc_rs::error::Unspecified> for Error {
    fn from(_: aws_lc_rs::error::Unspecified) -> Self {
        Self::Crypto
    }
}
