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

use std::fmt::{self, Write as _};

use carbide_uuid::machine::MachineId;
use eyre::Result;
use rpc::forge::{AttestKeyBindChallenge, AttestQuoteRequest};
use rpc::machine_discovery::{AttestKeyInfo, TpmDescription};
use rpc::measured_boot::quote_nonce;
use serde::{Deserialize, Serialize};
use tpm_mock::{AttestationContext, CertificateDer, LabCa, PrivatePkcs8KeyDer, Tpm};
use zeroize::ZeroizeOnDrop;

// Scout's get_pcr_quote selects PCRs 0–11.
const SCOUT_PCR_COUNT: u8 = 12;

// These wrappers distinguish issuer and device credentials while preserving the byte
// arrays in existing snapshots. tpm-mock validates DER when it loads the credentials.

/// The lab issuer's DER certificate.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct CaCertificate(Vec<u8>);

impl CaCertificate {
    pub(super) fn into_der(self) -> CertificateDer<'static> {
        self.0.into()
    }
}

impl AsRef<[u8]> for CaCertificate {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for CaCertificate {
    fn from(der: Vec<u8>) -> Self {
        Self(der)
    }
}

impl From<CertificateDer<'_>> for CaCertificate {
    fn from(der: CertificateDer<'_>) -> Self {
        Self(der.as_ref().to_vec())
    }
}

/// A simulated TPM endorsement certificate in DER.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct EkCertificate(Vec<u8>);

impl EkCertificate {
    pub(super) fn as_der(&self) -> CertificateDer<'_> {
        CertificateDer::from(self.0.as_slice())
    }
}

impl AsRef<[u8]> for EkCertificate {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for EkCertificate {
    fn from(der: Vec<u8>) -> Self {
        Self(der)
    }
}

impl From<CertificateDer<'_>> for EkCertificate {
    fn from(der: CertificateDer<'_>) -> Self {
        Self(der.as_ref().to_vec())
    }
}

/// The lab issuer's private key in DER, stored in the owner-only CA snapshot.
#[derive(Deserialize, Serialize, ZeroizeOnDrop)]
#[serde(transparent)]
pub(super) struct CaPrivateKey(pub(super) Vec<u8>);

impl CaPrivateKey {
    pub(super) fn as_der(&self) -> PrivatePkcs8KeyDer<'_> {
        PrivatePkcs8KeyDer::from(self.0.as_slice())
    }
}

impl From<PrivatePkcs8KeyDer<'_>> for CaPrivateKey {
    fn from(der: PrivatePkcs8KeyDer<'_>) -> Self {
        Self(der.secret_pkcs8_der().to_vec())
    }
}

impl fmt::Debug for CaPrivateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CaPrivateKey([redacted])")
    }
}

/// A simulated TPM endorsement private key in DER, stored in the owner-only machine snapshot.
#[derive(Clone, Deserialize, Serialize, ZeroizeOnDrop)]
#[serde(transparent)]
pub struct EkPrivateKey(Vec<u8>);

impl EkPrivateKey {
    pub(super) fn as_der(&self) -> PrivatePkcs8KeyDer<'_> {
        PrivatePkcs8KeyDer::from(self.0.as_slice())
    }
}

impl From<PrivatePkcs8KeyDer<'_>> for EkPrivateKey {
    fn from(der: PrivatePkcs8KeyDer<'_>) -> Self {
        Self(der.secret_pkcs8_der().to_vec())
    }
}

impl fmt::Debug for EkPrivateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EkPrivateKey([redacted])")
    }
}

pub(super) enum TpmIdentity {
    Stored {
        certificate: Option<EkCertificate>,
        private_key: Option<EkPrivateKey>,
    },
    Active(Tpm),
}

impl Default for TpmIdentity {
    fn default() -> Self {
        Self::Stored {
            certificate: None,
            private_key: None,
        }
    }
}

