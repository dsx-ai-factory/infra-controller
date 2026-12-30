/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use sha2::{Digest as _, Sha256};
use tpm::{Sha256Digest, TPM_ALG_SHA256, TpmBuffer};

// TCG PC Client Platform Firmware Profile v1.06, §10.4.1, Table 27.
// https://cdn.trustedcomputinggroup.org/production/TCG_PC_Client_Platform_Firmware_Profile_Version_1_06_Revision_52_pub_3_1184065dfc.pdf#page=128
const EV_NO_ACTION: u32 = 0x0000_0003;
const EV_ACTION: u32 = 0x0000_0005;

/// Deterministic boot measurements and their SHA256 PCR extensions.
pub(super) struct BootEvidence {
    pub(super) pcrs: Vec<Sha256Digest>,
    pub(super) eventlog: Vec<u8>,
    pub(super) events: Vec<BootEvent>,
}

/// A simulated boot measurement targeting a register in the SHA-256 PCR bank.
pub struct BootEvent {
    /// Index of the PCR extended by this event.
    pub pcr_index: u8,
    /// SHA-256 digest extended into the PCR.
    pub digest: Sha256Digest,
    /// Measurement text recorded in the event log.
    pub measurement: String,
}

impl BootEvidence {
    pub(super) fn new(measurement: &str, pcr_count: u8) -> Self {
        let events: Vec<_> = (0..pcr_count)
            .map(|index| BootEvent::new(index, measurement))
            .collect();
        let mut pcrs = vec![Sha256Digest::ZERO; usize::from(pcr_count)];
        let eventlog = events
            .iter()
            .fold(event_log_header(), |log, event| {
                event.extend_pcr(&mut pcrs);
                event.append_to(log)
            })
            .into_vec();
        Self {
            pcrs,
            eventlog,
            events,
        }
    }
}

impl BootEvent {
    fn new(pcr_index: u8, measurement: &str) -> Self {
        let measurement = if pcr_index == 0 {
            format!("Carbide machine-a-tron simulated firmware {measurement}")
        } else {
            format!("Carbide machine-a-tron simulated boot PCR{pcr_index}")
        };
        let digest = Sha256Digest::from_bytes(Sha256::digest(measurement.as_bytes()).into());
        Self {
            pcr_index,
            digest,
            measurement,
        }
    }

    fn extend_pcr(&self, pcrs: &mut [Sha256Digest]) {
        let pcr = &mut pcrs[usize::from(self.pcr_index)];
        let mut extend = Sha256::new();
        extend.update(*pcr);
        extend.update(self.digest);
        *pcr = Sha256Digest::from_bytes(extend.finalize().into());
    }

    fn append_to(&self, log: TpmBuffer) -> TpmBuffer {
        log.u32_le(u32::from(self.pcr_index))
            .u32_le(EV_ACTION)
            .u32_le(1) // digest count
            .u16_le(TPM_ALG_SHA256)
            .bytes(self.digest.as_ref())
            .sized_u32_le(self.measurement.as_bytes())
    }
}

// TCG PC Client Platform Firmware Profile v1.06, Table 33 defines the Spec ID Event03 header.
// https://cdn.trustedcomputinggroup.org/production/TCG_PC_Client_Platform_Firmware_Profile_Version_1_06_Revision_52_pub_3_1184065dfc.pdf#page=150
fn event_log_header() -> TpmBuffer {
    const SIGNATURE: &[u8] = b"Spec ID Event03\0";
    const VERSION: [u8; 4] = [0, 2, 0, 2]; // minor, major, errata, uintnSize
    const SHA1_DIGEST_SIZE: usize = 20;

    let spec_id = TpmBuffer::default()
        .bytes(SIGNATURE)
        .u32_le(0) // platform class
        .bytes(&VERSION)
        .u32_le(1) // algorithm count
        .u16_le(TPM_ALG_SHA256)
        .u16_le(u16::try_from(Sha256Digest::size()).expect("SHA-256 size fits in a u16"))
        .byte(0) // vendor data size
        .into_vec();

    TpmBuffer::with_capacity(2048)
        .u32_le(0) // PCR index
        .u32_le(EV_NO_ACTION)
        .bytes(&[0; SHA1_DIGEST_SIZE])
        .sized_u32_le(&spec_id)
}

#[cfg(test)]
mod tests {
    use sha2::{Digest as _, Sha256};
    use tpm::{Sha256Digest, TpmBuffer};

    use super::BootEvent;

    #[test]
    fn first_event_can_extend_pcr_one() {
        let event = BootEvent::new(1, "firmware");
        let mut pcrs = [Sha256Digest::ZERO; 2];
        event.extend_pcr(&mut pcrs);
        let digest = Sha256::new()
            .chain_update(Sha256Digest::ZERO)
            .chain_update(event.digest)
            .finalize();
        assert_eq!(
            pcrs,
            [Sha256Digest::ZERO, Sha256Digest::from_bytes(digest.into())]
        );

        let record = event.append_to(TpmBuffer::default()).into_vec();
        assert_eq!(&record[..size_of::<u32>()], &1_u32.to_le_bytes());
    }
}
