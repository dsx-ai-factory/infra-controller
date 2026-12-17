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

use asn1_rs::FromDer;
use carbide_machine_controller::{MeasuringOutcome, handle_measuring_state};
use carbide_uuid::machine::MachineId;
use carbide_uuid::measured_boot::MeasurementReportId;
use chrono::Utc;
use db::db_read::AsDbReader;
use model::hardware_info::TpmEkCertificate;
use model::machine::MeasuringState;
use rsa::{BoxedUint, PublicKey as RsaPublicKey};
use sqlx::PgConnection;
use x509_parser::certificate::X509Certificate;
use x509_parser::public_key::PublicKey as X509PublicKey;

use crate::attestation::get_ek_cert_by_machine_id;
use crate::{CarbideError, CarbideResult};

/// VerifyQuoteState is a simple enum used to track
/// the state of a verify_quote call, specifically as
/// it relates to verifying the signature and PCR hash.
/// It is used for appropriate logging and error handling.
enum VerifyQuoteState {
    Success,
    SignatureInvalid,
    VerifyHashNoMatch,
    CompleteFailure,
}

/// Which check (or both) of a measured-boot quote failed verification.
/// `VerificationError` covers a quote whose checks could not even run --
/// malformed AK, signature, or attestation bytes, or an unsupported
/// signature type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, carbide_instrument::LabelValue)]
pub(crate) enum MeasuredBootVerificationFailureCause {
    SignatureInvalid,
    HashMismatch,
    SignatureAndHashMismatch,
    VerificationError,
}

/// A measured-boot quote failed verification: the PCR signature, the PCR
/// hash, or both did not check out -- or the checks themselves errored --
/// and the attestation was rejected. The full TPM event log rides the log
/// line as context, as these warn lines always included it; `error` holds
/// the underlying reason when the checks errored.
#[derive(carbide_instrument::Event)]
#[event(
    event_name = "measured_boot_verification_failed",
    metric_name = "carbide_measured_boot_verification_failures_total",
    component = "nico-api",
    log = warn,
    metric = counter,
    message = "measured boot quote verification failed",
    describe = "Number of measured boot verification failures, across quote verification and attestation handling, by cause"
)]
pub(crate) struct MeasuredBootVerificationFailed {
    #[label]
    pub(crate) cause: MeasuredBootVerificationFailureCause,
    #[context]
    pub(crate) event_log: String,
    #[context]
    pub(crate) error: String,
}

impl VerifyQuoteState {
    fn from_results(signature_valid: bool, pcr_hash_matches: bool) -> Self {
        match (signature_valid, pcr_hash_matches) {
            (true, true) => Self::Success,
            (false, true) => Self::SignatureInvalid,
            (true, false) => Self::VerifyHashNoMatch,
            (false, false) => Self::CompleteFailure,
        }
    }
}

/// verify_quote_state takes the input signature validity,
/// PCR hash matching result, and a reference to the event
/// log, and will check to see if things are good (or if an
/// error needs to be returned + the event log dumped to log).
pub(crate) fn verify_quote_state(
    instrumentation: &carbide_instrument::Instrumentation,
    signature_valid: bool,
    pcr_hash_matches: bool,
    event_log: &Option<Vec<u8>>,
) -> Result<(), CarbideError> {
    let quote_state = VerifyQuoteState::from_results(signature_valid, pcr_hash_matches);
    match quote_state {
        VerifyQuoteState::Success => Ok(()),
        VerifyQuoteState::SignatureInvalid => {
            instrumentation.emit(MeasuredBootVerificationFailed {
                cause: MeasuredBootVerificationFailureCause::SignatureInvalid,
                event_log: event_log_to_string(event_log),
                error: String::new(),
            });
            Err(CarbideError::AttestQuoteError(
                "PCR signature invalid (see logs for full event log)".to_string(),
            ))
        }
        VerifyQuoteState::VerifyHashNoMatch => {
            instrumentation.emit(MeasuredBootVerificationFailed {
                cause: MeasuredBootVerificationFailureCause::HashMismatch,
                event_log: event_log_to_string(event_log),
                error: String::new(),
            });
            Err(CarbideError::AttestQuoteError(
                "PCR hash does not match (see logs for full event log)".to_string(),
            ))
        }
        VerifyQuoteState::CompleteFailure => {
            instrumentation.emit(MeasuredBootVerificationFailed {
                cause: MeasuredBootVerificationFailureCause::SignatureAndHashMismatch,
                event_log: event_log_to_string(event_log),
                error: String::new(),
            });
            Err(CarbideError::AttestQuoteError(
                "PCR signature invalid and PCR hash mismatch (see logs for full event log)"
                    .to_string(),
            ))
        }
    }
}

pub(crate) fn verify_signature(
    ak_pub: &[u8],
    attestation: &[u8],
    signature: &[u8],
) -> CarbideResult<bool> {
    tpm::verifier::verify_signature(ak_pub, attestation, signature)
        .map_err(|error| CarbideError::AttestQuoteError(error.to_string()))
}

pub(crate) fn verify_pcr_hash(attestation: &[u8], pcr_values: &[Vec<u8>]) -> CarbideResult<bool> {
    tpm::verifier::verify_pcr_hash(attestation, pcr_values)
        .map_err(|error| CarbideError::AttestQuoteError(error.to_string()))
}

/// event_log_to_string converts the input event log (which
/// comes to us via the proto as an Option<Vec<u8>) into a String,
/// for passing to tracing/logging.
///
/// since the event log is currently "best effort", we'll log a
/// little "error" in <>'s if we notice there's no event log.
pub(crate) fn event_log_to_string(event_log: &Option<Vec<u8>>) -> String {
    event_log
        .as_ref()
        .map(|log_utf8| {
            String::from_utf8(log_utf8.to_vec())
                .unwrap_or_else(|_| String::from("<event log failed utf8 conversion>"))
        })
        .unwrap_or_else(|| String::from("<event log empty>"))
}

