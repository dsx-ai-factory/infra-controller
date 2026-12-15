// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Site Manager's `forge.nvidia.io/v1` Site resource.
//!
//! The CustomResourceDefinition shipped with the Helm chart
//! (`helm/rest/nico-rest/charts/nico-rest-site-manager/crds/site.yaml`) and the
//! kustomize base owns the schema. These types map the fields Site Manager
//! reads and writes, so a schema change there has to reach them.

use kube::core::{ApiResource, GroupVersionKind, Object};
use serde::{Deserialize, Serialize};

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
    /// Expiry as RFC 3339, written by [`crate::api::handler::otp`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) timestamp: String,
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
    use carbide_test_support::value_scenarios;

    use super::*;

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
