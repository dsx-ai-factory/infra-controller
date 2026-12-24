// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Site Manager's `forge.nvidia.io/v1` Site resource.
//!
//! The CustomResourceDefinition shipped with the Helm chart
//! (`helm/rest/nico-rest/charts/nico-rest-site-manager/crds/site.yaml`) and the
//! kustomize base owns the schema. These types map the fields Site Manager
//! reads and writes, so a schema change there has to reach them.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE;
use kube::core::{ApiResource, GroupVersionKind, Object};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// Random bytes in a passcode, before base64. 160 bits of entropy, which no
/// client enumerates: a wrong passcode is answered without a hint.
const PASSCODE_BYTES: usize = 20;

/// Why a stored OTP expiry could not be read.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum ExpiryError {
    /// The Site has no expiry recorded, so the OTP was never issued
    #[error("empty timestamp")]
    Missing,
    /// The recorded expiry is corrupt
    #[error("unparseable timestamp: {0}")]
    Unparseable(String),
}

/// A Site and the status subresource Site Manager writes. `status` is absent
/// until the first status write, which is the create handler's last step.
pub(crate) type Site = Object<SiteSpec, SiteStatus>;

/// Identifies `sites.forge.nvidia.io/v1` to the typed API handle.
pub(crate) fn api_resource() -> ApiResource {
    ApiResource::from_gvk_with_plural(
        &GroupVersionKind::gvk("forge.nvidia.io", "v1", "Site"),
        "sites",
    )
}

/// The Site fields the REST API supplies at creation. All of them are optional
/// on the wire; Site Manager stores whatever arrives without validating it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SiteSpec {
    /// Site UUID, also the suffix of the resource name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) uuid: String,
    /// Operator-chosen display name.
    #[serde(rename = "sitename", default, skip_serializing_if = "String::is_empty")]
    pub(crate) site_name: String,
    /// Service provider the Site belongs to.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) provider: String,
    /// Fleet Command organization matching `provider`.
    #[serde(rename = "fcorg", default, skip_serializing_if = "String::is_empty")]
    pub(crate) fc_org: String,
}

/// Bootstrap progress and the current OTP. Site Manager owns every field;
/// `control_plane_status` is written by other components and only read here.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SiteStatus {
    /// The OTP a Site Agent exchanges for its client credentials.
    #[serde(default)]
    pub(crate) otp: OtpInfo,
    /// How far the Site has progressed through its bootstrap handshake.
    #[serde(
        rename = "bootstrapstate",
        default,
        skip_serializing_if = "BootstrapState::is_unset"
    )]
    pub(crate) bootstrap_state: BootstrapState,
    /// Site control plane status, reported by the Site itself.
    #[serde(
        rename = "controlplanestatus",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub(crate) control_plane_status: String,
}

/// A passcode and when it stops being accepted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OtpInfo {
    /// The passcode itself, URL-safe base64.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) passcode: String,
    /// Expiry as RFC 3339, written by [`Self::generate`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) timestamp: String,
}

impl OtpInfo {
    /// Builds a passcode that stops being accepted `validity` from now.
    ///
    /// `validity` is bounded by the `--otp-duration` flag, so the expiry cannot
    /// run past the representable range.
    pub(crate) fn generate(validity: Duration) -> Self {
        let passcode = URL_SAFE.encode(rand::random::<[u8; PASSCODE_BYTES]>());
        let expiry = OffsetDateTime::now_utc() + validity;
        Self {
            passcode,
            timestamp: expiry
                .format(&Rfc3339)
                .expect("an expiry within --otp-duration of now is always RFC 3339 representable"),
        }
    }

    /// When this passcode stops being accepted.
    pub(crate) fn expiry(&self) -> Result<OffsetDateTime, ExpiryError> {
        if self.timestamp.is_empty() {
            return Err(ExpiryError::Missing);
        }
        OffsetDateTime::parse(&self.timestamp, &Rfc3339)
            .map_err(|error| ExpiryError::Unparseable(error.to_string()))
    }
}

/// Where a Site is in its bootstrap handshake.
///
/// The CRD types this as a free-form string, so an unrecognized value
/// round-trips through [`Self::Unrecognized`] rather than failing the request.
/// Only [`Self::AwaitHandshake`] releases credentials; every other state,
/// recognized or not, refuses them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub(crate) enum BootstrapState {
    /// No state recorded yet, which is a Site between its create and its first
    /// status write.
    #[default]
    Unset,
    /// Waiting for a Site Agent to exchange the OTP for client credentials.
    AwaitHandshake,
    /// Credentials were handed out and the OTP is spent.
    HandshakeComplete,
    /// Registration finished; credentials are no longer available.
    RegistrationComplete,
    /// A value this build does not know, preserved verbatim.
    Unrecognized(String),
}

