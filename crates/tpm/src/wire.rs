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

//! Fixed RSA2048/SHA256 TPM 2.0 wire forms.

use std::sync::LazyLock;

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use sha2::{Digest as _, Sha256};
use zeroize::{ZeroizeOnDrop, Zeroizing};

use crate::{Error, Rsa2048Block, Sha256Digest};

// TCG TPM 2.0 Library Part 2, rev. 1.59, §6.3, Table 9 (TPM_ALG_ID).
// https://medias.cdn.trustedcomputinggroup.org/production/TCG_TPM_2_r1p59_Part2_Structures_pub_eba2e82d6a.pdf#page=43
const TPM_ALG_RSA: u16 = 0x0001;
const TPM_ALG_AES: u16 = 0x0006;
/// TPM algorithm identifier for SHA-256.
pub const TPM_ALG_SHA256: u16 = 0x000b;
const TPM_ALG_NULL: u16 = 0x0010;
const TPM_ALG_RSAPSS: u16 = 0x0016;
const TPM_ALG_CFB: u16 = 0x0043;

const DEFAULT_RSA_EXPONENT: u32 = 0; // The TPM interprets zero as 65537.
// The larger EK template encodes 58 bytes before the modulus, including its TPM2B length.
const RSA_PUBLIC_AREA_CAPACITY: usize = 58 + Rsa2048Block::size();

// TCG TPM 2.0 Library Part 2, rev. 1.59, §8.3.2, Table 31 (TPMA_OBJECT).
// https://medias.cdn.trustedcomputinggroup.org/production/TCG_TPM_2_r1p59_Part2_Structures_pub_eba2e82d6a.pdf#page=80
mod object_attributes {
    const FIXED_TPM: u32 = 1 << 1;
    const FIXED_PARENT: u32 = 1 << 4;
    const SENSITIVE_DATA_ORIGIN: u32 = 1 << 5;
    const USER_WITH_AUTH: u32 = 1 << 6;
    const ADMIN_WITH_POLICY: u32 = 1 << 7;
    const RESTRICTED: u32 = 1 << 16;
    const DECRYPT: u32 = 1 << 17;
    const SIGN_ENCRYPT: u32 = 1 << 18;

    const COMMON: u32 = FIXED_TPM | FIXED_PARENT | SENSITIVE_DATA_ORIGIN | RESTRICTED;
    pub(super) const EK: u32 = COMMON | ADMIN_WITH_POLICY | DECRYPT;
    pub(super) const AK: u32 = COMMON | USER_WITH_AUTH | SIGN_ENCRYPT;
}

// TCG TPM 2.0 Library Part 2, rev. 1.59, Table 7 (TPM_GENERATED).
// https://medias.cdn.trustedcomputinggroup.org/production/TCG_TPM_2_r1p59_Part2_Structures_pub_eba2e82d6a.pdf#page=41
pub(super) const TPM_GENERATED_VALUE: u32 = 0xff54_4347;

// TCG TPM 2.0 Library Part 2, rev. 1.59, Table 19 (TPM_ST).
// https://medias.cdn.trustedcomputinggroup.org/production/TCG_TPM_2_r1p59_Part2_Structures_pub_eba2e82d6a.pdf#page=62
pub(super) const TPM_ST_ATTEST_QUOTE: u16 = 0x8018;

pub(super) const MAX_QUOTE_QUALIFICATION_SIZE: usize = 64;
pub(super) const MAT_QUOTE_RESET_COUNT: u32 = 0;
pub(super) const MAT_QUOTE_RESTART_COUNT: u32 = 0;
pub(super) const MAT_QUOTE_CLOCK_SAFE: u8 = 1;
pub(super) const MAT_QUOTE_FIRMWARE_VERSION: u64 = 1;
pub(super) const MAT_QUOTE_PCR_BANK_COUNT: u32 = 1;

