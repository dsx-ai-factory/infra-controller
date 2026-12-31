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

use std::process::Command;
use std::{fs, io};

use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::rsa::{KeyPair, KeySize, OaepPrivateDecryptingKey, PrivateDecryptingKey};
use aws_lc_rs::signature::KeyPair as _;
use base64::prelude::*;
use tempfile::TempDir;

use super::CredentialSeed;
use crate::{CREDENTIAL_SIZE, Credential, Rsa2048Block, TpmName, ak_public_area};

#[test]
fn wrap_matches_tpm2_tools_for_the_same_seed() {
    const CREDENTIAL: [u8; CREDENTIAL_SIZE] = [0x2a; CREDENTIAL_SIZE];
    let workspace = TempDir::new().unwrap();
    let directory = workspace.path();
    let ek = PrivateDecryptingKey::generate(KeySize::Rsa2048).unwrap();
    let ek_der = ek.public_key().as_der().unwrap();
    let mut pem = b"-----BEGIN PUBLIC KEY-----\n".to_vec();
    for line in BASE64_STANDARD
        .encode(ek_der.as_ref())
        .as_bytes()
        .chunks(64)
    {
        pem.extend_from_slice(line);
        pem.push(b'\n');
    }
    pem.extend_from_slice(b"-----END PUBLIC KEY-----\n");
    fs::write(directory.join("ek.pem"), pem).unwrap();
    fs::write(directory.join("credential"), CREDENTIAL).unwrap();

    let ak = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let ak_modulus =
        Rsa2048Block::try_from(ak.public_key().modulus().big_endian_without_leading_zero())
            .unwrap();
    let ak_name = TpmName::from_public_area(&ak_public_area(&ak_modulus));
    let output = Command::new("tpm2")
        .current_dir(directory)
        .args([
            "makecredential",
            "--tcti=none",
            "-G",
            "rsa",
            "-u",
            "ek.pem",
            "-n",
            &hex::encode(ak_name),
            "-s",
            "credential",
            "-o",
            "challenge",
        ])
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("skipping credential wrapping comparison because tpm2-tools is unavailable");
            return;
        }
        Err(error) => panic!("could not launch tpm2: {error}"),
    };
    assert!(
        output.status.success(),
        "tpm2 makecredential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The tools file prepends the magic and version, and wraps both native fields in TPM2Bs.
    let bytes = fs::read(directory.join("challenge")).unwrap();
    let fields = bytes
        .strip_prefix(b"\xba\xdc\xc0\xde\0\0\0\x01")
        .expect("tpm2-tools credential file magic and version");
    let (reference_blob, fields) = take_tpm2b(fields);
    let (encrypted_seed, trailing) = take_tpm2b(fields);
    assert!(trailing.is_empty());

    // Reuse the external tool's random seed to compare the deterministic inner wrapping.
    let ek = OaepPrivateDecryptingKey::new(ek).unwrap();
    let encrypted_seed = Rsa2048Block::try_from(encrypted_seed).unwrap();
    let seed = CredentialSeed::decrypt(&ek, &encrypted_seed).unwrap();
    let blob = seed.wrap(&Credential::from(CREDENTIAL), &ak_name).unwrap();
    assert_eq!(blob.as_slice(), reference_blob);
}

fn take_tpm2b(bytes: &[u8]) -> (&[u8], &[u8]) {
    let (size, bytes) = bytes.split_first_chunk().expect("TPM2B size");
    bytes
        .split_at_checked(usize::from(u16::from_be_bytes(*size)))
        .expect("complete TPM2B payload")
}
