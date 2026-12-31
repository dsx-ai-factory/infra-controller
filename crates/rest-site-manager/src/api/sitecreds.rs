// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The handshake that turns a Site's OTP into its client credentials.

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use kube::Api;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tracing::field::Empty;

use super::{decode_body, is_not_found, site_resource_name, write_status};
use crate::api::error::ApiError;
use crate::certmanager;
use crate::crds::{BootstrapState, Site};

/// Validity of a Site's client certificate, 90 days. Site Agent renews well
/// before this.
const CLIENT_CERTIFICATE_TTL_HOURS: u32 = 90 * 24;

/// How much of a passcode a diagnostic log may carry. Four characters tell two
/// OTPs apart and leave the remaining 136 bits out of the logs
const PASSCODE_LOG_PREFIX_LEN: usize = 4;

/// What the credentials handler works with.
#[derive(Clone)]
pub(crate) struct SiteCreds {
    /// Site resources in Site Manager's namespace, holding the OTPs to check.
    pub(crate) sites: Api<Site>,
    /// Cert Manager, which issues the client certificate and holds the CA.
    pub(crate) cert_manager: Arc<certmanager::Client>,
}

/// Body of `POST /v1/sitecreds`, sent by a bootstrapping Site Agent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SiteCredsRequest {
    /// UUID of the Site claiming the credentials.
    #[serde(rename = "siteuuid", default, skip_serializing_if = "String::is_empty")]
    site_uuid: String,
    /// The passcode issued when the Site was created or last rolled.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    otp: String,
}

/// Reply to `POST /v1/sitecreds`: the Site's client identity and the CA that
/// signed the services it will call.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SiteCredsResponse {
    /// PEM private key.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    key: String,
    /// PEM client certificate for `key`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    certificate: String,
    /// PEM CA certificate used to verify servers.
    #[serde(
        rename = "cacertificate",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    ca_certificate: String,
}

/// Issues a Site's client credentials in exchange for its OTP.
///
/// Every failure after the body is read answers `500`, as Site Agent expects.
#[tracing::instrument(
    skip_all,
    fields(
        model = "SiteCreds",
        handler = "Create",
        site_resource_name = Empty,
        otp = Empty,
    )
)]
pub(super) async fn create(
    State(state): State<SiteCreds>,
    body: Bytes,
) -> Result<Json<SiteCredsResponse>, ApiError> {
    tracing::info!("started API handler");

    let request: SiteCredsRequest = decode_body(&body).map_err(|error| {
        tracing::warn!(%error, "failed to decode the Site credentials request");
        ApiError::bad_request("Failed to parse request data, potentially invalid structure")
    })?;

    let span = tracing::Span::current();
    span.record("otp", redacted(&request.otp));
    let Some(name) = site_resource_name(&request.site_uuid) else {
        tracing::warn!("invalid Site UUID in credentials request");
        return Err(ApiError::internal(format!(
            "Site {} not found",
            request.site_uuid
        )));
    };
    span.record("site_resource_name", &name);

    let mut site = state.sites.get(&name).await.map_err(|error| {
        tracing::error!(%error, "failed to retrieve Site");
        if is_not_found(&error) {
            ApiError::internal(format!("Site {} not found", request.site_uuid))
        } else {
            ApiError::internal("Unable to retrieve Site, check logs")
        }
    })?;
    let status = site.status.get_or_insert_default();

    // Checked before the passcode itself: a Site past its handshake has no
    // live OTP to compare against, and saying so is the more useful answer.
    if status.bootstrap_state != BootstrapState::AwaitHandshake {
        tracing::info!(
            bootstrap_state = status.bootstrap_state.as_str(),
            "credentials requested with a used OTP"
        );
        return Err(ApiError::internal("OTP already used"));
    }
    if request.otp != status.otp.passcode {
        tracing::info!("credentials requested with a wrong OTP");
        return Err(ApiError::internal("Bad OTP"));
    }

    let expiry = status.otp.expiry().map_err(|error| {
        tracing::error!(
            %error,
            otp_expiry = status.otp.timestamp,
            "failed to parse the OTP expiry"
        );
        ApiError::internal("Failed to parse OTP expiry, check logs")
    })?;
    if OffsetDateTime::now_utc() > expiry {
        tracing::info!(
            otp_expiry = status.otp.timestamp,
            "credentials requested with an expired OTP"
        );
        return Err(ApiError::internal("OTP expired"));
    }

    tracing::info!("getting credentials for Site");
    let certificate = state
        .cert_manager
        .issue_certificate("client", &request.site_uuid, CLIENT_CERTIFICATE_TTL_HOURS)
        .await
        .map_err(|error| {
            tracing::error!(%error, "failed to issue a client certificate");
            ApiError::internal("Error getting creds, check logs")
        })?;
    let ca_certificate = state.cert_manager.get_ca().await.map_err(|error| {
        tracing::error!(%error, "failed to get the CA certificate");
        ApiError::internal("Error getting CA, check logs")
    })?;

    // The OTP is spent last. A failure here leaves the Site able to ask again
    // and collect a certificate.
    status.bootstrap_state = BootstrapState::HandshakeComplete;
    write_status(&state.sites, &mut site)
        .await
        .map_err(|error| {
            tracing::error!(%error, "failed to update Site status");
            ApiError::internal("Failed to update Site status, check logs")
        })?;

    Ok(Json(SiteCredsResponse {
        key: certificate.key,
        certificate: certificate.certificate,
        ca_certificate,
    }))
}

/// Renders a passcode for a diagnostic log: its first few characters, a marker
/// for the withheld remainder, and its length.
fn redacted(passcode: &str) -> String {
    let length = passcode.len();
    match passcode.get(..PASSCODE_LOG_PREFIX_LEN) {
        Some(prefix) if length > PASSCODE_LOG_PREFIX_LEN => {
            format!("{prefix}[REDACTED] len={length}")
        }
        _ => format!("[REDACTED] len={length}"),
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;
    use serde_json::json;

    use super::*;

    #[test]
    fn a_logged_passcode_keeps_four_characters_at_most() {
        value_scenarios!(run = |passcode: &str| redacted(passcode);
            "a real passcode, 20 bytes in base64" {
                "8Nn5Qk0mVQqHqk2hXwfXQz1Yk5A=" => "8Nn5[REDACTED] len=28".to_string(),
            }

            "a passcode too short to give anything away" {
                "8Nn5" => "[REDACTED] len=4".to_string(),
                "" => "[REDACTED] len=0".to_string(),
            }

            "a passcode whose fourth byte lands mid-character" {
                "é€a" => "[REDACTED] len=6".to_string(),
            }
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