// Match TPM2_MAX_PCRS in tss2/tss2_tpm2_types.h, the capacity of the TSS selection bitmap.
/// Maximum number of PCRs in a supported SHA-256 selection.
pub const MAX_PCR_COUNT: u8 = 32;

// TCG EK Credential Profile v2.7, §A.2.2 gives the PolicyA inputs and hash steps.
// Table 19 on the same page supplies the SHA-256 test vector.
// https://cdn.trustedcomputinggroup.org/production/TCG_EK_Credential_Profile_for_TPM_Family_2_0_Level_0_Version_2_7_Pub_cafa3d55b0.pdf#page=67
/// Permanent TPM handle for the endorsement hierarchy.
pub const TPM_RH_ENDORSEMENT: u32 = 0x4000_000b;
const TPM_CC_POLICY_SECRET: u32 = 0x0000_0151;

static EK_POLICY: LazyLock<Sha256Digest> = LazyLock::new(|| {
    let mut policy = Sha256::new();
    policy.update(Sha256Digest::ZERO);
    policy.update(TPM_CC_POLICY_SECRET.to_be_bytes());
    policy.update(TPM_RH_ENDORSEMENT.to_be_bytes());
    // TCG PolicyA uses an empty policyRef, so the second hash covers only the updated digest.
    Sha256Digest(Sha256::digest(policy.finalize()).into())
});

/// Size of the verifier's credential in bytes.
pub const CREDENTIAL_SIZE: usize = 32;
const TPM2B_CREDENTIAL_SIZE: usize = size_of::<u16>() + CREDENTIAL_SIZE;

/// A bounded native `MakeCredential` challenge, parsed before private-key operations.
/// The RPC fields omit the outer TPM2B lengths and tpm2-tools transport header.
pub struct CredentialChallenge {
    pub(super) encrypted_seed: Rsa2048Block,
    pub(super) integrity_hmac: [u8; Sha256Digest::size()],
    // The credential's TPM2B length prefix is inside the ciphertext.
    pub(super) encrypted_credential: [u8; TPM2B_CREDENTIAL_SIZE],
}

impl CredentialChallenge {
    /// Parse the two native RPC fields for a 32-byte credential.
    ///
    /// # Errors
    /// Rejects any other length, HMAC algorithm size, or trailing bytes.
    pub fn parse(blob: &[u8], encrypted_seed: &[u8]) -> Result<Self, Error> {
        let (integrity_hmac, encrypted_credential) =
            parse_tpm2b(blob).ok_or(Error::ChallengeFormat)?;
        let encrypted_credential = encrypted_credential
            .try_into()
            .map_err(|_| Error::ChallengeFormat)?;
        let encrypted_seed = encrypted_seed
            .try_into()
            .map_err(|_| Error::ChallengeFormat)?;
        Ok(Self {
            encrypted_seed,
            integrity_hmac: *integrity_hmac,
            encrypted_credential,
        })
    }

    pub(super) fn encode_blob(
        integrity_hmac: &[u8; Sha256Digest::size()],
        encrypted_credential: &[u8; TPM2B_CREDENTIAL_SIZE],
    ) -> Vec<u8> {
        TpmBuffer::with_capacity(size_of::<u16>() + integrity_hmac.len() + TPM2B_CREDENTIAL_SIZE)
            .sized(integrity_hmac)
            .bytes(encrypted_credential)
            .into_vec()
    }
}

/// The verifier's secret, which the TPM releases after authenticating the challenge.
#[derive(ZeroizeOnDrop)]
pub struct Credential([u8; CREDENTIAL_SIZE]);

impl Credential {
    /// Generates a fresh credential using the system's cryptographic random source.
    ///
    /// # Errors
    /// Returns an error if random bytes cannot be generated.
    pub fn generate() -> Result<Self, Error> {
        let mut credential = Self([0; CREDENTIAL_SIZE]);
        SystemRandom::new().fill(&mut credential.0)?;
        Ok(credential)
    }

