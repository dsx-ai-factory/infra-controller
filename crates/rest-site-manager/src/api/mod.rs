// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Site Manager's HTTP surface: the route table, the handlers, and the shape
//! of a reply.
//!
//! The paths and methods below are the service's contract with the REST API,
//! Workflow and Site Agent.

pub(crate) mod error;
mod site;
mod sitecreds;
mod system;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::routing::{get, post};
use kube::Api;
use kube::api::PostParams;
use kube::core::TypeMeta;
use serde::de::DeserializeOwned;

use crate::api::error::ApiError;
pub(crate) use crate::api::site::Sites;
pub(crate) use crate::api::sitecreds::SiteCreds;
pub(crate) use crate::api::system::System;
use crate::authz::{self, Authorizer};
use crate::crds::{self, Site};
use crate::middleware::metrics::RequestMetrics;
use crate::middleware::{logger, metrics};
use crate::server;

/// Builds Site Manager's routes with their per-route middleware.
///
/// `authorizer` gates the administrative Site routes on the caller's SPIFFE
/// identity. `None` leaves them unauthenticated, which only an explicit
/// `DISABLED` mode asks for.
pub(crate) fn router(
    system: System,
    sites: Sites,
    site_creds: SiteCreds,
    request_metrics: RequestMetrics,
    authorizer: Option<Arc<Authorizer>>,
) -> Router {
    let system_routes = Router::new()
        .route("/healthz", get(system::healthz))
        .route("/version", get(system::version))
        .route("/metrics", get(system::metrics))
        .with_state(system)
        .route_layer(from_fn(server::deadline))
        .route_layer(from_fn_with_state(request_metrics.clone(), metrics::record));

    let mut site_routes = Router::new()
        .route("/v1/site", post(site::create))
        .route("/v1/site/{uuid}", get(site::get).delete(site::delete))
        .route("/v1/site/roll/{uuid}", post(site::roll))
        .route("/v1/site/register/{uuid}", post(site::register))
        .with_state(sites);
    // Innermost of the layers below, so a caller this turns away is still
    // logged and counted like any other answered request.
    if let Some(authorizer) = authorizer {
        site_routes = site_routes.route_layer(from_fn_with_state(authorizer, authz::authorize));
    }

    // A Site bootstrapping itself has only its OTP, so this route stays open
    // to callers without a client certificate.
    let creds_routes = Router::new()
        .route("/v1/sitecreds", post(sitecreds::create))
        .with_state(site_creds);

    // `deadline` sits inside `metrics::record` and `logger::logger` so a `503`
    // timeout is still counted and logged on the request span.
    system_routes.merge(
        site_routes
            .merge(creds_routes)
            .route_layer(from_fn(server::deadline))
            .route_layer(from_fn_with_state(request_metrics, metrics::record))
            .route_layer(from_fn(logger::logger)),
    )
}

/// The name of the Site resource holding the Site with this UUID.
fn site_resource_name(uuid: &str) -> String {
    format!("site-{uuid}")
}

/// Decodes a JSON request body.
///
/// The REST API doesn't set Content-Type, so Axum's `Json` extractor would
/// reject these bodies with `415` before a handler ran.
fn decode_body<T: DeserializeOwned>(body: &Bytes) -> Result<T, serde_json::Error> {
    serde_json::from_slice(body)
}

/// Maps a Kubernetes failure onto the reply clients expect.
///
/// A missing Site is a `404`, anything else is a `500` carrying `message`.
fn site_error(error: &kube::Error, message: &'static str) -> ApiError {
    if is_not_found(error) {
        ApiError::not_found("Site not found")
    } else {
        ApiError::internal(message)
    }
}

/// Whether `error` is Kubernetes reporting that the object does not exist.
fn is_not_found(error: &kube::Error) -> bool {
    matches!(error, kube::Error::Api(status) if status.is_not_found())
}

/// Whether `error` is Kubernetes refusing a create because the name is taken.
fn is_already_exists(error: &kube::Error) -> bool {
    matches!(error, kube::Error::Api(status) if status.is_already_exists())
}

/// Writes `site.status` back through the status subresource.
async fn write_status(sites: &Api<Site>, site: &mut Site) -> Result<(), kube::Error> {
    let resource = crds::api_resource();
    site.types = Some(TypeMeta {
        api_version: resource.api_version.clone(),
        kind: resource.kind.clone(),
    });

    let name = site.metadata.name.clone().unwrap_or_default();
    sites
        .replace_status(&name, &PostParams::default(), &*site)
        .await?;
    Ok(())
}
