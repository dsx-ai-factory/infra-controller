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

//! Independent interoperability checks with tpm2-tools.
//!
//! Adapted the MakeCredential transport decoder for direct invocation of tpm2-tools.

#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;
use std::{fs, io};

use aws_lc_rs::rsa::KeySize;
use base64::prelude::*;
use tempfile::TempDir;
use tpm_mock::{AttestationContext, Error, LabCa, Quote, Sha256Digest, Tpm};

const HOST: &str = "02:00:00:00:00:01";
const CREDENTIAL: [u8; 32] = [0x2a; 32];
const QUALIFICATION: [u8; 24] = [0x39; 24];
const PCR_COUNT: u8 = 17;

fn tpm2_available() -> bool {
    match Command::new("tpm2").arg("--version").output() {
        Ok(output) => {
            assert_success(output);
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!(
                "skipping the independent compatibility test because tpm2-tools is unavailable"
            );
            false
        }
        Err(error) => panic!("could not launch tpm2: {error}"),
    }
}

fn make_credential(directory: &Path, attestation: &AttestationContext) -> (Vec<u8>, Vec<u8>) {
    let ek_len = u16::try_from(attestation.ek_public().len()).unwrap();
    let mut ek = ek_len.to_be_bytes().to_vec();
    ek.extend_from_slice(attestation.ek_public());
    fs::write(directory.join("ek.pub"), ek).unwrap();
    fs::write(directory.join("credential"), CREDENTIAL).unwrap();
    let output = Command::new("tpm2")
        .current_dir(directory)
        .args([
            "makecredential",
            "--tcti=none",
            "-u",
            "ek.pub",
            "-s",
            "credential",
            "-n",
            &hex::encode(attestation.ak_name()),
            "-o",
            "challenge",
        ])
        .output()
        .unwrap();
    assert_success(output);

    let bytes = fs::read(directory.join("challenge")).unwrap();
    let (magic, fields) = bytes.split_first_chunk().expect("tpm2-tools file magic");
    assert_eq!(u32::from_be_bytes(*magic), 0xbadc_c0de);
    let (version, fields) = fields.split_first_chunk().expect("tpm2-tools file version");
    assert_eq!(u32::from_be_bytes(*version), 1);

    let (id_object, fields) = take_tpm2b(fields);
    // The ID object contains a TPM2B integrity digest and an encrypted TPM2B credential.
    let integrity_size = size_of::<u16>() + Sha256Digest::size();
    let encrypted_credential_size = size_of::<u16>() + CREDENTIAL.len();
    assert_eq!(id_object.len(), integrity_size + encrypted_credential_size);

    let (encrypted_seed, trailing) = take_tpm2b(fields);
    assert_eq!(encrypted_seed.len(), KeySize::Rsa2048.len());
    assert!(trailing.is_empty());
    (id_object.to_vec(), encrypted_seed.to_vec())
}

fn take_tpm2b(bytes: &[u8]) -> (&[u8], &[u8]) {
    let (size, bytes) = bytes.split_first_chunk().expect("TPM2B size");
    bytes
        .split_at_checked(usize::from(u16::from_be_bytes(*size)))
        .expect("complete TPM2B payload")
}