    pub(super) fn from_tpm2b(plaintext: &[u8]) -> Result<Self, Error> {
        let (credential, trailing) = parse_tpm2b(plaintext).ok_or(Error::Activation)?;
        if !trailing.is_empty() {
            return Err(Error::Activation);
        }
        Ok(Self(*credential))
    }

    pub(super) fn to_tpm2b(&self) -> Zeroizing<[u8; TPM2B_CREDENTIAL_SIZE]> {
        let mut encoded = Zeroizing::new([0; TPM2B_CREDENTIAL_SIZE]);
        let (prefix, payload) = encoded.split_at_mut(size_of::<u16>());
        let len = u16::try_from(CREDENTIAL_SIZE).expect("credential length fits in a u16");
        prefix.copy_from_slice(&len.to_be_bytes());
        payload.copy_from_slice(&self.0);
        encoded
    }

    /// Borrows the credential bytes.
    pub fn as_bytes(&self) -> &[u8; CREDENTIAL_SIZE] {
        &self.0
    }
}

impl From<[u8; CREDENTIAL_SIZE]> for Credential {
    fn from(bytes: [u8; CREDENTIAL_SIZE]) -> Self {
        Self(bytes)
    }
}

// A TPM2B is a big-endian length followed by its payload. Return the rest for the
// next field, and reject lengths outside this TPM profile before splitting.
pub(super) fn parse_tpm2b<const N: usize>(input: &[u8]) -> Option<(&[u8; N], &[u8])> {
    let (size, payload) = input.split_first_chunk::<{ size_of::<u16>() }>()?;
    if usize::from(u16::from_be_bytes(*size)) != N {
        return None;
    }
    payload.split_first_chunk()
}

// The RSA-2048 EK uses template L-1 from the TCG EK Credential Profile v2.7, §5.3.3, Table 4.
// https://cdn.trustedcomputinggroup.org/production/TCG_EK_Credential_Profile_for_TPM_Family_2_0_Level_0_Version_2_7_Pub_cafa3d55b0.pdf#page=43
/// Encodes the RSA-2048 endorsement key's TPMT_PUBLIC area.
pub fn ek_public_area(modulus: &Rsa2048Block) -> Vec<u8> {
    const AES_KEY_BITS: u16 = 128;

    TpmBuffer::with_capacity(RSA_PUBLIC_AREA_CAPACITY)
        .u16_be(TPM_ALG_RSA)
        .u16_be(TPM_ALG_SHA256)
        .u32_be(object_attributes::EK)
        .sized(EK_POLICY.as_ref())
        .u16_be(TPM_ALG_AES)
        .u16_be(AES_KEY_BITS)
        .u16_be(TPM_ALG_CFB)
        .u16_be(TPM_ALG_NULL) // RSA scheme
        .u16_be(Rsa2048Block::BITS)
        .u32_be(DEFAULT_RSA_EXPONENT)
        .sized(modulus.as_ref())
        .into_vec()
}

// The RSA-PSS/SHA-256 AK matches create_ak_public in tss-esapi/src/abstraction/ak.rs.
/// Encodes the RSA-PSS/SHA-256 attestation key's TPMT_PUBLIC area.
pub fn ak_public_area(modulus: &Rsa2048Block) -> Vec<u8> {
    TpmBuffer::with_capacity(RSA_PUBLIC_AREA_CAPACITY)
        .u16_be(TPM_ALG_RSA)
        .u16_be(TPM_ALG_SHA256)
        .u32_be(object_attributes::AK)
        .sized(&[])
        .u16_be(TPM_ALG_NULL) // Symmetric algorithm
        .u16_be(TPM_ALG_RSAPSS)
        .u16_be(TPM_ALG_SHA256)
        .u16_be(Rsa2048Block::BITS)
        .u32_be(DEFAULT_RSA_EXPONENT)
        .sized(modulus.as_ref())
        .into_vec()
}

