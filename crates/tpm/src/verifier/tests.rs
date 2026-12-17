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

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::{KeyPair as _, RSA_PSS_SHA256};

use super::{
    KeyKind, ek_public_key, mat, rsa_public_key, tss, verify_decoded_pcr_hash,
    verify_decoded_signature, verify_pcr_hash, verify_signature,
};
use crate::{
    Rsa2048Block, Sha256Digest, TPM_RH_ENDORSEMENT, TpmName, TpmsAttest, TpmtSignature,
    ak_public_area, ek_public_area,
};

fn modulus(key: &KeyPair) -> Rsa2048Block {
    key.public_key()
        .modulus()
        .big_endian_without_leading_zero()
        .try_into()
        .unwrap()
}

#[test]
fn linux_and_mat_decode_the_same_signed_quote() {
    let ek = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let ak = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let ek_public = ek_public_area(&modulus(&ek));
    let ak_public = ak_public_area(&modulus(&ak));
    let qualified_ek =
        TpmName::from_public_area(&ek_public).qualified_by(&TPM_RH_ENDORSEMENT.to_be_bytes());
    let qualified_ak = TpmName::from_public_area(&ak_public).qualified_by(qualified_ek.as_ref());
    let pcrs = [
        Sha256Digest::from_bytes([1; 32]),
        Sha256Digest::from_bytes([2; 32]),
    ];
    let pcr_values = pcrs.into_iter().map(Vec::from).collect::<Vec<_>>();
    let attestation = TpmsAttest::quote(&qualified_ak, b"challenge", 1, &pcrs).unwrap();
    let changed_attestation =
        TpmsAttest::quote(&qualified_ak, b"other challenge", 1, &pcrs).unwrap();
    let mut raw_signature = Rsa2048Block::ZERO;
    ak.sign(
        &RSA_PSS_SHA256,
        &SystemRandom::new(),
        attestation.as_ref(),
        raw_signature.as_mut(),
    )
    .unwrap();
    let signature = TpmtSignature::rsa_pss_sha256(&raw_signature);

    let mat_ek = mat::public_modulus(&ek_public, KeyKind::Ek)
        .unwrap()
        .unwrap();
    assert_eq!(
        rsa_public_key(mat_ek.as_ref()).unwrap(),
        ek_public_key(&ek_public).unwrap()
    );
    let mat_ak = mat::public_modulus(&ak_public, KeyKind::Ak).unwrap();
    assert_eq!(
        mat_ak,
        tss::public_modulus(&ak_public, KeyKind::Ak).unwrap()
    );
    let mat_signature = mat::rsa_pss_signature(signature.as_ref()).unwrap();
    assert_eq!(
        mat_signature,
        tss::rsa_pss_signature(signature.as_ref()).unwrap()
    );

    assert!(verify_signature(&ak_public, attestation.as_ref(), signature.as_ref()).unwrap());
    assert!(
        !verify_signature(&ak_public, changed_attestation.as_ref(), signature.as_ref()).unwrap()
    );
    assert!(
        verify_decoded_signature(
            mat_ak.as_deref(),
            attestation.as_ref(),
            mat_signature.as_deref(),
        )
        .unwrap()
    );
    assert!(
        !verify_decoded_signature(
            mat_ak.as_deref(),
            changed_attestation.as_ref(),
            mat_signature.as_deref(),
        )
        .unwrap()
    );

    let mat_quote = mat::quote_pcr_digest(attestation.as_ref())
        .unwrap()
        .unwrap();
    let tss_quote = tss::quote_pcr_digest(attestation.as_ref())
        .unwrap()
        .unwrap();
    assert_eq!(mat_quote.digest, tss_quote.digest);
    assert_eq!(mat_quote.pcr_count, Some(pcrs.len()));
    assert!(verify_pcr_hash(attestation.as_ref(), &pcr_values).unwrap());
    assert!(verify_decoded_pcr_hash(Some(mat_quote), &pcr_values).unwrap());

    for invalid_pcrs in [
        vec![pcr_values.concat()],
        vec![vec![3; Sha256Digest::size()], pcr_values[1].clone()],
        {
            let mut values = pcr_values.clone();
            let byte = values[1].remove(0);
            values[0].push(byte);
            values
        },
    ] {
        let mat_quote = mat::quote_pcr_digest(attestation.as_ref()).unwrap();
        assert!(!verify_decoded_pcr_hash(mat_quote, &invalid_pcrs).unwrap());
    }
}
