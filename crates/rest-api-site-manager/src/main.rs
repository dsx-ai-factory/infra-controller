// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(dead_code_pub_in_binary))]

//! Site Manager owns the `Site` resources in its namespace and the one-time
//! passcodes Sites bootstrap with.
//!
//! The REST API and Workflow create, read, roll and register Sites through it;
//! a Site Agent exchanges its passcode for client credentials exactly once, at
//! `/v1/sitecreds`, which is the only route reachable without a client
//! certificate.

mod api;
mod authz;
mod certmanager;
mod cli;
mod crds;
mod manager;
mod middleware;
mod server;
mod types;

use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer as _};

use crate::cli::Cli;

/// Name this service reports to the trace collector
const SERVICE_NAME: &str = "nico-rest-site-manager";

/// Value of the `component` field on every log line.
const COMPONENT: &str = "nico-rest-site-manager";

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let cli = Cli::parse();
    if cli.version {
        // The bare version goes to stdout by design: it is a machine-readable
        // value, not a log line.
        println!("{}", carbide_version::version!());
        return Ok(());
    }

    let tracing = setup_tracing()?;
    tracing::info!(version = %carbide_version::version!(), "starting Site Manager");

    // Feature unification turns on both of rustls's providers: ring through
    // tonic's tls-ring, aws-lc-rs through reqwest and kube. rustls then
    // refuses to pick from crate features, and its implicit builders panic.
    // The TLS this service builds itself names the provider at each call site,
    // as the rest of the repo does; installing it here settles the one every
    // dependency reaches for, rather than leaving it to whichever gets there
    // first.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| eyre::eyre!("a rustls crypto provider was already installed"))?;

    cli.warn_about_overrides();

    let result = manager::run(cli, shutdown_signals()).await;

    // Flush completed spans after the connection drain finishes or times out.
    tracing.shutdown().await;

    if let Err(error) = &result {
        tracing::error!(
            error = format!("{error:#}"),
            "Site Manager stopped with an error"
        );
    }
    result
}

/// A token the first `SIGINT` or `SIGTERM` cancels, which starts a graceful
/// shutdown. A second signal ends the process at once, so an operator who has
/// waited long enough is not made to wait again.
fn shutdown_signals() -> CancellationToken {
    let cancel = CancellationToken::new();
    let triggered = cancel.clone();

    tokio::spawn(async move {
        let (mut interrupt, mut terminate) = match (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) {
            (Ok(interrupt), Ok(terminate)) => (interrupt, terminate),
            _ => {
                // Without handlers the default disposition applies, which ends
                // the process without draining. Say so rather than appearing
                // to have installed them.
                tracing::warn!("failed to register the shutdown signal handlers");
                return;
            }
        };

        tokio::select! {
            _ = interrupt.recv() => tracing::info!(signal = "SIGINT", "received a shutdown signal, shutting down"),
            _ = terminate.recv() => tracing::info!(signal = "SIGTERM", "received a shutdown signal, shutting down"),
        }
        triggered.cancel();

        tokio::select! {
            _ = interrupt.recv() => tracing::info!(signal = "SIGINT", "received a second shutdown signal, exiting immediately"),
            _ = terminate.recv() => tracing::info!(signal = "SIGTERM", "received a second shutdown signal, exiting immediately"),
        }
        std::process::exit(1);
    });

    cancel
}

/// Installs the tracing subscriber: logfmt logs and OTLP span export.
///
/// Log levels default to `INFO` and follow `RUST_LOG`. `--debug` does not
/// change them; see the flag. The returned value is shut down by `main` to
/// send the last spans.
///
/// `carbide_log_events_total` is not installed: it exports through an OTel
/// meter, and this service's only metrics endpoint is the `prometheus`
/// registry it has always served on its own port.
fn setup_tracing() -> eyre::Result<carbide_instrument::otlp_tracing::Tracing> {
    // The filter sits on the log layer, so RUST_LOG does not limit span export.
    let log_filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();

    let (span_layer, tracing) = carbide_instrument::otlp_tracing::setup(
        carbide_instrument::otlp_tracing::Config::new(SERVICE_NAME),
    );

    tracing_subscriber::registry()
        .with(
            logfmt::layer()
                .with_trace_context()
                .with_event_fields([logfmt::EventField::with_default("component", COMPONENT)])
                .with_filter(log_filter),
        )
        // Layers run inner-to-outer for all life cycle events,
        // so installing OTel after logfmt lets span completions read `trace_id`
        // before OTel removes its span context.
        .with(span_layer)
        .try_init()?;

    tracing.report();
    Ok(tracing)
}
