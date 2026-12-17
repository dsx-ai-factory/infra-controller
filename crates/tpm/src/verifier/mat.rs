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

//! Decoder for the wire profile emitted by machine-a-tron's simulated TPM.

// Linux unit tests compare this decoder with TSS on the same signed quote.
#[cfg(all(target_os = "linux", not(test)))]
compile_error!("Linux builds must use tss-esapi to decode TPM evidence");

use std::borrow::Cow;

use super::{DecodeError, KeyKind, QuoteDigest};
use crate::wire::{
    MAT_QUOTE_CLOCK_SAFE, MAT_QUOTE_FIRMWARE_VERSION, MAT_QUOTE_PCR_BANK_COUNT,
    MAT_QUOTE_RESET_COUNT, MAT_QUOTE_RESTART_COUNT, MAX_QUOTE_QUALIFICATION_SIZE,
    TPM_GENERATED_VALUE, TPM_ST_ATTEST_QUOTE, mat_pcr_selection, parse_tpm2b,
};
use crate::{
    Rsa2048Block, Sha256Digest, TPM_ALG_SHA256, TpmName, TpmtSignature, ak_public_area,
    ek_public_area,
};

#[derive(Debug, thiserror::Error)]
enum MatDecodeError {
    #[error("invalid or unsupported simulated TPM RSA public area")]
    PublicArea,
    #[error("invalid or unsupported simulated TPM RSA-PSS signature")]
    Signature,
    #[error("invalid or unsupported simulated TPM quote")]
    Quote,
}

pub(super) fn public_modulus(
    bytes: &[u8],
    kind: KeyKind,
) -> Result<Option<Cow<'_, [u8]>>, DecodeError> {
    let modulus = canonical_rsa_block(bytes, |modulus| match kind {
        KeyKind::Ek => ek_public_area(modulus),
        KeyKind::Ak => ak_public_area(modulus),
    })
    .ok_or(MatDecodeError::PublicArea)?;
    Ok(Some(Cow::Borrowed(modulus)))
}

pub(super) fn rsa_pss_signature(bytes: &[u8]) -> Result<Option<Cow<'_, [u8]>>, DecodeError> {
    let signature = canonical_rsa_block(bytes, |raw| TpmtSignature::rsa_pss_sha256(raw).into())
        .ok_or(MatDecodeError::Signature)?;
    Ok(Some(Cow::Borrowed(signature)))
}

fn canonical_rsa_block(
    bytes: &[u8],
    encode: impl FnOnce(&Rsa2048Block) -> Vec<u8>,
) -> Option<&[u8]> {
    let block = bytes.last_chunk::<{ Rsa2048Block::size() }>()?.as_slice();
    let rsa = Rsa2048Block::try_from(block).ok()?;
    (encode(&rsa).as_slice() == bytes).then_some(block)
}

pub(super) fn quote_pcr_digest(bytes: &[u8]) -> Result<Option<QuoteDigest<'_>>, DecodeError> {
    Ok(Some(decode_quote(bytes).ok_or(MatDecodeError::Quote)?))
}