/// A SHA-256 [Name] or [Qualified Name] of a TPM object.
///
/// The `TPM2B_NAME` payload contains the big-endian SHA-256 algorithm ID followed
/// by the digest. The length prefix is encoded separately.
///
/// [Name]: https://medias.cdn.trustedcomputinggroup.org/production/Trusted_Platform_Module_2_0_Library_Part_1_Version_184_pub_0d89c60386.pdf#page=87
/// [Qualified Name]: https://medias.cdn.trustedcomputinggroup.org/production/Trusted_Platform_Module_2_0_Library_Part_1_Version_184_pub_0d89c60386.pdf#page=187
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TpmName([u8; size_of::<u16>() + Sha256Digest::size()]);

impl TpmName {
    /// The size of the raw Name in bytes.
    pub const fn size() -> usize {
        size_of::<Self>()
    }

    /// Computes the object Name by hashing its marshalled TPMT_PUBLIC area.
    pub fn from_public_area(public_area: &[u8]) -> Self {
        Self::from_digest(Sha256Digest(Sha256::digest(public_area).into()))
    }

    /// Computes the Qualified Name from the parent's encoded Name and this Name.
    ///
    /// For a primary key, supply the hierarchy handle in big-endian order.
    /// For a child key, supply the parent's Qualified Name without its length prefix.
    pub fn qualified_by(&self, parent: &[u8]) -> Self {
        let digest = Sha256::new()
            .chain_update(parent)
            .chain_update(self)
            .finalize();
        Self::from_digest(Sha256Digest(digest.into()))
    }

    fn from_digest(digest: Sha256Digest) -> Self {
        let mut name = [0; Self::size()];
        let (algorithm, hash) = name.split_at_mut(size_of::<u16>());
        algorithm.copy_from_slice(&TPM_ALG_SHA256.to_be_bytes());
        hash.copy_from_slice(digest.as_ref());
        Self(name)
    }
}

impl AsRef<[u8]> for TpmName {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl TryFrom<&[u8]> for TpmName {
    type Error = Error;

    /// Parses a raw `TPM_ALG_SHA256` identifier and SHA-256 digest.
    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let name: [u8; Self::size()] = bytes.try_into().map_err(|_| Error::InvalidName)?;
        if !name.starts_with(&TPM_ALG_SHA256.to_be_bytes()) {
            return Err(Error::InvalidName);
        }
        Ok(Self(name))
    }
}

/// The wire-encoded TPM `TPMS_ATTEST` quote payload signed by the attestation key.
pub struct TpmsAttest(Vec<u8>);

impl TpmsAttest {
    /// Encodes a quote of the given SHA-256 PCR bank starting at PCR0.
    ///
    /// # Errors
    /// Qualifying data may contain at most 64 bytes and the bank must contain
    /// between 1 and 32 PCRs.
    pub fn quote(
        signer: &TpmName,
        qualification: &[u8],
        clock: u64,
        pcrs: &[Sha256Digest],
    ) -> Result<Self, Error> {
        if qualification.len() > MAX_QUOTE_QUALIFICATION_SIZE {
            return Err(Error::QualificationTooLarge);
        }
        if !(1..=usize::from(MAX_PCR_COUNT)).contains(&pcrs.len()) {
            return Err(Error::InvalidPcrCount(pcrs.len()));
        }

        let (bitmap, select_size) = mat_pcr_selection(pcrs.len());
        let mut hash = Sha256::new();
        for pcr in pcrs {
            hash.update(pcr);
        }
        let digest = hash.finalize();

        let message = TpmBuffer::with_capacity(160)
            .u32_be(TPM_GENERATED_VALUE)
            .u16_be(TPM_ST_ATTEST_QUOTE)
            .sized(signer.as_ref())
            .sized(qualification)
            .u64_be(clock)
            .u32_be(MAT_QUOTE_RESET_COUNT)
            .u32_be(MAT_QUOTE_RESTART_COUNT)
            .byte(MAT_QUOTE_CLOCK_SAFE)
            .u64_be(MAT_QUOTE_FIRMWARE_VERSION)
            .u32_be(MAT_QUOTE_PCR_BANK_COUNT)
            .u16_be(TPM_ALG_SHA256)
            .byte(select_size)
            .bytes(&bitmap[..usize::from(select_size)])
            .sized(&digest)
            .into_vec();
        Ok(Self(message))
    }
}

