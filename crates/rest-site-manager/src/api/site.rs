// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The Site resource: create, read, delete, register and roll.
//!
//! Every handler but [`create`] takes the Site UUID from the request path and
//! works on the resource [`site_resource_name`] names for it. Only [`create`]
//! reads a body, and only [`get`] answers with one; the rest answer `200` with
//! nothing, which is what the REST API expects.

use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use kube::Api;
use kube::api::{DeleteParams, PostParams};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tracing::field::Empty;

use super::{decode_body, is_already_exists, site_error, site_resource_name, write_status};
use crate::api::error::ApiError;
use crate::crds;
use crate::crds::{BootstrapState, OtpInfo, Site, SiteSpec, SiteStatus};

/// What the Site handlers work with: the Sites in Site Manager's namespace and
/// how long the OTPs they issue stay valid.
#[derive(Clone)]
pub(crate) struct Sites {
    /// Site resources in Site Manager's namespace.
    pub(crate) api: Api<Site>,
    /// Lifetime of a newly issued OTP, from `--otp-duration`.
    pub(crate) otp_validity: Duration,
}

/// Deserializes a JSON `null` as an empty string, for consistency with omitted
/// string fields.
fn null_as_empty<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// Body of `POST /v1/site`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SiteCreateRequest {
    /// UUID for the new Site.
    #[serde(rename = "siteuuid", default, skip_serializing_if = "String::is_empty")]
    site_uuid: String,
    /// Optional display name.
    #[serde(
        default,
        deserialize_with = "null_as_empty",
        skip_serializing_if = "String::is_empty"
    )]
    name: String,
    /// Service provider the Site belongs to.
    #[serde(
        default,
        deserialize_with = "null_as_empty",
        skip_serializing_if = "String::is_empty"
    )]
    provider: String,
    /// Fleet Command organization matching `provider`.
    #[serde(
        rename = "fcorg",
        default,
        deserialize_with = "null_as_empty",
        skip_serializing_if = "String::is_empty"
    )]
    fc_org: String,
}

/// Body of `GET /v1/site/{uuid}`. Every field is present; absent values are
/// returned as their zero value rather than omitted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SiteGetResponse {
    /// UUID taken from the request path, not from the stored spec.
    #[serde(rename = "siteuuid")]
    site_uuid: String,
    /// Display name.
    name: String,
    /// Service provider the Site belongs to.
    provider: String,
    /// Fleet Command organization matching `provider`.
    #[serde(rename = "fcorg")]
    fc_org: String,
    /// How far the Site has progressed through its bootstrap handshake.
    #[serde(rename = "bootstrapstate")]
    bootstrap_state: String,
    /// Site control plane status, reported by the Site itself.
    #[serde(rename = "controlplanestatus")]
    control_plane_status: String,
    /// The current passcode, whether or not it is still valid.
    otp: String,
    /// When `otp` expires, encoded as RFC 3339. Null when the stored expiry is
    /// missing or unparseable.
    #[serde(rename = "otpexpiry", with = "time::serde::rfc3339::option")]
    otp_expiry: Option<OffsetDateTime>,
}

/// Creates the Site resource and its first OTP.
///
/// Answers `400` for a body that cannot be read, an invalid Site UUID, or a
/// Site that already exists, and `200` with no body once the Site is waiting
/// for its handshake.
#[tracing::instrument(
    skip_all,
    fields(model = "Site", handler = "Create", site_resource_name = Empty)
)]
pub(super) async fn create(
    State(sites): State<Sites>,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    tracing::info!("started API handler");

    let request: SiteCreateRequest = decode_body(&body).map_err(|error| {
        tracing::warn!(%error, "failed to decode the Site create request");
        ApiError::bad_request("Failed to parse request data, potentially invalid structure")
    })?;

    let Some(name) = site_resource_name(&request.site_uuid) else {
        tracing::warn!("invalid Site UUID in create request");
        return Err(ApiError::bad_request("Invalid site UUID"));
    };
    tracing::Span::current().record("site_resource_name", &name);

    let site = Site::new(
        &name,
        &crds::api_resource(),
        SiteSpec {
            uuid: request.site_uuid,
            site_name: request.name,
            provider: request.provider,
            fc_org: request.fc_org,
        },
    );
    if let Err(error) = sites.api.create(&PostParams::default(), &site).await {
        tracing::error!(%error, "failed to create Site");
        return Err(if is_already_exists(&error) {
            ApiError::bad_request("Site already exists")
        } else {
            ApiError::internal("Failed to create Site")
        });
    }

    // The status is written as a second step, so a Site exists for a moment
    // with no OTP. A Site Agent arriving in that window is refused and retries.
    let mut site = sites.api.get(&name).await.map_err(|error| {
        tracing::error!(%error, "failed to retrieve created Site");
        ApiError::internal("Failed to retrieve created Site")
    })?;

    let otp = OtpInfo::generate(sites.otp_validity);
    let expiry = otp.timestamp.clone();
    site.status = Some(SiteStatus {
        otp,
        bootstrap_state: BootstrapState::AwaitHandshake,
        control_plane_status: String::new(),
    });
    write_status(&sites.api, &mut site).await.map_err(|error| {
        tracing::error!(%error, "failed to update Site status");
        ApiError::internal("Failed to update Site status")
    })?;

    tracing::info!(otp_expiry = %expiry, "created Site");
    Ok(StatusCode::OK)
}

