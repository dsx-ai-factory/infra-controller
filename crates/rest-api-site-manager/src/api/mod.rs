// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Site Manager's HTTP surface: the route table and the shape of a reply.
//!
//! The paths and methods below are the service's contract with the REST API,
//! Workflow and Site Agent.

pub(crate) mod error;
pub(crate) mod handler;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::routing::{get, post};

use crate::api::handler::site::Sites;
use crate::api::handler::sitecreds::SiteCreds;
use crate::api::handler::system::System;
use crate::authz::{self, Authorizer};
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
        .route("/healthz", get(handler::system::healthz))
        .route("/version", get(handler::system::version))
        .route("/metrics", get(handler::system::metrics))
        .with_state(system)
        .route_layer(from_fn(server::deadline))
        .route_layer(from_fn_with_state(request_metrics.clone(), metrics::record));

    let mut site_routes = Router::new()
        .route("/v1/site", post(handler::site::create))
        .route(
            "/v1/site/{uuid}",
            get(handler::site::get).delete(handler::site::delete),
        )
        .route("/v1/site/roll/{uuid}", post(handler::site::roll))
        .route("/v1/site/register/{uuid}", post(handler::site::register))
        .with_state(sites);
    // Innermost of the layers below, so a caller this turns away is still
    // logged and counted like any other answered request.
    if let Some(authorizer) = authorizer {
        site_routes = site_routes.route_layer(from_fn_with_state(authorizer, authz::authorize));
    }

    // A Site bootstrapping itself has only its OTP, so this route stays open
    // to callers without a client certificate.
    let creds_routes = Router::new()
        .route("/v1/sitecreds", post(handler::sitecreds::create))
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