fn assert_success(output: Output) {
    assert!(
        output.status.success(),
        "tpm2-tools failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn checker_public_key(ak: &[u8]) -> Vec<u8> {
    // This PEM form works with tpm2-tools 5.6, which selects RSA padding
    // from the public key type, and tpm2-tools 5.7.
    // Encode the TPM's 2048-bit modulus as an id-RSASSA-PSS SubjectPublicKeyInfo.
    let mut der = vec![
        0x30, 0x82, 0x01, 0x20, // SubjectPublicKeyInfo SEQUENCE
        0x30, 0x0b, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01,
        0x0a, // AlgorithmIdentifier
        0x03, 0x82, 0x01, 0x0f, 0x00, // BIT STRING
        0x30, 0x82, 0x01, 0x0a, // RSAPublicKey SEQUENCE
        0x02, 0x82, 0x01, 0x01, 0x00, // Positive 2048-bit modulus
    ];
    let modulus_size = KeySize::Rsa2048.len();
    der.extend_from_slice(&ak[ak.len() - modulus_size..]);
    der.extend_from_slice(&[0x02, 0x03, 0x01, 0x00, 0x01]); // Exponent 65537
    let mut pem = b"-----BEGIN PUBLIC KEY-----\n".to_vec();
    for line in BASE64_STANDARD.encode(der).as_bytes().chunks(64) {
        pem.extend_from_slice(line);
        pem.push(b'\n');
    }
    pem.extend_from_slice(b"-----END PUBLIC KEY-----\n");
    pem
}

fn checker_pcr_file(pcrs: &[Sha256Digest]) -> Vec<u8> {
    // tpm2-tools 5.6 and 5.7 store the native TPML_PCR_SELECTION, the number
    // of TPML_DIGEST records, and those records with up to eight digests each.
    const SELECTION_SIZE: usize = 132;
    const RECORDS_OFFSET: usize = SELECTION_SIZE + 4;
    const RECORD_SIZE: usize = 532;
    const DIGEST_SIZE: usize = Sha256Digest::size();

    let lists = pcrs.chunks(8);
    let encoded_digest_size = u16::try_from(DIGEST_SIZE).unwrap().to_ne_bytes();
    let mut file = vec![0; RECORDS_OFFSET + lists.len() * RECORD_SIZE];
    file[..4].copy_from_slice(&1_u32.to_ne_bytes());
    file[4..6].copy_from_slice(&0x000b_u16.to_ne_bytes()); // TPM_ALG_SHA256
    file[6] = u8::try_from(pcrs.len().div_ceil(8).max(3)).unwrap();
    for index in 0..pcrs.len() {
        file[7 + index / 8] |= 1 << (index % 8);
    }
    let list_count = u32::try_from(lists.len()).unwrap();
    file[SELECTION_SIZE..RECORDS_OFFSET].copy_from_slice(&list_count.to_ne_bytes());
    for (list, digests) in lists.enumerate() {
        let base = RECORDS_OFFSET + list * RECORD_SIZE;
        let count = u32::try_from(digests.len()).unwrap();
        file[base..base + 4].copy_from_slice(&count.to_ne_bytes());
        for (index, digest) in digests.iter().enumerate() {
            let offset = base + 4 + index * 66;
            let (size, bytes) = file[offset..].split_at_mut(2);
            size.copy_from_slice(&encoded_digest_size);
            bytes[..DIGEST_SIZE].copy_from_slice(digest.as_ref());
        }
    }
    file
}

fn check_quote(directory: &Path, qualification: &[u8]) -> Output {
    Command::new("tpm2")
        .current_dir(directory)
        .args([
            "checkquote",
            "-u",
            "ak.pem",
            "-m",
            "quote",
            "-s",
            "signature",
            "-g",
            "sha256",
            "-f",
            "pcrs",
            "-e",
            "eventlog",
            "-q",
            &hex::encode(qualification),
        ])
        .output()
        .unwrap()
}

fn write_quote(directory: &Path, key: &[u8], eventlog: &[u8], quote: &Quote) {
    fs::write(directory.join("ak.pem"), key).unwrap();
    fs::write(directory.join("quote"), quote.message.as_ref()).unwrap();
    fs::write(directory.join("signature"), quote.signature.as_ref()).unwrap();
    fs::write(directory.join("pcrs"), checker_pcr_file(&quote.pcrs)).unwrap();
    fs::write(directory.join("eventlog"), eventlog).unwrap();
}

#[test]
fn tpm2_tools_activates_and_verifies_the_quote_and_boot_log() {
    if !tpm2_available() {
        return;
    }
    let workspace = TempDir::new().unwrap();
    let directory = workspace.path();
    let ca = LabCa::generate().unwrap();
    let tpm = Tpm::new(Arc::new(ca.issue_ek(HOST).unwrap()));
    let mut attestation = tpm.begin_attestation("firmware1", PCR_COUNT).unwrap();
    let (blob, seed) = make_credential(directory, &attestation);

    let mut malformed = blob.clone();
    malformed[1] = 31;
    assert!(matches!(
        attestation.activate(&malformed, &seed),
        Err(Error::ChallengeFormat)
    ));
    let mut tampered = blob.clone();
    let last_ciphertext_byte = tampered.last_mut().unwrap();
    *last_ciphertext_byte ^= 1;
    assert!(matches!(
        attestation.activate(&tampered, &seed),
        Err(Error::Activation)
    ));
    let mut restarted_attestation = tpm.begin_attestation("firmware2", PCR_COUNT).unwrap();
    assert_eq!(restarted_attestation.ek_public(), attestation.ek_public());
    assert_ne!(restarted_attestation.ak_name(), attestation.ak_name());
    assert!(matches!(
        restarted_attestation.activate(&blob, &seed),
        Err(Error::Activation)
    ));

    let checker_key = checker_public_key(attestation.ak_public());
    let eventlog = attestation.eventlog().to_vec();
    let mut activated = attestation.activate(&blob, &seed).unwrap();
    assert_eq!(activated.credential(), &CREDENTIAL);
    assert!(matches!(
        activated.quote(&[0; 65]),
        Err(Error::QualificationTooLarge)
    ));
    let quote = activated.quote(&QUALIFICATION).unwrap();
    assert_eq!(quote.pcrs.len(), usize::from(PCR_COUNT));

    write_quote(directory, &checker_key, &eventlog, &quote);
    let signature_path = directory.join("signature");
    assert_success(check_quote(directory, &QUALIFICATION));
    assert!(!check_quote(directory, &[0; 24]).status.success());

    let mut signature = Vec::from(quote.signature);
    let original_byte = signature[24];
    signature[24] ^= 1;
    fs::write(&signature_path, &signature).unwrap();
    assert!(!check_quote(directory, &QUALIFICATION).status.success());
    signature[24] = original_byte;
    fs::write(signature_path, signature).unwrap();
    fs::write(directory.join("eventlog"), restarted_attestation.eventlog()).unwrap();
    assert!(!check_quote(directory, &QUALIFICATION).status.success());

    let (blob, seed) = make_credential(directory, &restarted_attestation);
    let changed = restarted_attestation
        .activate(&blob, &seed)
        .unwrap()
        .quote(&QUALIFICATION)
        .unwrap();
    assert_ne!(changed.pcrs[0], quote.pcrs[0]);
    assert_eq!(changed.pcrs[1..], quote.pcrs[1..]);
}

#[test]
fn clear_invalidates_existing_attestation_keys_for_one_host() {
    if !tpm2_available() {
        return;
    }
    let workspace = TempDir::new().unwrap();
    let directory = workspace.path();
    let ca = LabCa::generate().unwrap();
    let tpm = Tpm::new(Arc::new(ca.issue_ek(HOST).unwrap()));
    let clear_handle = tpm.clone();
    let other_tpm = Tpm::new(Arc::new(ca.issue_ek("02:00:00:00:00:02").unwrap()));
    let mut attestation = tpm.begin_attestation("firmware1", PCR_COUNT).unwrap();
    let mut pending_attestation = tpm.begin_attestation("firmware1", PCR_COUNT).unwrap();
    let mut other_attestation = other_tpm.begin_attestation("firmware1", PCR_COUNT).unwrap();
    let (blob, seed) = make_credential(directory, &attestation);
    let (pending_blob, pending_seed) = make_credential(directory, &pending_attestation);
    let (other_blob, other_seed) = make_credential(directory, &other_attestation);
    let previous_key = checker_public_key(attestation.ak_public());
    let eventlog = attestation.eventlog().to_vec();
    let pcrs = {
        let mut activated = attestation.activate(&blob, &seed).unwrap();
        let before = activated.quote(&QUALIFICATION).unwrap();

        clear_handle.clear();

        assert!(matches!(
            activated.quote(&QUALIFICATION),
            Err(Error::AttestationKeyCleared)
        ));
        before.pcrs
    };
    assert!(matches!(
        pending_attestation.activate(&pending_blob, &pending_seed),
        Err(Error::AttestationKeyCleared)
    ));
    other_attestation
        .activate(&other_blob, &other_seed)
        .unwrap()
        .quote(&QUALIFICATION)
        .unwrap();
    assert_eq!(attestation.eventlog(), eventlog);

    let mut reenrolled_attestation = tpm.begin_attestation("firmware1", PCR_COUNT).unwrap();
    assert_eq!(reenrolled_attestation.ek_public(), attestation.ek_public());
    assert_eq!(
        reenrolled_attestation.ek_certificate_der(),
        attestation.ek_certificate_der()
    );
    assert_eq!(reenrolled_attestation.eventlog(), eventlog);
    assert_ne!(reenrolled_attestation.ak_name(), attestation.ak_name());
    assert!(matches!(
        reenrolled_attestation.activate(&blob, &seed),
        Err(Error::Activation)
    ));

    let (blob, seed) = make_credential(directory, &reenrolled_attestation);
    let mut activated = reenrolled_attestation.activate(&blob, &seed).unwrap();
    assert_eq!(activated.credential(), &CREDENTIAL);
    let quote = activated.quote(&QUALIFICATION).unwrap();
    assert_eq!(quote.pcrs, pcrs);
    let new_key = checker_public_key(reenrolled_attestation.ak_public());
    write_quote(directory, &new_key, &eventlog, &quote);
    assert_success(check_quote(directory, &QUALIFICATION));
    fs::write(directory.join("ak.pem"), previous_key).unwrap();
    assert!(!check_quote(directory, &QUALIFICATION).status.success());
}
