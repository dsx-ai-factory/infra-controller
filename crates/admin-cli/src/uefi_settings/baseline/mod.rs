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

mod args;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::Path;

pub(crate) use args::Cmd;
use args::{Create, Delete, Fixed, Get, List, Settings, Update};
use eyre::WrapErr;
use model::uefi_settings::{UefiSettingsDocument, validate_baseline_hardware_class};
use prettytable::{Table, row};
use rpc::admin_cli::OutputFormat;
use rpc::forge::{
    CreateUefiSettingsBaselineRequest, DeleteUefiSettingsBaselineRequest,
    GetUefiSettingsBaselineRequest, GetUefiSettingsFixedSettingsRequest, UefiSettingPatternKind,
    UefiSettingsBaseline, UefiSettingsFixedSettings, UpdateUefiSettingsBaselineRequest,
};
use rpc::model::uefi_settings::{json_value, proto_value};
use serde::Serialize;
use serde_json::Value;
use tonic::Status;

use super::write_output;
use crate::cfg::run::Run;
use crate::cfg::runtime::RuntimeContext;
use crate::errors::{CarbideCliError, CarbideCliResult};
use crate::rpc::ApiClient;

const WHAT: &str = "UEFI settings baselines";

trait BaselineClient {
    async fn list(&self) -> Result<Vec<UefiSettingsBaseline>, Status>;
    async fn get(
        &self,
        request: GetUefiSettingsBaselineRequest,
    ) -> Result<UefiSettingsBaseline, Status>;
    async fn fixed(
        &self,
        request: GetUefiSettingsFixedSettingsRequest,
    ) -> Result<UefiSettingsFixedSettings, Status>;
    async fn create(
        &self,
        request: CreateUefiSettingsBaselineRequest,
    ) -> Result<UefiSettingsBaseline, Status>;
    async fn update(
        &self,
        request: UpdateUefiSettingsBaselineRequest,
    ) -> Result<UefiSettingsBaseline, Status>;
    async fn delete(&self, request: DeleteUefiSettingsBaselineRequest) -> Result<(), Status>;
}

impl BaselineClient for ApiClient {
    async fn list(&self) -> Result<Vec<UefiSettingsBaseline>, Status> {
        Ok(self.0.list_uefi_settings_baselines().await?.baselines)
    }

    async fn get(
        &self,
        request: GetUefiSettingsBaselineRequest,
    ) -> Result<UefiSettingsBaseline, Status> {
        self.0.get_uefi_settings_baseline(request).await
    }

    async fn fixed(
        &self,
        request: GetUefiSettingsFixedSettingsRequest,
    ) -> Result<UefiSettingsFixedSettings, Status> {
        self.0.get_uefi_settings_fixed_settings(request).await
    }

    async fn create(
        &self,
        request: CreateUefiSettingsBaselineRequest,
    ) -> Result<UefiSettingsBaseline, Status> {
        self.0.create_uefi_settings_baseline(request).await
    }

    async fn update(
        &self,
        request: UpdateUefiSettingsBaselineRequest,
    ) -> Result<UefiSettingsBaseline, Status> {
        self.0.update_uefi_settings_baseline(request).await
    }

    async fn delete(&self, request: DeleteUefiSettingsBaselineRequest) -> Result<(), Status> {
        self.0.delete_uefi_settings_baseline(request).await?;
        Ok(())
    }
}

impl Run for List {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        self.execute(&ctx.api_client, ctx.config.format, &mut ctx.output_file)
            .await
    }
}

impl Run for Get {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        self.execute(&ctx.api_client, ctx.config.format, &mut ctx.output_file)
            .await
    }
}

impl Run for Fixed {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        self.execute(&ctx.api_client, ctx.config.format, &mut ctx.output_file)
            .await
    }
}

impl Run for Create {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        self.execute(&ctx.api_client, ctx.config.format, &mut ctx.output_file)
            .await
    }
}

impl Run for Update {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        self.execute(&ctx.api_client, ctx.config.format, &mut ctx.output_file)
            .await
    }
}

impl Run for Delete {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        self.execute(&ctx.api_client).await
    }
}

impl List {
    async fn execute(
        self,
        client: &impl BaselineClient,
        format: OutputFormat,
        output: &mut Box<dyn tokio::io::AsyncWrite + Unpin>,
    ) -> CarbideCliResult<()> {
        let baselines = client.list().await?;
        write_baselines(baselines, format, output).await
    }
}

impl Get {
    async fn execute(
        self,
        client: &impl BaselineClient,
        format: OutputFormat,
        output: &mut Box<dyn tokio::io::AsyncWrite + Unpin>,
    ) -> CarbideCliResult<()> {
        let baseline = client
            .get(GetUefiSettingsBaselineRequest {
                hardware_class: self.hardware_class,
            })
            .await?;
        write_baseline(baseline, format, output).await
    }
}

impl Fixed {
    async fn execute(
        self,
        client: &impl BaselineClient,
        format: OutputFormat,
        output: &mut Box<dyn tokio::io::AsyncWrite + Unpin>,
    ) -> CarbideCliResult<()> {
        let fixed = client
            .fixed(GetUefiSettingsFixedSettingsRequest {
                hardware_class: self.hardware_class,
            })
            .await?;
        let view = FixedSettingsView::from(fixed);
        let mut table = Table::new();
        table.set_titles(row!["MATCH", "SETTING"]);
        for setting in &view.settings {
            table.add_row(row![setting.kind, setting.value]);
        }
        write_output(&view, table, "fixed UEFI settings", format, output).await
    }
}

