/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
#![cfg_attr(not(test), deny(dead_code_pub_in_binary))]

use carbide_health::{Config, HealthError};
use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Collectors parse responses on one runtime thread and the exporters free
/// them on another. glibc malloc keeps what each thread's arena has freed, so
/// the process held several times its live data; mimalloc returns it to the
/// system.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> Result<(), HealthError> {
    let env_filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();

    // Counts events from startup; `run_service` registers the metric with the
    // framework registry its /metrics response exposes.
    let log_events = carbide_instrument::LogEventsMetric::new("nico-hardware-health");
    tracing_subscriber::registry()
        .with(log_events.layer())
        .with(
            logfmt::layer().with_event_fields([logfmt::EventField::with_default(
                "component",
                "nico-hardware-health",
            )]),
        )
        .with(env_filter)
        .init();

    // Config validation emits warnings, so logging must already be initialized.
    let config_path = std::env::args().nth(1).map(std::path::PathBuf::from);
    let config = Config::load(config_path.as_deref()).map_err(HealthError::GenericError)?;

    tracing::info!(
        version = carbide_version::v!(build_version),
        config = ?config,
        "Started carbide-hw-health"
    );

    // SIGTERM and SIGINT cancel this token.
    let cancel_token = carbide_utils::shutdown_handler::start().map_err(|e| {
        HealthError::GenericError(format!(
            "failed to install the shutdown signal handler: {e}"
        ))
    })?;

    carbide_health::run_service(config, cancel_token).await?;

    tracing::info!(
        version = carbide_version::v!(build_version),
        "Stopped carbide-hw-health"
    );

    Ok(())
}