fn decode_quote(bytes: &[u8]) -> Option<QuoteDigest<'_>> {
    let bytes = bytes
        .strip_prefix(&TPM_GENERATED_VALUE.to_be_bytes())?
        .strip_prefix(&TPM_ST_ATTEST_QUOTE.to_be_bytes())?;
    let (signer, bytes) = parse_tpm2b::<{ TpmName::size() }>(bytes)?;
    TpmName::try_from(signer.as_slice()).ok()?;

    let (qualification_size, bytes) = bytes.split_first_chunk()?;
    let qualification_size = usize::from(u16::from_be_bytes(*qualification_size));
    if qualification_size > MAX_QUOTE_QUALIFICATION_SIZE {
        return None;
    }
    let (_, bytes) = bytes.split_at_checked(qualification_size)?;
    let (_, bytes) = bytes.split_first_chunk::<{ size_of::<u64>() }>()?; // clock
    let bytes = bytes
        .strip_prefix(&MAT_QUOTE_RESET_COUNT.to_be_bytes())?
        .strip_prefix(&MAT_QUOTE_RESTART_COUNT.to_be_bytes())?
        .strip_prefix(&[MAT_QUOTE_CLOCK_SAFE])?
        .strip_prefix(&MAT_QUOTE_FIRMWARE_VERSION.to_be_bytes())?
        .strip_prefix(&MAT_QUOTE_PCR_BANK_COUNT.to_be_bytes())?
        .strip_prefix(&TPM_ALG_SHA256.to_be_bytes())?;

    let (select_size, bytes) = bytes.split_first()?;
    let (selection, bytes) = bytes.split_at_checked(usize::from(*select_size))?;
    let mut bitmap = [0; size_of::<u32>()];
    bitmap
        .get_mut(..selection.len())?
        .copy_from_slice(selection);
    let pcr_count = usize::try_from(u32::from_le_bytes(bitmap).count_ones()).ok()?;
    if pcr_count == 0 || (bitmap, *select_size) != mat_pcr_selection(pcr_count) {
        return None;
    }

    let (digest, trailing) = parse_tpm2b::<{ Sha256Digest::size() }>(bytes)?;
    trailing.is_empty().then_some(QuoteDigest {
        digest: Cow::Borrowed(digest),
        pcr_count: Some(pcr_count),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TpmsAttest;

    #[test]
    fn rejects_noncanonical_rsa_encodings() {
        let block = Rsa2048Block::ZERO;
        let ek = ek_public_area(&block);
        let ak = ak_public_area(&block);
        let signature = TpmtSignature::rsa_pss_sha256(&block);
        assert!(public_modulus(&ek, KeyKind::Ak).is_err());
        assert!(public_modulus(&ak[..ak.len() - 1], KeyKind::Ak).is_err());

        let mut signature = Vec::from(signature);
        signature[0] ^= 1;
        assert!(rsa_pss_signature(&signature).is_err());
    }

    #[test]
    fn decodes_both_canonical_selection_widths() {
        let signer = TpmName::from_public_area(b"simulated signer");
        for pcr_count in [24, 25] {
            let pcrs = vec![Sha256Digest::ZERO; pcr_count];
            let quote = TpmsAttest::quote(&signer, &[0x42; 32], 1, &pcrs).unwrap();
            let digest = quote_pcr_digest(quote.as_ref()).unwrap().unwrap();
            assert_eq!(digest.pcr_count, Some(pcr_count));
            assert_eq!(digest.digest.len(), Sha256Digest::size());
        }
    }

    #[test]
    fn rejects_truncated_or_trailing_quote_data() {
        let signer = TpmName::from_public_area(b"simulated signer");
        let quote = TpmsAttest::quote(&signer, &[0x42; 32], 1, &[Sha256Digest::ZERO]).unwrap();
        let mut bytes = Vec::from(quote);
        for len in 0..bytes.len() {
            assert!(
                quote_pcr_digest(&bytes[..len]).is_err(),
                "prefix length {len}"
            );
        }
        bytes.push(0);
        assert!(quote_pcr_digest(&bytes).is_err());
    }

    #[test]
    fn rejects_quote_fields_outside_the_simulated_profile() {
        const MAGIC_LEN: usize = size_of::<u32>();
        const TAG_LEN: usize = size_of::<u16>();
        const TPM2B_LENGTH_LEN: usize = size_of::<u16>();
        let signer = TpmName::from_public_area(b"simulated signer");
        let quote = TpmsAttest::quote(&signer, &[], 1, &[Sha256Digest::ZERO]).unwrap();
        let bytes = quote.as_ref();

        let signer_start = MAGIC_LEN + TAG_LEN + TPM2B_LENGTH_LEN;
        let qualification_size = signer_start + TpmName::size();
        let reset_count = qualification_size + TPM2B_LENGTH_LEN + size_of::<u64>();
        let digest_size = bytes.len() - Sha256Digest::size() - TPM2B_LENGTH_LEN;
        let (_, select_size) = mat_pcr_selection(1);
        let bitmap_start = digest_size - usize::from(select_size);
        let bank_count = bitmap_start - size_of::<u8>() - size_of::<u16>() - size_of::<u32>();
        for (field, offset) in [
            ("magic", 0),
            ("attestation tag", MAGIC_LEN),
            ("signer name algorithm", signer_start),
            ("qualification length", qualification_size),
            ("reset count", reset_count),
            ("bank count", bank_count),
            ("bank algorithm", bank_count + size_of::<u32>()),
            ("bitmap", bitmap_start + 1),
            ("digest length", digest_size),
        ] {
            let mut malformed = bytes.to_vec();
            malformed[offset] ^= 1;
            assert!(quote_pcr_digest(&malformed).is_err(), "malformed {field}");
        }

        let mut padded_selection = bytes.to_vec();
        padded_selection[bitmap_start - size_of::<u8>()] += 1;
        padded_selection.insert(digest_size, 0);
        assert!(quote_pcr_digest(&padded_selection).is_err());

        let oversized_qualification = [0; MAX_QUOTE_QUALIFICATION_SIZE + 1];
        let mut oversized_quote = bytes[..qualification_size].to_vec();
        oversized_quote.extend_from_slice(
            &u16::try_from(oversized_qualification.len())
                .unwrap()
                .to_be_bytes(),
        );
        oversized_quote.extend_from_slice(&oversized_qualification);
        oversized_quote.extend_from_slice(&bytes[qualification_size + TPM2B_LENGTH_LEN..]);
        assert!(quote_pcr_digest(&oversized_quote).is_err());
    }
}
