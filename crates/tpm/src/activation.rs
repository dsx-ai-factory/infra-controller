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

//! Protect and recover a verifier's credential for an EK and a named AK.
//!
//! [TPM 2.0 Library, Part 1, §22.3–22.5](https://medias.cdn.trustedcomputinggroup.org/production/Trusted_Platform_Module_2_0_Library_Part_1_Version_184_pub_0d89c60386.pdf#page=178).
//!
//! Modified to use AWS-LC for RSA-OAEP, HMAC, and AES-CFB.

use aws_lc_rs::cipher::{
    AES_128, AES_128_KEY_LEN, DecryptingKey, DecryptionContext, EncryptingKey, EncryptionContext,
    UnboundCipherKey,
};
use aws_lc_rs::hmac::{self, HMAC_SHA256};
use aws_lc_rs::iv::FixedLength;
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::rsa::{
    OAEP_SHA256_MGF1SHA256, OaepPrivateDecryptingKey, OaepPublicEncryptingKey, PublicEncryptingKey,
};
use rustls_pki_types::SubjectPublicKeyInfoDer;
use zeroize::Zeroizing;

use crate::wire::{Credential, CredentialChallenge};
use crate::{Error, Rsa2048Block, Sha256Digest, TpmName};

// The TPM uses the terminating NUL as part of the RSA-OAEP label.
const IDENTITY_LABEL: &[u8] = b"IDENTITY\0";

// TPM credential protection uses a zero IV and a fresh storage key for each challenge.
const CREDENTIAL_IV: [u8; AES_128.block_len()] = [0; AES_128.block_len()];

/// A TPM `MakeCredential` challenge in the two raw RPC fields.
pub struct EncryptedCredential {
    /// The `TPMS_ID_OBJECT` contents with the integrity MAC and encrypted credential.
    pub cred_blob: Vec<u8>,
    /// The encrypted seed, encoded at the full modulus width of the RSA EK.
    pub encrypted_secret: Vec<u8>,
}

/// Protects a credential for an RSA endorsement key and a SHA-256 AK Name.
///
/// Uses the TPM SHA-256 and AES-128-CFB credential protection profile. Both
/// fields omit the outer TPM2B lengths and can go directly into the RPC.
///
/// # Errors
/// Returns an error if the SPKI does not contain a supported RSA key, random
/// bytes cannot be generated, or a cryptographic operation fails.
pub fn make_credential(
    ek: &SubjectPublicKeyInfoDer<'_>,
    ak_name: &TpmName,
    credential: &Credential,
) -> Result<EncryptedCredential, Error> {
    let ek = PublicEncryptingKey::from_der(ek.as_ref()).map_err(Error::InvalidEndorsementKey)?;
    let ek = OaepPublicEncryptingKey::new(ek)?;
    let mut seed = Zeroizing::new([0; Sha256Digest::size()]);
    SystemRandom::new().fill(seed.as_mut())?;

    let mut encrypted_secret = vec![0; ek.ciphertext_size()];
    let ciphertext_len = ek
        .encrypt(
            &OAEP_SHA256_MGF1SHA256,
            seed.as_ref(),
            &mut encrypted_secret,
            Some(IDENTITY_LABEL),
        )?
        .len();
    encrypted_secret.truncate(ciphertext_len);
    let cred_blob = CredentialSeed::from_bytes(&seed).wrap(credential, ak_name)?;

    Ok(EncryptedCredential {
        cred_blob,
        encrypted_secret,
    })
}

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
        let authenticated = credential_integrity_input(&self.encrypted_credential, ak_name);
        hmac::verify(integrity_key, &authenticated, &self.integrity_hmac)
            .map_err(|_| Error::Activation)
    }

    fn decrypt_credential(self, storage_key: UnboundCipherKey) -> Result<Credential, Error> {
        let cipher = DecryptingKey::cfb128(storage_key)?;

        let zero_iv = DecryptionContext::Iv128(FixedLength::from(&CREDENTIAL_IV));
        let mut data = Zeroizing::new(self.encrypted_credential);
        let plaintext = cipher.decrypt(data.as_mut(), zero_iv)?;
        Credential::from_tpm2b(plaintext)
    }
}

fn credential_integrity_input(encrypted_credential: &[u8], ak_name: &TpmName) -> Vec<u8> {
    [encrypted_credential, ak_name.as_ref()].concat()
}

/// The seed serves as the HMAC key for both TPM key derivations.
struct CredentialSeed {
    kdf_key: hmac::Key,
}

