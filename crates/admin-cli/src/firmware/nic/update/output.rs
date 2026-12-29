// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_uuid::machine::HostMachineId;
use chrono::{DateTime, Utc};
use eyre::{Context, eyre};
use prettytable::{Table, row};
use rpc::admin_cli::OutputFormat;
use rpc::forge::{
    ControllerStateOutcome, NicFirmwareUpdateState, NicFirmwareUpdateStatus, UpdateInitiator,
};
use serde::Serialize;
use tokio::io::AsyncWriteExt;

use crate::cfg::runtime::RuntimeContext;
use crate::errors::CarbideCliResult;
use crate::{async_write, async_writeln};

const FIELD_HEADERS: [&str; 2] = ["Field", "Value"];

#[derive(Serialize)]
struct UpdateStatus {
    machine_id: HostMachineId,
    state: &'static str,
    initiator: Option<&'static str>,
    requested_at: Option<DateTime<Utc>>,
    started_at: Option<DateTime<Utc>>,
    host_state: String,
    state_reason: Option<StateReason>,
    diagnostic: Option<String>,
    operation_id: Option<String>,
    phase: Option<String>,
}

#[derive(Serialize)]
struct StateReason {
    outcome: String,
    message: Option<String>,
}

impl UpdateStatus {
    /// Keep the original field values for CSV. Prettytable cells split them into terminal lines.
    fn into_rows(self) -> [(&'static str, String); 10] {
        let reason = self.state_reason.map(|reason| match reason.message {
            Some(message) => format!("{}: {message}", reason.outcome),
            None => reason.outcome,
        });
        [
            ("Machine ID", self.machine_id.to_string()),
            ("Request", self.state.to_owned()),
            ("Initiator", self.initiator.unwrap_or_default().to_owned()),
            (
                "Requested at",
                self.requested_at
                    .map(|time| time.to_rfc3339())
                    .unwrap_or_default(),
            ),
            (
                "Started at",
                self.started_at
                    .map(|time| time.to_rfc3339())
                    .unwrap_or_default(),
            ),
            ("Host state", self.host_state),
            ("State reason", reason.unwrap_or_default()),
            ("Operation ID", self.operation_id.unwrap_or_default()),
            ("Phase", self.phase.unwrap_or_default()),
            ("Diagnostic", self.diagnostic.unwrap_or_default()),
        ]
    }

    /// Quote field values so a CSV reader recovers embedded commas, quotes, and line breaks.
    fn into_csv(self) -> Result<Vec<u8>, csv::Error> {
        let mut writer = csv::Writer::from_writer(Vec::new());
        writer.write_record(FIELD_HEADERS)?;
        for (field, value) in self.into_rows() {
            writer.write_record([field, value.as_str()])?;
        }
        Ok(writer
            .into_inner()
            .map_err(csv::IntoInnerError::into_error)?)
    }
}

/// Keep a saved diagnostic on one terminal line and show any control characters literally.
fn terminal_text(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_control() {
            text.extend(character.escape_debug());
        } else {
            text.push(character);
        }
    }
    text
}

/// Check the response's host, request state, initiator, and times before writing any output.
/// Only the ASCII table includes operator guidance when the host has no saved request.
pub(super) async fn write_status(
    response: NicFirmwareUpdateStatus,
    host: HostMachineId,
    ctx: &mut RuntimeContext,
) -> CarbideCliResult<()> {
    if response.machine_id != Some(host.into()) {
        return Err(eyre!(
            "core returned NIC update status for an unexpected host (requested {host})"
        )
        .into());
    }
    let state = NicFirmwareUpdateState::try_from(response.state).wrap_err(
        "while attempting to decode an unknown NIC update request state (check CLI and server versions)",
    )?;
    let status = UpdateStatus {
        machine_id: host,
        state: match state {
            NicFirmwareUpdateState::NoRequest => "NoRequest",
            NicFirmwareUpdateState::Pending => "Pending",
            NicFirmwareUpdateState::Started => "Started",
            NicFirmwareUpdateState::Unspecified => {
                return Err(
                    eyre!("core returned NIC update status without a request state").into(),
                );
            }
        },
        initiator: response
            .initiator
            .map(UpdateInitiator::try_from)
            .transpose()
            .wrap_err("while attempting to decode an unknown NIC update initiator (check CLI and server versions)")?
            .map(|initiator| initiator.as_str_name()),
        requested_at: response
            .requested_at
            .map(DateTime::try_from)
            .transpose()
            .wrap_err("while attempting to decode the NIC update request time returned by the server")?,
        started_at: response
            .started_at
            .map(DateTime::try_from)
            .transpose()
            .wrap_err("while attempting to decode the NIC maintenance start time returned by the server")?,
        host_state: response.host_state,
        state_reason: response.state_reason.map(|reason| StateReason {
            outcome: ControllerStateOutcome::try_from(reason.outcome)
                .map(|outcome| outcome.as_str_name().to_owned())
                .unwrap_or_else(|_| reason.outcome.to_string()),
            message: reason.outcome_msg,
        }),
        diagnostic: response.diagnostic,
        operation_id: response.operation_id,
        phase: response.phase,
    };
    match ctx.config.format {
        OutputFormat::Json => {
            let json = serde_json::to_string_pretty(&status)
                .wrap_err("while attempting to render NIC update status as JSON")?;
            async_writeln!(ctx.output_file, "{json}")
        }
        OutputFormat::Yaml => {
            let yaml = serde_yaml::to_string(&status)
                .wrap_err("while attempting to render NIC update status as YAML")?;
            async_write!(ctx.output_file, "{yaml}")
        }
        OutputFormat::Csv => {
            let bytes = status
                .into_csv()
                .wrap_err("while attempting to render NIC update status as CSV")?;
            ctx.output_file
                .write_all(&bytes)
                .await
                .wrap_err("while attempting to write NIC update status")?;
            ctx.output_file.flush().await
        }
        OutputFormat::AsciiTable => {
            let mut table = Table::new();
            table.set_titles(FIELD_HEADERS.into());
            for (field, value) in status.into_rows() {
                table.add_row(row![field, terminal_text(&value)]);
            }
            async_write!(ctx.output_file, "{table}")
        }
    }
    .wrap_err("while attempting to write NIC update status")?;
    if ctx.config.format == OutputFormat::AsciiTable && state == NicFirmwareUpdateState::NoRequest {
        async_writeln!(
            ctx.output_file,
            "No idle request is saved. Installed firmware can still differ from the configured selection.\n\
             Configured selection: nico-admin-cli firmware nic desired {host}\n\
             Machine state: nico-admin-cli machine states {host}"
        )
        .wrap_err("while attempting to write NIC update status")?;
    }
    Ok(())
}