impl Create {
    async fn execute(
        self,
        client: &impl BaselineClient,
        format: OutputFormat,
        output: &mut Box<dyn tokio::io::AsyncWrite + Unpin>,
    ) -> CarbideCliResult<()> {
        validate_baseline_hardware_class(&self.hardware_class)
            .map_err(|error| CarbideCliError::GenericError(error.to_string()))?;
        let settings = self.settings.document()?;

        let baseline = client
            .create(CreateUefiSettingsBaselineRequest {
                hardware_class: self.hardware_class,
                settings: settings
                    .attributes
                    .iter()
                    .map(|(name, value)| (name.clone(), proto_value(value)))
                    .collect(),
            })
            .await?;
        write_baseline(baseline, format, output).await
    }
}

impl Update {
    async fn execute(
        self,
        client: &impl BaselineClient,
        format: OutputFormat,
        output: &mut Box<dyn tokio::io::AsyncWrite + Unpin>,
    ) -> CarbideCliResult<()> {
        let settings = self.settings.document()?;

        let baseline = client
            .update(UpdateUefiSettingsBaselineRequest {
                hardware_class: self.hardware_class,
                settings: settings
                    .attributes
                    .iter()
                    .map(|(name, value)| (name.clone(), proto_value(value)))
                    .collect(),
                if_version_match: self.if_version_match,
            })
            .await?;
        write_baseline(baseline, format, output).await
    }
}

impl Delete {
    async fn execute(self, client: &impl BaselineClient) -> CarbideCliResult<()> {
        let hardware_class = self.hardware_class.clone();
        client
            .delete(DeleteUefiSettingsBaselineRequest {
                hardware_class: self.hardware_class,
                if_version_match: self.if_version_match,
            })
            .await?;

        eprintln!("Removed the UEFI settings baseline for hardware class {hardware_class}");
        Ok(())
    }
}

impl Settings {
    fn document(self) -> CarbideCliResult<UefiSettingsDocument> {
        let attributes = match self.file {
            Some(path) => read_settings_file(&path)?,
            None => {
                let mut attributes = BTreeMap::new();
                for setting in self.set {
                    if attributes
                        .insert(setting.name.clone(), setting.value)
                        .is_some()
                    {
                        return Err(CarbideCliError::GenericError(format!(
                            "setting {} is given more than once",
                            setting.name
                        )));
                    }
                }
                attributes
            }
        };
        let document = UefiSettingsDocument { attributes };
        document
            .validate()
            .map_err(|error| CarbideCliError::GenericError(error.to_string()))?;
        Ok(document)
    }
}

fn read_settings_file(path: &Path) -> eyre::Result<BTreeMap<String, Value>> {
    let json = std::fs::read_to_string(path).wrap_err_with(|| {
        format!(
            "while attempting to read UEFI settings from {}",
            path.display()
        )
    })?;
    serde_json::from_str(&json).wrap_err_with(|| {
        format!(
            "while attempting to parse {} as one JSON object of setting name to value",
            path.display()
        )
    })
}

#[derive(Serialize)]
struct BaselineView {
    hardware_class: String,
    settings: BTreeMap<String, Value>,
    version: String,
    updated_at: Option<String>,
    updated_by: String,
}

impl TryFrom<UefiSettingsBaseline> for BaselineView {
    type Error = CarbideCliError;

    fn try_from(baseline: UefiSettingsBaseline) -> Result<Self, Self::Error> {
        let settings = baseline
            .settings
            .into_iter()
            .map(|(name, value)| json_value(&name, value).map(|value| (name, value)))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            hardware_class: baseline.hardware_class,
            settings,
            version: baseline.version,
            updated_at: baseline.updated_at.map(|at| at.to_string()),
            updated_by: baseline.updated_by,
        })
    }
}

#[derive(Serialize)]
struct FixedSettingView {
    kind: &'static str,
    value: String,
}

#[derive(Serialize)]
struct FixedSettingsView {
    hardware_class: String,
    settings: Vec<FixedSettingView>,
}

impl From<UefiSettingsFixedSettings> for FixedSettingsView {
    fn from(fixed: UefiSettingsFixedSettings) -> Self {
        let settings = fixed
            .settings
            .into_iter()
            .map(|setting| FixedSettingView {
                kind: match setting.kind() {
                    UefiSettingPatternKind::Exact => "exact",
                    UefiSettingPatternKind::Prefix => "prefix",
                    UefiSettingPatternKind::Contains => "contains",
                    UefiSettingPatternKind::Unspecified => "unspecified",
                },
                value: setting.value,
            })
            .collect();
        Self {
            hardware_class: fixed.hardware_class,
            settings,
        }
    }
}

fn baseline_table(baselines: &[BaselineView]) -> Table {
    let mut table = Table::new();
    table.set_titles(row!["HARDWARE CLASS", "SETTINGS", "VERSION", "UPDATED BY"]);
    for baseline in baselines {
        let settings: Vec<String> = baseline
            .settings
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        table.add_row(row![
            baseline.hardware_class,
            settings.join("\n"),
            baseline.version,
            baseline.updated_by,
        ]);
    }
    table
}

async fn write_baseline(
    baseline: UefiSettingsBaseline,
    format: OutputFormat,
    output: &mut Box<dyn tokio::io::AsyncWrite + Unpin>,
) -> CarbideCliResult<()> {
    let view = BaselineView::try_from(baseline)?;
    let table = baseline_table(std::slice::from_ref(&view));
    write_output(&view, table, WHAT, format, output).await
}

async fn write_baselines(
    baselines: Vec<UefiSettingsBaseline>,
    format: OutputFormat,
    output: &mut Box<dyn tokio::io::AsyncWrite + Unpin>,
) -> CarbideCliResult<()> {
    let views = baselines
        .into_iter()
        .map(BaselineView::try_from)
        .collect::<CarbideCliResult<Vec<_>>>()?;
    let table = baseline_table(&views);
    write_output(&views, table, WHAT, format, output).await
}