// Callers supply a PCR count from 1 through MAX_PCR_COUNT. PCR 0 is the low bit
// of the first byte. Keep the PC Client profile's three-byte minimum
// (TPM_PT_PCR_SELECT_MIN) even for small selections.
// https://medias.cdn.trustedcomputinggroup.org/production/PC_Client_Specific_Platform_TPM_Profile_for_TPM_2p0_Version_1p06_pub_dfe1482304.pdf#page=16
pub(super) fn mat_pcr_selection(pcr_count: usize) -> ([u8; size_of::<u32>()], u8) {
    let bitmap = (u32::MAX >> (usize::from(MAX_PCR_COUNT) - pcr_count)).to_le_bytes();
    let select_size = if pcr_count <= 24 { 3 } else { 4 };
    (bitmap, select_size)
}

impl AsRef<[u8]> for TpmsAttest {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<TpmsAttest> for Vec<u8> {
    fn from(attest: TpmsAttest) -> Self {
        attest.0
    }
}

/// The wire-encoded TPM `TPMT_SIGNATURE` carrying an RSA-PSS/SHA-256 signature.
pub struct TpmtSignature(Vec<u8>);

impl TpmtSignature {
    /// Encodes a full-width RSA-2048 signature with the RSA-PSS and SHA-256 identifiers.
    pub fn rsa_pss_sha256(raw: &Rsa2048Block) -> Self {
        let signature = TpmBuffer::with_capacity(3 * size_of::<u16>() + Rsa2048Block::size())
            .u16_be(TPM_ALG_RSAPSS)
            .u16_be(TPM_ALG_SHA256)
            .sized(raw.as_ref())
            .into_vec();
        Self(signature)
    }
}

impl AsRef<[u8]> for TpmtSignature {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<TpmtSignature> for Vec<u8> {
    fn from(signature: TpmtSignature) -> Self {
        signature.0
    }
}

/// A byte buffer for sequentially encoding TPM structures and event logs.
#[derive(Default)]
#[must_use]
pub struct TpmBuffer(Vec<u8>);

impl TpmBuffer {
    /// Creates an empty buffer with space for at least `capacity` bytes.
    pub fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }

    /// Appends raw bytes.
    pub fn bytes(mut self, bytes: &[u8]) -> Self {
        self.0.extend_from_slice(bytes);
        self
    }

    /// Appends a single byte.
    pub fn byte(self, value: u8) -> Self {
        self.bytes(&[value])
    }

    /// Appends a little-endian 16-bit integer.
    pub fn u16_le(self, value: u16) -> Self {
        self.bytes(&value.to_le_bytes())
    }

    /// Appends a little-endian 32-bit integer.
    pub fn u32_le(self, value: u32) -> Self {
        self.bytes(&value.to_le_bytes())
    }

    /// Appends a little-endian 32-bit byte length followed by the payload.
    ///
    /// # Panics
    /// Panics if the payload is larger than `u32::MAX` bytes.
    pub fn sized_u32_le(self, bytes: &[u8]) -> Self {
        let len = u32::try_from(bytes.len()).expect("TPM field length fits in a u32");
        self.u32_le(len).bytes(bytes)
    }

    fn u16_be(self, value: u16) -> Self {
        self.bytes(&value.to_be_bytes())
    }