impl BootstrapState {
    /// The wire value, matching the strings the Go service wrote.
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Unset => "",
            Self::AwaitHandshake => "AwaitHandshake",
            Self::HandshakeComplete => "HandshakeComplete",
            Self::RegistrationComplete => "RegistrationComplete",
            Self::Unrecognized(state) => state,
        }
    }

    /// Whether no state has been recorded, which omits the field on write.
    pub(crate) fn is_unset(&self) -> bool {
        matches!(self, Self::Unset)
    }
}

impl From<String> for BootstrapState {
    fn from(state: String) -> Self {
        match state.as_str() {
            "" => Self::Unset,
            "AwaitHandshake" => Self::AwaitHandshake,
            "HandshakeComplete" => Self::HandshakeComplete,
            "RegistrationComplete" => Self::RegistrationComplete,
            _ => Self::Unrecognized(state),
        }
    }
}

impl From<BootstrapState> for String {
    fn from(state: BootstrapState) -> Self {
        match state {
            BootstrapState::Unrecognized(state) => state,
            state => state.as_str().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{scenarios, value_scenarios};
    use time::macros::datetime;

    use super::*;

    #[test]
    fn a_passcode_is_url_safe_base64_of_twenty_random_bytes() {
        let otp = OtpInfo::generate(Duration::from_secs(60));
        let decoded = URL_SAFE.decode(&otp.passcode).expect("URL-safe base64");
        assert_eq!(decoded.len(), PASSCODE_BYTES);
        // Padded, as Go's base64.URLEncoding was: 20 bytes is not a multiple of 3.
        assert_eq!(otp.passcode.len(), 28);
        assert!(otp.passcode.ends_with('='));
    }

    #[test]
    fn two_passcodes_in_a_row_differ() {
        let validity = Duration::from_secs(60);
        assert_ne!(
            OtpInfo::generate(validity).passcode,
            OtpInfo::generate(validity).passcode
        );
    }

    #[test]
    fn a_generated_expiry_reads_back_as_the_instant_it_was_written_for() {
        let before = OffsetDateTime::now_utc();
        let otp = OtpInfo::generate(Duration::from_secs(24 * 3600));
        let parsed = otp.expiry().expect("a freshly generated expiry parses");
        assert!(parsed >= before + Duration::from_secs(24 * 3600));
        assert!(parsed <= OffsetDateTime::now_utc() + Duration::from_secs(24 * 3600));
    }

    #[test]
    fn stored_expiries_parse_or_say_why_they_did_not() {
        scenarios!(run = |timestamp: &str| {
            OtpInfo {
                passcode: String::new(),
                timestamp: timestamp.to_string(),
            }
            .expiry()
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

    #[test]
    fn bootstrap_state_round_trips_through_its_wire_value() {
        value_scenarios!(run = |state: &str| String::from(BootstrapState::from(state.to_string()));
            "the states Site Manager writes" {
                "" => "".to_string(),
                "AwaitHandshake" => "AwaitHandshake".to_string(),
                "HandshakeComplete" => "HandshakeComplete".to_string(),
                "RegistrationComplete" => "RegistrationComplete".to_string(),
            }

            "a state from a newer writer survives a read-modify-write" {
                "Decommissioned" => "Decommissioned".to_string(),
                "awaithandshake" => "awaithandshake".to_string(),
            }
        );
    }

    #[test]
    fn status_omits_the_empty_fields_the_go_service_omitted() {
        let status = SiteStatus::default();
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            serde_json::json!({ "otp": {} })
        );
    }

    #[test]
    fn spec_maps_the_lowercase_crd_field_names() {
        let spec = SiteSpec {
            uuid: "11111111-2222-3333-4444-555555555555".to_string(),
            site_name: "site-a".to_string(),
            provider: "provider-a".to_string(),
            fc_org: "org-a".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&spec).unwrap(),
            serde_json::json!({
                "uuid": "11111111-2222-3333-4444-555555555555",
                "sitename": "site-a",
                "provider": "provider-a",
                "fcorg": "org-a",
            })
        );
    }
}
