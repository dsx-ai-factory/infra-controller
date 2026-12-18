// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Bootstrap passcodes and the expiry that retires them.
//!
//! A Site's OTP and the expiry time are stored in its status, as RFC 3339,
//! which is also what REST clients are answered with.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::crds::OtpInfo;

/// Random bytes in a passcode, before base64. 160 bits of entropy, which no
/// client enumerates: a wrong passcode is answered without a hint.
const PASSCODE_BYTES: usize = 20;

/// Why a stored expiry could not be read.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum ExpiryError {
    /// The Site has no expiry recorded, so the OTP was never issued
    #[error("empty timestamp")]
    Missing,
    /// The recorded expiry is corrupt
    #[error("unparseable timestamp: {0}")]
    Unparseable(String),
}

/// Builds a passcode that stops being accepted `validity` from now.
///
/// `validity` is bounded by the `--otp-duration` flag, so the expiry cannot
/// run past the representable range.
pub(crate) fn generate(validity: Duration) -> OtpInfo {
    let passcode = URL_SAFE.encode(rand::random::<[u8; PASSCODE_BYTES]>());
    let expiry = OffsetDateTime::now_utc() + validity;
    OtpInfo {
        passcode,
        timestamp: expiry
            .format(&Rfc3339)
            .expect("an expiry within --otp-duration of now is always RFC 3339 representable"),
    }
}

/// When `otp` stops being accepted.
pub(crate) fn expiry(otp: &OtpInfo) -> Result<OffsetDateTime, ExpiryError> {
    if otp.timestamp.is_empty() {
        return Err(ExpiryError::Missing);
    }
    OffsetDateTime::parse(&otp.timestamp, &Rfc3339)
        .map_err(|error| ExpiryError::Unparseable(error.to_string()))
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::scenarios;
    use time::macros::datetime;

    use super::*;

    #[test]
    fn a_passcode_is_url_safe_base64_of_twenty_random_bytes() {
        let otp = generate(Duration::from_secs(60));
        let decoded = URL_SAFE.decode(&otp.passcode).expect("URL-safe base64");
        assert_eq!(decoded.len(), PASSCODE_BYTES);
        // Padded, as Go's base64.URLEncoding was: 20 bytes is not a multiple of 3.
        assert_eq!(otp.passcode.len(), 28);
        assert!(otp.passcode.ends_with('='));
    }

    #[test]
    fn two_passcodes_in_a_row_differ() {
        let validity = Duration::from_secs(60);
        assert_ne!(generate(validity).passcode, generate(validity).passcode);
    }

    #[test]
    fn a_generated_expiry_reads_back_as_the_instant_it_was_written_for() {
        let before = OffsetDateTime::now_utc();
        let otp = generate(Duration::from_secs(24 * 3600));
        let parsed = expiry(&otp).expect("a freshly generated expiry parses");
        assert!(parsed >= before + Duration::from_secs(24 * 3600));
        assert!(parsed <= OffsetDateTime::now_utc() + Duration::from_secs(24 * 3600));
    }

    #[test]
    fn stored_expiries_parse_or_say_why_they_did_not() {
        scenarios!(run = |timestamp: &str| {
            expiry(&OtpInfo {
                passcode: String::new(),
                timestamp: timestamp.to_string(),
            })
        };
            "written by this service, or by the Go service it replaces" {
                "2026-11-24T04:00:00Z" => Yields(datetime!(2026-11-24 04:00:00 UTC)),
                "2026-11-24T04:00:00.123456789Z" =>
                    Yields(datetime!(2026-11-24 04:00:00.123456789 UTC)),
                "2026-11-23T20:00:00-08:00" =>
                    Yields(datetime!(2026-11-23 20:00:00 -8:00)),
            }

            "a Site whose status carries no usable expiry" {
                "" => FailsWith(ExpiryError::Missing),
                "not-a-timestamp" => Fails,
                "2026-11-24 04:00:00 +0000 UTC" => Fails,
            }
        );
    }
}