    fn u32_be(self, value: u32) -> Self {
        self.bytes(&value.to_be_bytes())
    }

    fn u64_be(self, value: u64) -> Self {
        self.bytes(&value.to_be_bytes())
    }

    fn sized(self, bytes: &[u8]) -> Self {
        // All sized fields are at most 256 bytes, including caller-validated qualification.
        let len = u16::try_from(bytes.len()).expect("TPM field length fits in a u16");
        self.u16_be(len).bytes(bytes)
    }

    /// Returns the encoded bytes.
    pub fn into_vec(self) -> Vec<u8> {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use sha2::{Digest as _, Sha256};

    use super::{
        CREDENTIAL_SIZE, Credential, CredentialChallenge, EK_POLICY, MAX_PCR_COUNT, TPM_ALG_SHA256,
        TpmBuffer, TpmName, TpmsAttest, ak_public_area, ek_public_area,
    };
    use crate::{Error, Rsa2048Block, Sha256Digest};

    #[test]
    fn parses_only_a_raw_sha256_name() {
        const TPM_ALG_SHA384: u16 = 0x000c;

        let name = TpmName::from_public_area(b"AK public area");
        let bytes = name.as_ref();
        assert_eq!(TpmName::try_from(bytes).unwrap(), name);

        let mut wrong_algorithm = bytes.to_vec();
        wrong_algorithm[..size_of::<u16>()].copy_from_slice(&TPM_ALG_SHA384.to_be_bytes());
        let length_prefixed = TpmBuffer::default().sized(bytes).into_vec();
        for invalid in [
            &bytes[..bytes.len() - 1],
            wrong_algorithm.as_slice(),
            length_prefixed.as_slice(),
        ] {
            assert!(matches!(
                TpmName::try_from(invalid),
                Err(Error::InvalidName)
            ));
        }
    }

    #[test]
    fn challenge_requires_exact_hmac_ciphertext_and_seed_lengths() {
        let integrity_hmac = [0x11; Sha256Digest::size()];
        let encrypted_credential = [0x22; size_of::<u16>() + CREDENTIAL_SIZE];
        let encrypted_seed = [0x33; Rsa2048Block::size()];
        let blob = TpmBuffer::default()
            .sized(&integrity_hmac)
            .bytes(&encrypted_credential)
            .into_vec();
        let challenge = CredentialChallenge::parse(&blob, &encrypted_seed).unwrap();
        assert_eq!(challenge.integrity_hmac, integrity_hmac);
        assert_eq!(challenge.encrypted_credential, encrypted_credential);
        assert_eq!(challenge.encrypted_seed.as_ref(), &encrypted_seed);

        let wrong_hmac_length = TpmBuffer::with_capacity(blob.len())
            .u16_be(u16::try_from(integrity_hmac.len() + 1).unwrap())
            .bytes(&integrity_hmac)
            .bytes(&encrypted_credential)
            .into_vec();
        let trailing = [blob.as_slice(), &[0]].concat();
        for (case, malformed_blob) in [
            ("truncated length prefix", &blob[..size_of::<u16>() - 1]),
            ("incorrect HMAC length", wrong_hmac_length.as_slice()),
            ("truncated ciphertext", &blob[..blob.len() - 1]),
            ("trailing bytes", trailing.as_slice()),
        ] {
            assert!(
                matches!(
                    CredentialChallenge::parse(malformed_blob, &encrypted_seed),
                    Err(Error::ChallengeFormat)
                ),
                "{case}"
            );
        }
        for malformed_seed in [
            &encrypted_seed[..encrypted_seed.len() - 1],
            &[0; Rsa2048Block::size() + 1],
        ] {
            assert!(matches!(
                CredentialChallenge::parse(&blob, malformed_seed),
                Err(Error::ChallengeFormat)
            ));
        }
    }

    #[test]
    fn plaintext_credential_requires_exact_tpm2b_length() {
        let payload = [0xa5; CREDENTIAL_SIZE];
        let plaintext = TpmBuffer::default().sized(&payload).into_vec();
        assert_eq!(
            Credential::from_tpm2b(&plaintext).unwrap().as_bytes(),
            &payload
        );

        let wrong_length = TpmBuffer::with_capacity(plaintext.len())
            .u16_be(u16::try_from(payload.len() - 1).unwrap())
            .bytes(&payload)
            .into_vec();
        let trailing = [plaintext.as_slice(), &[0]].concat();
        for (case, malformed_plaintext) in [
            ("incorrect declared length", wrong_length.as_slice()),
            ("truncated payload", &plaintext[..plaintext.len() - 1]),
            ("trailing bytes", trailing.as_slice()),
        ] {
            assert!(
                matches!(
                    Credential::from_tpm2b(malformed_plaintext),
                    Err(Error::Activation)
                ),
                "{case}"
            );
        }
    }

    #[test]
    fn ek_policy_matches_tcg_policy_a() {
        assert_eq!(
            hex::encode(*EK_POLICY),
            "837197674484b3f81a90cc8d46a5d724fd52d76e06520b64f2a1da1b331469aa"
        );
    }

    #[test]
    fn ek_public_area_encodes_the_endorsement_key_template() {
        let mut modulus = [0xa5; Rsa2048Block::size()];
        *modulus.last_mut().unwrap() = 0x5a;
        let ek = ek_public_area(&Rsa2048Block(modulus));
        assert_eq!(
            &ek[..10],
            &[0x00, 0x01, 0x00, 0x0b, 0x00, 0x03, 0x00, 0xb2, 0x00, 0x20]
        );
        assert_eq!(&ek[10..42], EK_POLICY.as_ref());
        // After the 32-byte policy, the EK encodes AES-128-CFB and a null RSA scheme.
        assert_eq!(
            &ek[42..50],
            &[0x00, 0x06, 0x00, 0x80, 0x00, 0x43, 0x00, 0x10]
        );
        // RSA-2048, default exponent, and a 256-byte modulus.
        assert_eq!(
            &ek[50..58],
            &[0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00]
        );
        assert_eq!(&ek[58..], &modulus);
    }

    #[test]
    fn ak_public_area_encodes_the_attestation_key_template() {
        let mut modulus = [0x5a; Rsa2048Block::size()];
        *modulus.last_mut().unwrap() = 0xa5;
        let ak = ak_public_area(&Rsa2048Block(modulus));
        assert_eq!(
            &ak[..10],
            &[0x00, 0x01, 0x00, 0x0b, 0x00, 0x05, 0x00, 0x72, 0x00, 0x00]
        );
        // The empty policy is followed by a null symmetric algorithm and RSA-PSS/SHA-256.
        assert_eq!(&ak[10..16], &[0x00, 0x10, 0x00, 0x16, 0x00, 0x0b]);
        assert_eq!(
            &ak[16..24],
            &[0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00]
        );
        assert_eq!(&ak[24..], &modulus);
    }

    #[test]
    fn name_hashes_the_public_area_and_qualified_name_hashes_parent_first() {
        const SHA256_PREFIX: &[u8] = &[0x00, 0x0b];
        let modulus = Rsa2048Block([0xa5; Rsa2048Block::size()]);
        let public_area = ek_public_area(&modulus);
        let name = TpmName::from_public_area(&public_area);
        let digest = Sha256::digest(&public_area);
        let expected_name = [SHA256_PREFIX, digest.as_slice()].concat();
        assert_eq!(TpmName::size(), 34);
        assert_eq!(name.as_ref(), expected_name.as_slice());

        let parent = [0x40, 0x00, 0x00, 0x0b]; // TPM_RH_ENDORSEMENT
        let qualified_name = name.qualified_by(&parent);
        let digest = Sha256::digest([parent.as_slice(), expected_name.as_slice()].concat());
        let expected_qualified_name = [SHA256_PREFIX, digest.as_slice()].concat();
        assert_eq!(qualified_name.as_ref(), expected_qualified_name.as_slice());
    }

    #[test]
    fn quote_selection_and_digest_cover_the_configured_bank() {
        // TPML_PCR_SELECTION follows the header with a 34-byte signer and empty qualification.
        const SELECTION_OFFSET: usize = 69;
        let cases: &[(u8, &[u8])] = &[
            (1, &[0x01, 0x00, 0x00]),
            (12, &[0xff, 0x0f, 0x00]),
            (24, &[0xff, 0xff, 0xff]),
            (25, &[0xff, 0xff, 0xff, 0x01]),
            (32, &[0xff, 0xff, 0xff, 0xff]),
        ];
        let ek_modulus = Rsa2048Block([0xa5; Rsa2048Block::size()]);
        let ak_modulus = Rsa2048Block([0x5a; Rsa2048Block::size()]);
        let parent = TpmName::from_public_area(&ek_public_area(&ek_modulus))
            .qualified_by(&[0x40, 0x00, 0x00, 0x0b]);
        let signer =
            TpmName::from_public_area(&ak_public_area(&ak_modulus)).qualified_by(parent.as_ref());
        for &(pcr_count, bitmap) in cases {
            let pcrs: Vec<_> = (0..pcr_count)
                .map(|index| Sha256Digest::from_bytes([index; Sha256Digest::size()]))
                .collect();
            let message = TpmsAttest::quote(&signer, &[], 0x0102_0304_0506_0708, &pcrs).unwrap();
            let message = message.as_ref();
            assert_eq!(&message[6..8], &[0x00, 0x22]);
            assert_eq!(&message[8..42], signer.as_ref());
            // The clock follows the empty qualification in TPMS_ATTEST.
            assert_eq!(&message[44..52], &[1, 2, 3, 4, 5, 6, 7, 8]);
            let (selection, digest) = message[SELECTION_OFFSET..].split_at(7 + bitmap.len());
            assert_eq!(&selection[..6], &[0, 0, 0, 1, 0x00, 0x0b]);
            assert_eq!(usize::from(selection[6]), bitmap.len());
            assert_eq!(&selection[7..], bitmap);

            let pcr_bytes: Vec<u8> = pcrs.iter().flat_map(|pcr| pcr.0).collect();
            let expected = Sha256::digest(pcr_bytes);
            assert_eq!(&digest[..2], &32_u16.to_be_bytes());
            assert_eq!(&digest[2..], expected.as_slice());
        }
    }

    #[test]
    fn encodes_length_prefixed_event_data() {
        let payload = b"boot";
        let encoded = TpmBuffer::default()
            .u16_le(TPM_ALG_SHA256)
            .sized_u32_le(payload)
            .into_vec();
        let tag = TPM_ALG_SHA256.to_le_bytes();
        let length = u32::try_from(payload.len()).unwrap().to_le_bytes();
        assert_eq!(encoded, [tag.as_slice(), &length, payload].concat());
    }

    #[test]
    fn quote_rejects_unsupported_input_lengths() {
        let signer = TpmName::from_public_area(b"test");
        let pcr = [Sha256Digest::ZERO];
        assert!(TpmsAttest::quote(&signer, &[0; 64], 0, &pcr).is_ok());
        assert!(matches!(
            TpmsAttest::quote(&signer, &[0; 65], 0, &pcr),
            Err(Error::QualificationTooLarge)
        ));

        for pcr_count in [0, usize::from(MAX_PCR_COUNT) + 1] {
            let pcrs = vec![Sha256Digest::ZERO; pcr_count];
            assert!(matches!(
                TpmsAttest::quote(&signer, &[], 0, &pcrs),
                Err(Error::InvalidPcrCount(count)) if count == pcr_count
            ));
        }
    }
}
