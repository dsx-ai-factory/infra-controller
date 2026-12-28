/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::fmt;
use std::path::Path;

use carbide_uuid::device::DeviceId;
use carbide_uuid::firmware_baseline::FirmwareBaselineId;
use carbide_uuid::rack::{RackId, RackProfileId};
use eyre::{Context, eyre};
use prettytable::{Table, row};
use rpc::admin_cli::OutputFormat;
use rpc::forge::firmware_baseline_scope::Scope;
use rpc::forge::{self, SetFirmwareBaselineResponse};
use serde::{Serialize, Serializer};

use crate::cfg::runtime::RuntimeContext;
use crate::errors::CarbideCliResult;
use crate::{async_write, async_write_table_as_csv, async_writeln};

pub(super) fn format_scope(scope: &Scope) -> String {
    ScopeOutput::from(scope.clone()).to_string()
}

pub(super) async fn write_mutation_result(
    response: SetFirmwareBaselineResponse,
    manifest_file: &Path,
    scope_description: &str,
    ctx: &mut RuntimeContext,
) -> CarbideCliResult<()> {
    let result = write_response(response, ctx).await;
    Ok(result.wrap_err_with(|| {
        format!(
            "while attempting to display the firmware baseline result from {} for {scope_description}: core accepted the change; confirm the intended assignment before retrying",
            manifest_file.display()
        )
    })?)
}

#[derive(Serialize)]
struct SetBaselineOutput {
    baseline_id: String,
    assignments: Vec<AssignmentResultOutput>,
    overriding_assignments: Vec<OverridingAssignmentOutput>,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct AssignmentResultOutput {
    device_type: String,
    change: ChangeOutput,
    baseline_id: String,
    previous_baseline_id: Option<String>,
}

enum ChangeOutput {
    Set,
    Replaced,
    Unchanged,
    Kept,
    Unspecified,
    /// A value from a newer Core that this CLI does not know.
    Unknown(i32),
}

#[derive(Serialize)]
struct OverridingAssignmentOutput {
    scope: ScopeOutput,
    device_type: String,
    baseline_id: String,
}

#[derive(Serialize)]
struct VendorModelOutput {
    vendor: String,
    model: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ScopeOutput {
    RackProfile { rack_profile_id: RackProfileId },
    Rack { rack_id: RackId },
    Device { device_id: DeviceId },
    VendorModel { vendor_model: VendorModelOutput },
}

impl fmt::Display for ScopeOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RackProfile { rack_profile_id } => write!(f, "rack-profile {rack_profile_id}"),
            Self::Rack { rack_id } => write!(f, "rack {rack_id}"),
            Self::Device { device_id } => write!(f, "device {device_id}"),
            Self::VendorModel { vendor_model } => {
                write!(
                    f,
                    "vendor-model {} / {}",
                    vendor_model.vendor, vendor_model.model
                )
            }
        }
    }
}

fn require_baseline_id(id: Option<FirmwareBaselineId>, label: &str) -> eyre::Result<String> {
    id.map(|id| id.to_string())
        .ok_or_else(|| eyre!("core returned no {label}"))
}

fn decode_device_type(raw: i32) -> String {
    match forge::RackCapabilityType::try_from(raw) {
        Ok(forge::RackCapabilityType::Compute) => "Compute".to_string(),
        Ok(forge::RackCapabilityType::Switch) => "Switch".to_string(),
        Ok(forge::RackCapabilityType::PowerShelf) => "PowerShelf".to_string(),
        Ok(forge::RackCapabilityType::Unspecified) => "unspecified".to_string(),
        Err(_) => format!("unknown ({raw})"),
    }
}

impl From<i32> for ChangeOutput {
    fn from(raw: i32) -> Self {
        match forge::FirmwareBaselineAssignmentChange::try_from(raw) {
            Ok(forge::FirmwareBaselineAssignmentChange::Set) => Self::Set,
            Ok(forge::FirmwareBaselineAssignmentChange::Replaced) => Self::Replaced,
            Ok(forge::FirmwareBaselineAssignmentChange::Unchanged) => Self::Unchanged,
            Ok(forge::FirmwareBaselineAssignmentChange::Kept) => Self::Kept,
            Ok(forge::FirmwareBaselineAssignmentChange::Unspecified) => Self::Unspecified,
            Err(_) => Self::Unknown(raw),
        }
    }
}

impl fmt::Display for ChangeOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Set => f.write_str("Set"),
            Self::Replaced => f.write_str("Replaced"),
            Self::Unchanged => f.write_str("Unchanged"),
            Self::Kept => f.write_str("Kept"),
            Self::Unspecified => f.write_str("unspecified"),
            Self::Unknown(raw) => write!(f, "unknown ({raw})"),
        }
    }
}

