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

mod baseline;

use clap::Parser;
use prettytable::Table;
use rpc::admin_cli::OutputFormat;
use serde::Serialize;

use crate::cfg::dispatch::Dispatch;
use crate::errors::{CarbideCliError, CarbideCliResult};
use crate::{async_write, async_writeln};

async fn write_output<T: Serialize>(
    view: &T,
    table: Table,
    what: &str,
    format: OutputFormat,
    output: &mut Box<dyn tokio::io::AsyncWrite + Unpin>,
) -> CarbideCliResult<()> {
    match format {
        OutputFormat::Json => async_writeln!(output, "{}", serde_json::to_string_pretty(view)?)?,
        OutputFormat::Yaml => async_writeln!(output, "{}", serde_yaml::to_string(view)?)?,
        OutputFormat::AsciiTable => async_write!(output, "{table}")?,
        OutputFormat::Csv => {
            return Err(CarbideCliError::GenericError(format!(
                "CSV is not supported for {what}"
            )));
        }
    }
    Ok(())
}

#[derive(Dispatch, Parser, Debug)]
pub(crate) enum Cmd {
    #[dispatch]
    #[clap(
        subcommand,
        about = "Manage the UEFI settings baseline stored for each hardware class"
    )]
    Baseline(baseline::Cmd),
}
