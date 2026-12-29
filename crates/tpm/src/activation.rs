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

//! Recover the verifier's credential for this EK and the named AK.
//!
//! [TPM 2.0 Library, Part 1, §22.3–22.5](https://medias.cdn.trustedcomputinggroup.org/production/Trusted_Platform_Module_2_0_Library_Part_1_Version_184_pub_0d89c60386.pdf#page=178).
//!
//! Modified to use AWS-LC for RSA-OAEP, HMAC, and AES-CFB.

use aws_lc_rs::cipher::{
    AES_128, AES_128_KEY_LEN, DecryptingKey, DecryptionContext, UnboundCipherKey,
};
use aws_lc_rs::hmac::{self, HMAC_SHA256};
use aws_lc_rs::iv::FixedLength;
use aws_lc_rs::rsa::{OAEP_SHA256_MGF1SHA256, OaepPrivateDecryptingKey};
use zeroize::Zeroizing;

use crate::wire::{Credential, CredentialChallenge};
use crate::{Error, Rsa2048Block, Sha256Digest, TpmName};

impl CredentialChallenge {
    /// The verifier chooses a secret credential. `MakeCredential` encrypts a fresh seed
    /// with the public EK and derives separate integrity and storage keys from the seed.
    ///
    /// The TPM recovers the seed with its private EK. It uses the loaded AK's Name
    /// twice, first to verify the HMAC over the ciphertext and Name, then to derive
    /// the storage key that decrypts the credential.
    ///
    /// # Errors
    /// Returns an error if the EK is not RSA-2048, the seed cannot be recovered,
    /// or the credential does not authenticate for the AK Name.
    pub fn activate(
        self,
        ek: &OaepPrivateDecryptingKey,
        ak_name: &TpmName,
    ) -> Result<Credential, Error> {
        if ek.key_size_bytes() != Rsa2048Block::size() {
            return Err(Error::Activation);
        }
        let seed = CredentialSeed::decrypt(ek, &self.encrypted_seed)?;
        self.verify_integrity(&seed.integrity_key()?, ak_name)?;
        self.decrypt_credential(seed.storage_key(ak_name)?)
    }

    // The HMAC covers the ciphertext and the intended AK's Name. A different AK fails
    // this check before the TPM decrypts the credential.
    fn verify_integrity(&self, integrity_key: &hmac::Key, ak_name: &TpmName) -> Result<(), Error> {
        let authenticated = [self.encrypted_credential.as_slice(), ak_name.as_ref()].concat();
        hmac::verify(integrity_key, &authenticated, &self.integrity_hmac)
            .map_err(|_| Error::Activation)
    }

    fn decrypt_credential(self, storage_key: UnboundCipherKey) -> Result<Credential, Error> {
        let cipher = DecryptingKey::cfb128(storage_key)?;

        // TPM credential protection specifies a zero IV for AES-CFB (Part 1, §22.4).
        let zero_iv = DecryptionContext::Iv128(FixedLength::from(&[0; AES_128.block_len()]));
        let mut data = Zeroizing::new(self.encrypted_credential);
        let plaintext = cipher.decrypt(data.as_mut(), zero_iv)?;
        Credential::from_tpm2b(plaintext)
    }
}

/// The recovered seed serves as the HMAC key for both TPM key derivations.
struct CredentialSeed {
    kdf_key: hmac::Key,
}

impl CredentialSeed {
    fn decrypt(
        ek: &OaepPrivateDecryptingKey,
        encrypted_seed: &Rsa2048Block,
    ) -> Result<Self, Error> {
        // The terminating NUL is part of the TPM's RSA-OAEP label for MakeCredential.
        const IDENTITY_LABEL: &[u8] = b"IDENTITY\0";

        // AWS-LC needs a full RSA block of output space. Only the returned slice is the seed.
        let mut oaep_output = Zeroizing::new(Rsa2048Block::ZERO);
        let seed = ek
            .decrypt(
                &OAEP_SHA256_MGF1SHA256,
                encrypted_seed.as_ref(),
                oaep_output.as_mut(),
                Some(IDENTITY_LABEL),
            )
            .map_err(|_| Error::Activation)?;
        if seed.len() != Sha256Digest::size() {
            return Err(Error::Activation);
        }
        Ok(Self {
            kdf_key: hmac::Key::new(HMAC_SHA256, seed),
        })
    }

    fn integrity_key(&self) -> Result<hmac::Key, Error> {
        let key = self.kdfa::<{ Sha256Digest::size() }>(b"INTEGRITY", &[])?;
        Ok(hmac::Key::new(HMAC_SHA256, key.as_ref()))
    }

    fn storage_key(&self, ak_name: &TpmName) -> Result<UnboundCipherKey, Error> {
        let key = self.kdfa::<AES_128_KEY_LEN>(b"STORAGE", ak_name.as_ref())?;
        Ok(UnboundCipherKey::new(&AES_128, key.as_ref())?)
    }

    /// TPM KDFa derives independent keys by label. Only the storage key includes the AK
    /// Name in its context. Each derivation needs a single HMAC-SHA256 output block.
    /// [TPM 2.0 Library, Part 1, §9.4.10.2](https://medias.cdn.trustedcomputinggroup.org/production/Trusted_Platform_Module_2_0_Library_Part_1_Version_184_pub_0d89c60386.pdf#page=50).
    fn kdfa<const KEY_BYTES: usize>(
        &self,
        label: &[u8],
        context: &[u8],
    ) -> Result<Zeroizing<[u8; KEY_BYTES]>, Error> {
        const FIRST_COUNTER: u32 = 1;
        const { assert!(KEY_BYTES <= Sha256Digest::size()) }

        let key_bits = u32::try_from(KEY_BYTES).expect("one SHA-256 block fits in u32") * u8::BITS;
        let input = [
            FIRST_COUNTER.to_be_bytes().as_slice(),
            label,
            b"\0",
            context,
            &key_bits.to_be_bytes(),
        ]
        .concat();
        let mut block = Zeroizing::new([0; Sha256Digest::size()]);
        hmac::sign_to_buffer(&self.kdf_key, &input, block.as_mut())?;
        let mut key = Zeroizing::new([0; KEY_BYTES]);
        key.copy_from_slice(&block[..KEY_BYTES]);
        Ok(key)
    }
}