/// Returns a Site with its current OTP.
///
/// Answers `404` for a Site that does not exist.
#[tracing::instrument(
    skip_all,
    fields(model = "Site", handler = "Get", site_resource_name = Empty)
)]
pub(super) async fn get(
    State(sites): State<Sites>,
    Path(uuid): Path<String>,
) -> Result<Json<SiteGetResponse>, ApiError> {
    tracing::info!("started API handler");

    let Some(name) = site_resource_name(&uuid) else {
        tracing::warn!("invalid Site UUID");
        return Err(ApiError::not_found("Site not found"));
    };
    tracing::Span::current().record("site_resource_name", &name);

    let site = sites.api.get(&name).await.map_err(|error| {
        tracing::error!(%error, "failed to retrieve Site");
        site_error(&error, "Failed to retrieve Site")
    })?;
    let status = site.status.unwrap_or_default();

    // A Site whose expiry is missing or unreadable is returned with a null
    // expiry, rather than failing the read.
    let otp_expiry = status.otp.expiry().ok();

    Ok(Json(SiteGetResponse {
        site_uuid: uuid,
        name: site.spec.site_name,
        provider: site.spec.provider,
        fc_org: site.spec.fc_org,
        bootstrap_state: status.bootstrap_state.into(),
        control_plane_status: status.control_plane_status,
        otp: status.otp.passcode,
        otp_expiry,
    }))
}

/// Deletes a Site.
///
/// Answers `404` for a Site that does not exist, which the REST API reads as
/// already deleted.
#[tracing::instrument(
    skip_all,
    fields(model = "Site", handler = "Delete", site_resource_name = Empty)
)]
pub(super) async fn delete(
    State(sites): State<Sites>,
    Path(uuid): Path<String>,
) -> Result<StatusCode, ApiError> {
    tracing::info!("started API handler");

    let Some(name) = site_resource_name(&uuid) else {
        tracing::warn!("invalid Site UUID");
        return Err(ApiError::not_found("Site not found"));
    };
    tracing::Span::current().record("site_resource_name", &name);

    sites
        .api
        .delete(&name, &DeleteParams::default())
        .await
        .map_err(|error| {
            tracing::error!(%error, "failed to delete Site");
            site_error(&error, "Failed to delete Site")
        })?;

    tracing::info!("deleted Site");
    Ok(StatusCode::OK)
}

/// Marks a Site's registration as complete, and retires its OTP for good.
#[tracing::instrument(
    skip_all,
    fields(model = "Site", handler = "Register", site_resource_name = Empty)
)]
pub(super) async fn register(
    State(sites): State<Sites>,
    Path(uuid): Path<String>,
) -> Result<StatusCode, ApiError> {
    tracing::info!("started API handler");

    let Some(name) = site_resource_name(&uuid) else {
        tracing::warn!("invalid Site UUID");
        return Err(ApiError::not_found("Site not found"));
    };
    tracing::Span::current().record("site_resource_name", &name);

    let mut site = sites.api.get(&name).await.map_err(|error| {
        tracing::error!(%error, "failed to retrieve Site");
        site_error(&error, "Failed to retrieve Site")
    })?;

    site.status.get_or_insert_default().bootstrap_state = BootstrapState::RegistrationComplete;
    write_status(&sites.api, &mut site).await.map_err(|error| {
        tracing::error!(%error, "failed to update Site status");
        site_error(&error, "Failed to update Site status")
    })?;

    tracing::info!("Site registration complete");
    Ok(StatusCode::OK)
}

/// Replaces a Site's OTP and sets it waiting for the handshake again.
///
/// This is how a Site whose OTP expired, or whose credentials have to be
/// reissued, is brought back to a bootstrappable state. Answers `404` for a
/// Site that does not exist.
#[tracing::instrument(
    skip_all,
    fields(model = "Site", handler = "Roll", site_resource_name = Empty)
)]
pub(super) async fn roll(
    State(sites): State<Sites>,
    Path(uuid): Path<String>,
) -> Result<StatusCode, ApiError> {
    tracing::info!("started API handler");

    let Some(name) = site_resource_name(&uuid) else {
        tracing::warn!("invalid Site UUID");
        return Err(ApiError::not_found("Site not found"));
    };
    tracing::Span::current().record("site_resource_name", &name);

    let mut site = sites.api.get(&name).await.map_err(|error| {
        tracing::error!(%error, "failed to retrieve Site");
        site_error(&error, "Failed to retrieve Site")
    })?;

    let otp = OtpInfo::generate(sites.otp_validity);
    let expiry = otp.timestamp.clone();
    let status = site.status.get_or_insert_default();
    status.otp = otp;
    status.bootstrap_state = BootstrapState::AwaitHandshake;
    write_status(&sites.api, &mut site).await.map_err(|error| {
        tracing::error!(%error, "failed to update Site status");
        site_error(&error, "Failed to update Site status")
    })?;

    tracing::info!(otp_expiry = %expiry, "rolled Site");
    Ok(StatusCode::OK)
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
    fn create_request_treats_explicit_null_optional_fields_as_empty() {
        let request: SiteCreateRequest = serde_json::from_value(json!({
            "siteuuid": "site-uuid",
            "name": null,
            "provider": null,
            "fcorg": null,
        }))
        .unwrap();
        assert_eq!(
            request,
            SiteCreateRequest {
                site_uuid: "site-uuid".to_string(),
                ..SiteCreateRequest::default()
            }
        );

        assert!(serde_json::from_value::<SiteCreateRequest>(json!({ "siteuuid": null })).is_err());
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
}