pub(crate) async fn compare_pub_key_against_cert(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    ek_pub: &[u8],
) -> CarbideResult<(bool, rsa::PublicKey)> {
    let tpm_ek_cert = get_ek_cert_by_machine_id(txn, machine_id).await?;
    do_compare_pub_key_against_cert(&tpm_ek_cert, ek_pub)
}

pub(crate) fn do_compare_pub_key_against_cert(
    tpm_ek_cert: &TpmEkCertificate,
    ek_pub: &[u8],
) -> CarbideResult<(bool, rsa::PublicKey)> {
    let cert = X509Certificate::from_der(tpm_ek_cert.as_bytes())
        .map_err(|error| {
            CarbideError::AttestBindKeyError(format!("could not unmarshall EK cert: {error}"))
        })?
        .1;
    let pub_key_cert_data = cert.public_key().parsed().map_err(|error| {
        CarbideError::AttestBindKeyError(format!("could not get EK cert data: {error}"))
    })?;
    let X509PublicKey::RSA(cert_key) = pub_key_cert_data else {
        return Err(CarbideError::AttestBindKeyError(
            "TPM EK is not in RSA format".to_string(),
        ));
    };
    let modulus = BoxedUint::from_be_slice_vartime(cert_key.modulus);
    let exponent = BoxedUint::from(tpm::verifier::RSA_DEFAULT_EXPONENT);
    let pub_key_cert = RsaPublicKey::new(modulus, exponent).map_err(|error| {
        CarbideError::AttestBindKeyError(format!(
            "could not create RsaPublicKey from EK cert: {error}"
        ))
    })?;

    let pub_key_ek = tpm::verifier::ek_public_key(ek_pub)
        .map_err(|error| CarbideError::AttestBindKeyError(error.to_string()))?;
    Ok((pub_key_ek == pub_key_cert, pub_key_ek))
}

pub(crate) async fn has_passed_attestation<DB: AsDbReader>(
    db: &mut DB,
    machine_id: &MachineId,
    report_id: &MeasurementReportId,
) -> CarbideResult<bool> {
    let measuring_outcome = handle_measuring_state(
        &MeasuringState::WaitingForMeasurements,
        machine_id,
        db,
        true,
        Utc::now(),
        chrono::Duration::MAX,
    )
    .await
    .map_err(|e| CarbideError::AttestQuoteError(e.to_string()))?;

    if measuring_outcome != MeasuringOutcome::PassedOk {
        return Ok(false);
    }

    // Read the report ID and passing state from the same latest journal entry.
    let current =
        db::measured_boot::journal::get_latest_for_machine_id(db.as_db_reader(), *machine_id)
            .await?;
    Ok(current.is_some_and(|entry| {
        entry.report_id == *report_id
            && entry.state == ::measured_boot::records::MeasurementMachineState::Measured
    }))
}

#[cfg(test)]
mod tests {
    use carbide_instrument::testing::{MetricsCapture, capture_logs};

    use super::*;

    /// Every failing verification writes one WARN line (the event log as a
    /// field) AND moves the failure counter under its cause label; a passing
    /// verification emits nothing. The `verification_error` cause -- the
    /// checks themselves erroring in `attest_quote` -- rides the same event
    /// with the underlying reason as the `error` field.
    #[test]
    fn verification_failure_logs_and_counts_by_cause() {
        let event_log = Some(b"tpm event log".to_vec());

        let test_meter = carbide_utils::test_support::test_meter::TestMeter::default();
        let instrumentation = carbide_instrument::Instrumentation::new(test_meter.meter());
        let metrics = MetricsCapture::for_registry(test_meter.registry());
        let logs = capture_logs(|| {
            assert!(verify_quote_state(&instrumentation, true, true, &event_log).is_ok());
            assert!(verify_quote_state(&instrumentation, false, true, &event_log).is_err());
            assert!(verify_quote_state(&instrumentation, true, false, &event_log).is_err());
            assert!(verify_quote_state(&instrumentation, false, false, &event_log).is_err());
            instrumentation.emit(MeasuredBootVerificationFailed {
                cause: MeasuredBootVerificationFailureCause::VerificationError,
                event_log: event_log_to_string(&event_log),
                error: "PCR signature verification failed: bad AK".to_string(),
            });
        });

        assert_eq!(logs.len(), 4, "the success case must not log");
        let field = |log: &carbide_instrument::testing::CapturedLog, name: &str| {
            log.fields
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        for (log, cause_label, error) in [
            (&logs[0], "signature_invalid", ""),
            (&logs[1], "hash_mismatch", ""),
            (&logs[2], "signature_and_hash_mismatch", ""),
            (
                &logs[3],
                "verification_error",
                "PCR signature verification failed: bad AK",
            ),
        ] {
            assert_eq!(log.level, tracing::Level::WARN, "cause {cause_label}");
            assert_eq!(log.message, "measured boot quote verification failed");
            assert_eq!(field(log, "cause"), Some(cause_label.to_string()));
            assert_eq!(field(log, "event_log"), Some("tpm event log".to_string()));
            assert_eq!(field(log, "error"), Some(error.to_string()));

            assert_eq!(
                metrics.counter_delta(
                    "carbide_measured_boot_verification_failures_total",
                    &[("cause", cause_label)],
                ),
                1.0,
                "counter for cause={cause_label}"
            );
        }
    }
}
