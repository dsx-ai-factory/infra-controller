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

use std::path::Path;

use carbide::{Command, Options, postgres_connect_options};
use carbide_secrets::CredentialConfig;
use clap::CommandFactory;
use sqlx::PgPool;
use sqlx::postgres::PgSslMode;

fn main() -> eyre::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        // Our code needs pretty large stacks...
        .thread_stack_size(8 * 1024 * 1024)
        .build()?
        .block_on(async_main())
}

async fn async_main() -> eyre::Result<()> {
    let options = Options::load();
    if options.version {
        println!("{}", carbide_version::version!());
        return Ok(());
    }
    let debug = options.debug;

    let Some(sub_cmd) = options.sub_cmd else {
        return Ok(Options::command().print_long_help()?);
    };

    match sub_cmd {
        Command::Migrate(m) => {
            if let Some(inventory_path) = m.resource_pool_config {
                // Use the provider datastore with SQLx's connection defaults.
                // Core's mounted CA override applies only to Core migrations.
                let datastore = m.resource_pool_datastore.as_deref().ok_or_else(|| {
                    eyre::eyre!("--resource-pool-config requires --resource-pool-datastore")
                })?;
                let options = carbide_api_core::cfg::postgres_connect_options(datastore)?;
                return carbide_api_core::cfg::resource_pool::initialize_postgres(
                    options,
                    &inventory_path,
                )
                .await;
            }
            tracing::info!("Running migrations");
            let datastore = m.datastore.as_deref().ok_or_else(|| {
                eyre::eyre!("core migrations require --datastore or DATABASE_URL")
            })?;
            let mut pg_connection_options = postgres_connect_options(datastore)?;
            let root_cafile_path = Path::new("/var/run/secrets/spiffe.io/ca.crt");
            if root_cafile_path.exists() {
                tracing::info!("using TLS for postgres connection.");
                pg_connection_options = pg_connection_options
                    .ssl_mode(PgSslMode::Require) //TODO: move this to VerifyFull once it actually works
                    .ssl_root_cert(root_cafile_path);
            }

            let pool = PgPool::connect_with(pg_connection_options).await?;
            db::migrations::migrate(&pool).await?;
        }
        Command::Run(run) => {
            // The process owns metrics setup; in-process callers supply their own
            // setup so recording and scrapes use the same provider.
            let metrics = carbide::setup_metrics()?;
            opentelemetry::global::set_meter_provider(metrics.meter_provider.clone());

            // production cancel_token is driven by SIGTERM/SIGINT
            let cancel_token = carbide_utils::shutdown_handler::start()?;
            // Production Kubernetes readiness uses the database-backed `/ready` endpoint.
            // The startup channel is retained for in-process callers; this binary does not consume it.
            let (ready_tx, _ready_rx) = tokio::sync::oneshot::channel();

            carbide::run(
                debug,
                run.config_path,
                run.site_config_path,
                CredentialConfig::default(),
                metrics,
                false,
                cancel_token,
                ready_tx,
            )
            .await?;
        }
    }
    Ok(())
}
