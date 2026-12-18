// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Site Manager's request and response bodies.
//!
//! The REST API, Workflow and Site Agent all speak these shapes, so the field
//! names and the omission behavior below are the wire contract. Requests omit
//! empty fields and tolerate missing ones; [`SiteGetResponse`] returns every
//! field, empty ones as their zero value.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// Body of `POST /v1/site`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SiteCreateRequest {
    /// UUID for the new Site.
    #[serde(rename = "siteuuid", default, skip_serializing_if = "String::is_empty")]
    pub(crate) site_uuid: String,
    /// Optional display name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) name: String,
    /// Service provider the Site belongs to.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) provider: String,
    /// Fleet Command organization matching `provider`.
    #[serde(rename = "fcorg", default, skip_serializing_if = "String::is_empty")]
    pub(crate) fc_org: String,
}

/// Body of `GET /v1/site/{uuid}`. Every field is present; absent values are
/// returned as their zero value rather than omitted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SiteGetResponse {
    /// UUID taken from the request path, not from the stored spec.
    #[serde(rename = "siteuuid")]
    pub(crate) site_uuid: String,
    /// Display name.
    pub(crate) name: String,
    /// Service provider the Site belongs to.
    pub(crate) provider: String,
    /// Fleet Command organization matching `provider`.
    #[serde(rename = "fcorg")]
    pub(crate) fc_org: String,
    /// How far the Site has progressed through its bootstrap handshake.
    #[serde(rename = "bootstrapstate")]
    pub(crate) bootstrap_state: String,
    /// Site control plane status, reported by the Site itself.
    #[serde(rename = "controlplanestatus")]
    pub(crate) control_plane_status: String,
    /// The current passcode, whether or not it is still valid.
    pub(crate) otp: String,
    /// When `otp` expires, encoded as RFC 3339. Null when the stored expiry is
    /// missing or unparseable.
    #[serde(rename = "otpexpiry", with = "time::serde::rfc3339::option")]
    pub(crate) otp_expiry: Option<OffsetDateTime>,
}

/// Body of `POST /v1/sitecreds`, sent by a bootstrapping Site Agent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SiteCredsRequest {
    /// UUID of the Site claiming the credentials.
    #[serde(rename = "siteuuid", default, skip_serializing_if = "String::is_empty")]
    pub(crate) site_uuid: String,
    /// The passcode issued when the Site was created or last rolled.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) otp: String,
}

/// Reply to `POST /v1/sitecreds`: the Site's client identity and the CA that
/// signed the services it will call.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SiteCredsResponse {
    /// PEM private key.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) key: String,
    /// PEM client certificate for `key`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) certificate: String,
    /// PEM CA certificate used to verify servers.
    #[serde(
        rename = "cacertificate",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub(crate) ca_certificate: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::macros::datetime;

    use super::*;

    #[test]
    fn create_request_accepts_a_body_with_fields_missing() {
        let request: SiteCreateRequest =
            serde_json::from_value(json!({ "siteuuid": "site-uuid" })).unwrap();
        assert_eq!(
            request,
            SiteCreateRequest {
                site_uuid: "site-uuid".to_string(),
                ..SiteCreateRequest::default()
            }
        );
    }

    #[test]
    fn create_request_ignores_fields_it_does_not_know() {
        let request: SiteCreateRequest =
            serde_json::from_value(json!({ "name": "site-a", "future": "value" })).unwrap();
        assert_eq!(request.name, "site-a");
    }

    #[test]
    fn get_response_returns_every_field_including_the_empty_ones() {
        assert_eq!(
            serde_json::to_value(SiteGetResponse::default()).unwrap(),
            json!({
                "siteuuid": "",
                "name": "",
                "provider": "",
                "fcorg": "",
                "bootstrapstate": "",
                "controlplanestatus": "",
                "otp": "",
                "otpexpiry": null,
            })
        );
    }

    #[test]
    fn get_response_renders_an_expiry_as_rfc_3339() {
        let response = SiteGetResponse {
            otp_expiry: Some(datetime!(2026-10-06 00:00:00 UTC)),
            ..SiteGetResponse::default()
        };
        assert_eq!(
            serde_json::to_value(response).unwrap()["otpexpiry"],
            json!("2026-10-06T00:00:00Z")
        );
    }

    #[test]
    fn creds_response_omits_the_fields_it_has_no_value_for() {
        let response = SiteCredsResponse {
            key: "key-pem".to_string(),
            certificate: String::new(),
            ca_certificate: "ca-pem".to_string(),
        };
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            json!({ "key": "key-pem", "cacertificate": "ca-pem" })
        );
    }
}