impl Serialize for ChangeOutput {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl From<Scope> for ScopeOutput {
    fn from(scope: Scope) -> Self {
        match scope {
            Scope::RackProfileId(rack_profile_id) => Self::RackProfile { rack_profile_id },
            Scope::RackId(rack_id) => Self::Rack { rack_id },
            Scope::DeviceId(device_id) => Self::Device { device_id },
            Scope::VendorModel(vm) => Self::VendorModel {
                vendor_model: VendorModelOutput {
                    vendor: vm.vendor,
                    model: vm.model,
                },
            },
        }
    }
}

impl TryFrom<forge::FirmwareBaselineAssignmentResult> for AssignmentResultOutput {
    type Error = eyre::Report;

    fn try_from(result: forge::FirmwareBaselineAssignmentResult) -> Result<Self, Self::Error> {
        Ok(Self {
            device_type: decode_device_type(result.device_type),
            change: ChangeOutput::from(result.change),
            baseline_id: require_baseline_id(result.baseline_id, "assignment baseline ID")?,
            previous_baseline_id: result.previous_baseline_id.map(|id| id.to_string()),
        })
    }
}

impl TryFrom<forge::FirmwareBaselineAssignment> for OverridingAssignmentOutput {
    type Error = eyre::Report;

    fn try_from(assignment: forge::FirmwareBaselineAssignment) -> Result<Self, Self::Error> {
        let scope = assignment
            .scope
            .and_then(|scope| scope.scope)
            .ok_or_else(|| eyre!("core returned an overriding assignment without a scope"))?;
        Ok(Self {
            scope: ScopeOutput::from(scope),
            device_type: decode_device_type(assignment.device_type),
            baseline_id: require_baseline_id(
                assignment.baseline_id,
                "overriding assignment baseline ID",
            )?,
        })
    }
}

impl TryFrom<SetFirmwareBaselineResponse> for SetBaselineOutput {
    type Error = eyre::Report;

    fn try_from(response: SetFirmwareBaselineResponse) -> Result<Self, Self::Error> {
        let baseline_id = require_baseline_id(response.baseline_id, "firmware baseline ID")?;
        let assignments = response
            .assignments
            .into_iter()
            .map(AssignmentResultOutput::try_from)
            .collect::<eyre::Result<Vec<_>>>()?;
        let overriding_assignments = response
            .overriding_assignments
            .into_iter()
            .map(OverridingAssignmentOutput::try_from)
            .collect::<eyre::Result<Vec<_>>>()?;
        Ok(Self {
            baseline_id,
            assignments,
            overriding_assignments,
            warnings: response.warnings,
        })
    }
}

impl SetBaselineOutput {
    fn assignments_table(&self) -> Table {
        let mut table = Table::new();
        table.set_titles(row![
            "Device Type",
            "Change",
            "Baseline",
            "Previous Baseline"
        ]);
        for assignment in &self.assignments {
            table.add_row(row![
                assignment.device_type,
                assignment.change,
                assignment.baseline_id,
                assignment.previous_baseline_id.as_deref().unwrap_or("")
            ]);
        }
        table
    }

    fn overriding_table(&self) -> Table {
        let mut table = Table::new();
        table.set_titles(row!["Scope", "Device Type", "Baseline"]);
        for overriding in &self.overriding_assignments {
            table.add_row(row![
                overriding.scope,
                overriding.device_type,
                overriding.baseline_id
            ]);
        }
        table
    }

