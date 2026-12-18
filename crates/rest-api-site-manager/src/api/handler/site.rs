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
use tracing::field::Empty;

use crate::api::error::ApiError;
use crate::api::handler::{
    decode_body, is_already_exists, otp, site_error, site_resource_name, write_status,
};
use crate::crds;
use crate::crds::{BootstrapState, Site, SiteSpec, SiteStatus};
use crate::types::{SiteCreateRequest, SiteGetResponse};

/// What the Site handlers work with: the Sites in Site Manager's namespace and
/// how long the OTPs they issue stay valid.
#[derive(Clone)]
pub(crate) struct Sites {
    /// Site resources in Site Manager's namespace.
    pub(crate) api: Api<Site>,
    /// Lifetime of a newly issued OTP, from `--otp-duration`.
    pub(crate) otp_validity: Duration,
}

/// Creates the Site resource and its first OTP.
///
/// Answers `400` for a body that cannot be read or a Site that already exists,
/// and `200` with no body once the Site is waiting for its handshake.
#[tracing::instrument(
    skip_all,
    fields(model = "Site", handler = "Create", site_resource_name = Empty)
)]
pub(crate) async fn create(
    State(sites): State<Sites>,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    tracing::info!("started API handler");

    let request: SiteCreateRequest = decode_body(&body).map_err(|error| {
        tracing::warn!(%error, "failed to decode the Site create request");
        ApiError::bad_request("Failed to parse request data, potentially invalid structure")
    })?;

    let name = site_resource_name(&request.site_uuid);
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

    let otp = otp::generate(sites.otp_validity);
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
pub(crate) async fn get(
    State(sites): State<Sites>,
    Path(uuid): Path<String>,
) -> Result<Json<SiteGetResponse>, ApiError> {
    tracing::info!("started API handler");

    let name = site_resource_name(&uuid);
    tracing::Span::current().record("site_resource_name", &name);

    let site = sites.api.get(&name).await.map_err(|error| {
        tracing::error!(%error, "failed to retrieve Site");
        site_error(&error, "Failed to retrieve Site")
    })?;
    let status = site.status.unwrap_or_default();

    // A Site whose expiry is missing or unreadable is returned with a null
    // expiry, rather than failing the read.
    let otp_expiry = otp::expiry(&status.otp).ok();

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
pub(crate) async fn delete(
    State(sites): State<Sites>,
    Path(uuid): Path<String>,
) -> Result<StatusCode, ApiError> {
    tracing::info!("started API handler");

    let name = site_resource_name(&uuid);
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
pub(crate) async fn register(
    State(sites): State<Sites>,
    Path(uuid): Path<String>,
) -> Result<StatusCode, ApiError> {
    tracing::info!("started API handler");

    let name = site_resource_name(&uuid);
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
pub(crate) async fn roll(
    State(sites): State<Sites>,
    Path(uuid): Path<String>,
) -> Result<StatusCode, ApiError> {
    tracing::info!("started API handler");

    let name = site_resource_name(&uuid);
    tracing::Span::current().record("site_resource_name", &name);

    let mut site = sites.api.get(&name).await.map_err(|error| {
        tracing::error!(%error, "failed to retrieve Site");
        site_error(&error, "Failed to retrieve Site")
    })?;

    let otp = otp::generate(sites.otp_validity);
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
