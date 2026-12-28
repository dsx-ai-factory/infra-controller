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

//! Generated CA and endorsement certificates for RPC metadata assertions.

use std::sync::LazyLock;

use rcgen::{
    BasicConstraints, Certificate, CertificateParams, CustomExtension, DistinguishedName, DnType,
    IsCa, Issuer, KeyPair, KeyUsagePurpose, SerialNumber,
};
use time::macros::datetime;
use yasna::Tag;
use yasna::models::ObjectIdentifier;

pub(super) static CHAIN_A: LazyLock<CertificateChain> = LazyLock::new(|| {
    let mut ca = ca_params("Test Root A");
    ca.not_before = datetime!(2020-02-29 08:09:10 UTC);
    ca.not_after = datetime!(2039-06-15 04:05:06 UTC);
    issue_chain(
        ca,
        &[0x12, 0x34],
        "https://pki.example.test/Test Root A.cer",
    )
});

pub(super) static CHAIN_B: LazyLock<CertificateChain> = LazyLock::new(|| {
    let mut ca = ca_params("Test Root B");
    ca.not_before = datetime!(2021-01-12 00:00 UTC);
    ca.not_after = datetime!(2052-02-29 00:00 UTC);
    // DER encodes the high-bit serial as a positive integer with a leading zero.
    issue_chain(
        ca,
        &[0xf8, 0x90],
        "https://pki.example.test/Test Root B.cer",
    )
});

pub(super) struct CertificateChain {
    pub(super) ca: Certificate,
    pub(super) ek: Certificate,
}

fn ca_params(name: &str) -> CertificateParams {
    let mut distinguished_name = DistinguishedName::new();
    distinguished_name.push(DnType::CommonName, name);
    distinguished_name.push(DnType::OrganizationName, "Example Lab");
    distinguished_name.push(DnType::CountryName, "US");
    let mut ca = CertificateParams::default();
    ca.distinguished_name = distinguished_name;
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    ca
}

fn issue_chain(ca: CertificateParams, ek_serial: &[u8], issuer_url: &str) -> CertificateChain {
    let ca_key = KeyPair::generate().expect("generate CA key");
    let ca_cert = ca.self_signed(&ca_key).expect("sign CA certificate");
    let mut distinguished_name = DistinguishedName::new();
    distinguished_name.push(DnType::CommonName, "Test Endorsement Key");
    let mut ek = CertificateParams::default();
    ek.distinguished_name = distinguished_name;
    ek.not_before = ca.not_before;
    ek.not_after = ca.not_after;
    ek.serial_number = Some(SerialNumber::from_slice(ek_serial));
    ek.is_ca = IsCa::ExplicitNoCa;
    ek.custom_extensions.push(authority_info_access(issuer_url));
    let ek_key = KeyPair::generate().expect("generate endorsement key");
    let ek_cert = ek
        .signed_by(&ek_key, &Issuer::from_params(&ca, ca_key))
        .expect("sign EK certificate");
    CertificateChain {
        ca: ca_cert,
        ek: ek_cert,
    }
}

// Encode a caIssuers URI in the Authority Information Access extension.
// https://www.rfc-editor.org/rfc/rfc5280#section-4.2.2.1
fn authority_info_access(issuer_url: &str) -> CustomExtension {
    const URI: u64 = 6; // GeneralName.uniformResourceIdentifier
    const AUTHORITY_INFO_ACCESS: &[u64] = &[1, 3, 6, 1, 5, 5, 7, 1, 1];
    const CA_ISSUERS: &[u64] = &[1, 3, 6, 1, 5, 5, 7, 48, 2];
    let description = yasna::construct_der(|writer| {
        writer.write_sequence(|writer| {
            writer.next().write_sequence(|writer| {
                writer
                    .next()
                    .write_oid(&ObjectIdentifier::from_slice(CA_ISSUERS));
                writer
                    .next()
                    .write_tagged_implicit(Tag::context(URI), |writer| {
                        writer.write_ia5_string(issuer_url);
                    });
            });
        });
    });
    CustomExtension::from_oid_content(AUTHORITY_INFO_ACCESS, description)
}

/// Encode both attributes in the same relative distinguished name (RDN).
pub(super) fn grouped_subject() -> Vec<u8> {
    const COMMON_NAME: &[u64] = &[2, 5, 4, 3];
    const ORGANIZATION: &[u64] = &[2, 5, 4, 10];
    yasna::construct_der(|writer| {
        writer.write_sequence(|name| {
            name.next().write_set_of(|rdn| {
                for (oid, value) in [(COMMON_NAME, "Grouped CA"), (ORGANIZATION, "Example Lab")] {
                    rdn.next().write_sequence(|attribute| {
                        attribute
                            .next()
                            .write_oid(&ObjectIdentifier::from_slice(oid));
                        attribute.next().write_utf8_string(value);
                    });
                }
            });
        });
    })
}