    fn csv_table(&self) -> Table {
        let mut table = Table::new();
        table.set_titles(row![
            "Section",
            "Scope",
            "Device Type",
            "Change",
            "Baseline",
            "Previous Baseline",
            "Stored Baseline",
            "Warnings"
        ]);
        let warnings = self.warnings.join("\n");
        for assignment in &self.assignments {
            table.add_row(row![
                "Assignment",
                "",
                assignment.device_type,
                assignment.change,
                assignment.baseline_id,
                assignment.previous_baseline_id.as_deref().unwrap_or(""),
                self.baseline_id,
                warnings
            ]);
        }
        for overriding in &self.overriding_assignments {
            table.add_row(row![
                "Overriding Assignment",
                overriding.scope,
                overriding.device_type,
                "",
                overriding.baseline_id,
                "",
                self.baseline_id,
                warnings
            ]);
        }
        table
    }
}

async fn write_response(
    response: SetFirmwareBaselineResponse,
    ctx: &mut RuntimeContext,
) -> CarbideCliResult<()> {
    let output = SetBaselineOutput::try_from(response)
        .wrap_err("while attempting to decode the firmware baseline response")?;
    match ctx.config.format {
        OutputFormat::Json => {
            let json = serde_json::to_string_pretty(&output)
                .wrap_err("while attempting to serialize firmware baseline result as JSON")?;
            async_writeln!(ctx.output_file, "{json}")
                .wrap_err("while attempting to write firmware baseline result")?;
        }
        OutputFormat::Yaml => {
            let yaml = serde_yaml::to_string(&output)
                .wrap_err("while attempting to serialize firmware baseline result as YAML")?;
            async_write!(ctx.output_file, "{yaml}")
                .wrap_err("while attempting to write firmware baseline result")?;
        }
        OutputFormat::AsciiTable => {
            async_writeln!(ctx.output_file, "Baseline: {}", output.baseline_id)
                .wrap_err("while attempting to write the firmware baseline ID")?;
            let assignments_table = output.assignments_table();
            async_write!(ctx.output_file, "{assignments_table}")
                .wrap_err("while attempting to write firmware baseline assignments")?;
            if !output.overriding_assignments.is_empty() {
                async_writeln!(ctx.output_file, "\nOverriding assignments:")
                    .wrap_err("while attempting to write overriding assignments heading")?;
                let overriding_table = output.overriding_table();
                async_write!(ctx.output_file, "{overriding_table}")
                    .wrap_err("while attempting to write overriding assignments")?;
            }
            if !output.warnings.is_empty() {
                async_writeln!(ctx.output_file)
                    .wrap_err("while attempting to write firmware baseline warnings")?;
                for warning in &output.warnings {
                    async_writeln!(ctx.output_file, "Warning: {warning}")
                        .wrap_err("while attempting to write a firmware baseline warning")?;
                }
            }
        }
        OutputFormat::Csv => {
            async_write_table_as_csv!(ctx.output_file, output.csv_table())
                .wrap_err("while attempting to write firmware baseline result as CSV")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use carbide_uuid::firmware_baseline::FirmwareBaselineId;
    use rpc::admin_cli::OutputFormat;
    use rpc::carbide_api_client::CarbideApiClient;
    use rpc::carbide_tls_client::{ApiConfig, CarbideClientConfig};
    use rpc::forge::{
        FirmwareBaselineAssignmentChange, FirmwareBaselineAssignmentResult, RackCapabilityType,
        SetFirmwareBaselineResponse,
    };

    use super::write_mutation_result;
    use crate::cfg::cli_options::SortField;
    use crate::cfg::runtime::{RuntimeConfig, RuntimeContext};
    use crate::errors::CarbideCliError;
    use crate::rpc::ApiClient;

    #[tokio::test]
    async fn accepted_mutation_preserves_output_failure_and_idempotency_guidance() {
        let response = SetFirmwareBaselineResponse {
            baseline_id: Some(FirmwareBaselineId::new("GB200", "25.06")),
            assignments: vec![FirmwareBaselineAssignmentResult {
                device_type: RackCapabilityType::Compute as i32,
                change: FirmwareBaselineAssignmentChange::Set as i32,
                baseline_id: Some(FirmwareBaselineId::new("GB200", "25.06")),
                previous_baseline_id: None,
            }],
            overriding_assignments: Vec::new(),
            warnings: Vec::new(),
        };
        // Closing the reader makes the first output write fail with `BrokenPipe`.
        let (writer, reader) = tokio::io::duplex(64);
        drop(reader);
        let mut ctx = RuntimeContext {
            color_output: false,
            api_client: ApiClient(CarbideApiClient::new(
                &ApiConfig::new("http://127.0.0.1:1", &CarbideClientConfig::default()),
                carbide_instrument::Instrumentation::noop(),
            )),
            config: RuntimeConfig {
                format: OutputFormat::Json,
                request_timeout: None,
                page_size: 25,
                extended: false,
                cloud_unsafe_op: None,
                sort_by: SortField::PrimaryId,
            },
            output_file: Box::new(writer),
        };

        let error = write_mutation_result(
            response,
            Path::new("./firmware-sot.json"),
            "rack-profile NVL72",
            &mut ctx,
        )
        .await
        .expect_err("closed output must fail");
        let CarbideCliError::EyreReport(report) = error else {
            panic!("expected an EyreReport");
        };
        let message = report.to_string();
        for expected in [
            "while attempting to display the firmware baseline result",
            "./firmware-sot.json",
            "rack-profile NVL72",
            "core accepted the change",
            "confirm the intended assignment before retrying",
        ] {
            assert!(message.contains(expected), "{message}");
        }
        let io_error = report
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
            .expect("I/O source remains in the error chain");
        assert_eq!(io_error.kind(), std::io::ErrorKind::BrokenPipe);
    }
}
