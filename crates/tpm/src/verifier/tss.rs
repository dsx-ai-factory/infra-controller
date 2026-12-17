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

//! TSS decoding for measured boot on Linux.

use std::borrow::Cow;

use tss_esapi::structures::{Attest, AttestInfo, Public, Signature};
use tss_esapi::traits::UnMarshall;

use super::{DecodeError, KeyKind, QuoteDigest};

pub(super) fn public_modulus(
    bytes: &[u8],
    _kind: KeyKind,
) -> Result<Option<Cow<'_, [u8]>>, DecodeError> {
    match Public::unmarshall(bytes)? {
        Public::Rsa { unique, .. } => Ok(Some(Cow::Owned(unique.value().to_vec()))),
        _ => Ok(None),
    }
}

pub(super) fn rsa_pss_signature(bytes: &[u8]) -> Result<Option<Cow<'_, [u8]>>, DecodeError> {
    match Signature::unmarshall(bytes)? {
        Signature::RsaPss(signature) => {
            Ok(Some(Cow::Owned(signature.signature().value().to_vec())))
        }
        _ => Ok(None),
    }
}

pub(super) fn quote_pcr_digest(bytes: &[u8]) -> Result<Option<QuoteDigest<'_>>, DecodeError> {
    match Attest::unmarshall(bytes)?.attested() {
        AttestInfo::Quote { info } => Ok(Some(QuoteDigest {
            digest: Cow::Owned(info.pcr_digest().value().to_vec()),
            pcr_count: None,
        })),
        _ => Ok(None),
    }
}