impl fmt::Debug for TpmIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TpmIdentity").finish_non_exhaustive()
    }
}

impl TpmIdentity {
    pub(super) fn initialize(&mut self, ca: &LabCa, host_id: &str) -> Result<()> {
        let Self::Stored {
            certificate,
            private_key,
        } = self
        else {
            return Ok(());
        };
        let ek = match (private_key, certificate) {
            (Some(key), Some(cert)) => ca.load_ek(host_id, &key.as_der(), cert.as_der())?,
            (Some(_), None) => {
                eyre::bail!("stored TPM endorsement key has no certificate");
            }
            (None, _) => ca.issue_ek(host_id)?,
        };
        *self = Self::Active(Tpm::new(ek));
        Ok(())
    }

    pub(super) fn certificate(&self) -> Option<EkCertificate> {
        match self {
            Self::Stored { certificate, .. } => certificate.clone(),
            Self::Active(tpm) => Some(tpm.endorsement_key().certificate_der().into()),
        }
    }

    pub(super) fn snapshot_key(&self) -> Option<EkPrivateKey> {
        match self {
            Self::Stored { private_key, .. } => private_key.clone(),
            Self::Active(tpm) => Some(tpm.endorsement_key().private_key_der().into()),
        }
    }
}

/// A Scout attestation context that supplies evidence for machine discovery.
pub struct BootTpm(AttestationContext);

impl BootTpm {
    /// Begin attestation with a fresh AK and Scout's PCR selection.
    ///
    /// If `measurement` exceeds 128 UTF-8 bytes, initialization fails with
    /// [`tpm_mock::Error::MeasurementTooLarge`].
    pub fn new(tpm: &Tpm, measurement: &str) -> Result<Self> {
        Ok(Self(tpm.begin_attestation(measurement, SCOUT_PCR_COUNT)?))
    }

    pub(crate) fn ek_certificate_der(&self) -> CertificateDer<'_> {
        self.0.ek_certificate_der()
    }

    pub(crate) fn description(&self) -> TpmDescription {
        TpmDescription {
            vendor: "Carbide machine-a-tron".to_string(),
            firmware_version: "1".to_string(),
            tpm_spec: "2.0".to_string(),
        }
    }

    pub(crate) fn attest_key_info(&self) -> AttestKeyInfo {
        AttestKeyInfo {
            ek_pub: self.0.ek_public().to_vec(),
            ak_pub: self.0.ak_public().to_vec(),
            ak_name: self.0.ak_name().as_ref().to_vec(),
        }
    }

    pub(crate) fn into_request(
        mut self,
        machine_id: MachineId,
        challenge: &AttestKeyBindChallenge,
    ) -> Result<AttestQuoteRequest> {
        let mut activated = self
            .0
            .activate(&challenge.cred_blob, &challenge.encrypted_secret)?;
        let qualifying_data = quote_nonce(activated.credential());
        let quote = activated.quote(&qualifying_data)?;
        let credential = activated.credential().to_vec();
        drop(activated);

        // Scout sends the decoded event log as text for diagnostics.
        let mut event_log = String::from("---\nversion: 1\nevents:\n");
        for (event_num, event) in self.0.boot_events().enumerate() {
            let measurement = serde_json::to_string(&event.measurement)?;
            writeln!(
                event_log,
                "- EventNum: {event_num}\n  PCRIndex: {pcr_index}\n  EventType: EV_ACTION\n  DigestCount: 1\n  Digests:\n  - AlgorithmId: sha256\n    Digest: '{digest}'\n  Event: {measurement}",
                pcr_index = event.pcr_index,
                digest = hex::encode(event.digest),
            )?;
        }

        Ok(AttestQuoteRequest {
            machine_id: Some(machine_id),
            credential,
            attestation: quote.message.into(),
            signature: quote.signature.into(),
            pcr_values: quote.pcrs.into_iter().map(Vec::from).collect(),
            event_log: Some(event_log.into_bytes()),
        })
    }
}