impl CredentialSeed {
    fn from_bytes(seed: &[u8; Sha256Digest::size()]) -> Self {
        Self {
            kdf_key: hmac::Key::new(HMAC_SHA256, seed),
        }
    }

    fn decrypt(
        ek: &OaepPrivateDecryptingKey,
        encrypted_seed: &Rsa2048Block,
    ) -> Result<Self, Error> {
        // AWS-LC needs a full RSA block of output space. Only the returned slice is the seed.
        let mut oaep_output = Zeroizing::new(Rsa2048Block::ZERO);
        let seed: &[u8] = ek
            .decrypt(
                &OAEP_SHA256_MGF1SHA256,
                encrypted_seed.as_ref(),
                oaep_output.as_mut(),
                Some(IDENTITY_LABEL),
            )
            .map_err(|_| Error::Activation)?;
        Ok(Self::from_bytes(
            seed.try_into().map_err(|_| Error::Activation)?,
        ))
    }

    fn wrap(&self, credential: &Credential, ak_name: &TpmName) -> Result<Vec<u8>, Error> {
        let cipher = EncryptingKey::cfb128(self.storage_key(ak_name)?)?;
        let zero_iv = EncryptionContext::Iv128(FixedLength::from(&CREDENTIAL_IV));
        let mut encrypted_credential = credential.to_tpm2b();
        cipher.less_safe_encrypt(encrypted_credential.as_mut(), zero_iv)?;

        let authenticated = credential_integrity_input(encrypted_credential.as_ref(), ak_name);
        let mut integrity_hmac = [0; Sha256Digest::size()];
        hmac::sign_to_buffer(&self.integrity_key()?, &authenticated, &mut integrity_hmac)?;
        Ok(CredentialChallenge::encode_blob(
            &integrity_hmac,
            &encrypted_credential,
        ))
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

#[cfg(all(test, target_os = "linux"))]
mod tests;

#[cfg(test)]
mod unit_tests {
    use aws_lc_rs::encoding::AsDer;
    use aws_lc_rs::rsa::{KeySize, OaepPrivateDecryptingKey, PrivateDecryptingKey};
    use rustls_pki_types::SubjectPublicKeyInfoDer;

    use crate::{Credential, CredentialChallenge, Error, TpmName, make_credential};

    #[test]
    fn make_credential_binds_the_ak_name_with_a_fresh_seed() {
        let ek = PrivateDecryptingKey::generate(KeySize::Rsa2048).unwrap();
        let public_key = ek.public_key().as_der().unwrap();
        let public_key = SubjectPublicKeyInfoDer::from(public_key.as_ref());
        let ek = OaepPrivateDecryptingKey::new(ek).unwrap();
        let ak_name = TpmName::from_public_area(b"AK public area");
        let other_ak_name = TpmName::from_public_area(b"different AK public area");
        let credential = Credential::generate().unwrap();

        let challenge = make_credential(&public_key, &ak_name, &credential).unwrap();
        let later_challenge = make_credential(&public_key, &ak_name, &credential).unwrap();
        assert_ne!(challenge.cred_blob, later_challenge.cred_blob);
        assert_ne!(challenge.encrypted_secret, later_challenge.encrypted_secret);

        let matching_challenge =
            CredentialChallenge::parse(&challenge.cred_blob, &challenge.encrypted_secret).unwrap();
        let recovered = matching_challenge.activate(&ek, &ak_name).unwrap();
        assert_eq!(recovered.as_bytes(), credential.as_bytes());

        let mismatched_challenge =
            CredentialChallenge::parse(&challenge.cred_blob, &challenge.encrypted_secret).unwrap();
        assert!(matches!(
            mismatched_challenge.activate(&ek, &other_ak_name),
            Err(Error::Activation)
        ));
    }

    #[test]
    fn make_credential_uses_the_rsa_modulus_width() {
        let ek = PrivateDecryptingKey::generate(KeySize::Rsa3072).unwrap();
        let public_key = ek.public_key().as_der().unwrap();
        let public_key = SubjectPublicKeyInfoDer::from(public_key.as_ref());
        let ak_name = TpmName::from_public_area(b"AK public area");
        let credential = Credential::generate().unwrap();

        let challenge = make_credential(&public_key, &ak_name, &credential).unwrap();
        assert_eq!(challenge.encrypted_secret.len(), KeySize::Rsa3072.len());
    }
}
