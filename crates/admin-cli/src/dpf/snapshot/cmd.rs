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

use carbide_uuid::machine::MachineType;
use eyre::Context;
use rpc::admin_cli::OutputFormat;
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use super::view::render_overview;
use crate::dpf::snapshot::args::SnapshotQuery;
use crate::errors::{CarbideCliError, CarbideCliResult};
use crate::rpc::ApiClient;

pub(super) async fn snapshot(
    query: &SnapshotQuery,
    api_client: &ApiClient,
    format: OutputFormat,
    color: bool,
    output: &mut (dyn tokio::io::AsyncWrite + Unpin),
) -> CarbideCliResult<()> {
    if query.host_machine_id.machine_type() == MachineType::Dpu {
        return Err(CarbideCliError::GenericError(
            "Only host machine id is expected".to_string(),
        ));
    }

    let payload = api_client
        .get_dpf_host_snapshot(query.host_machine_id)
        .await
        .context("fetch DPF incident snapshot")?;
    let snapshot: Value = serde_json::from_str(&payload).context("decode DPF incident snapshot")?;
    let rendered = match format {
        OutputFormat::Json => payload,
        OutputFormat::Yaml => {
            serde_yaml::to_string(&snapshot).context("serialize DPF incident snapshot as YAML")?
        }
        OutputFormat::AsciiTable => render_overview(&snapshot, color),
        OutputFormat::Csv => payload,
    };
    output
        .write_all(format!("{rendered}\n").as_bytes())
        .await
        .context("write DPF incident snapshot")?;
    Ok(())
}

#[cfg(test)]
mod tests;
