// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Render the same saved request and firmware evidence for request and status commands.

use carbide_uuid::machine::HostMachineId;
use chrono::{DateTime, Utc};
use eyre::{Context, eyre};
use model::nic_firmware::NicFirmwareCardSelector;
use prettytable::{Table, row};
use rpc::admin_cli::OutputFormat;
use rpc::forge::{self, NicFirmwareUpdateState};
use serde::Serialize;

use crate::cfg::runtime::RuntimeContext;
use crate::errors::CarbideCliResult;
use crate::{async_write, async_write_table_as_csv, async_writeln};

/// `UpdateOutput` gives structured output named request states and UTC timestamps
/// while preserving the complete per-card RPC evidence.
#[derive(Serialize)]
struct UpdateOutput {
    machine_id: HostMachineId,
    #[serde(with = "UpdateState")]
    state: NicFirmwareUpdateState,
    initiator: Option<String>,
    requested_at: Option<DateTime<Utc>>,
    started_at: Option<DateTime<Utc>>,
    host_state: String,
    state_reason: Option<forge::ControllerStateReason>,
    diagnostic: Option<String>,
    operation_id: Option<String>,
    phase: Option<String>,
    targets: Vec<forge::NicFirmwareUpdateTarget>,
    verified_cards: Vec<forge::NicFirmwareVerifiedCard>,
}

/// Serialize request state by name so scripts do not depend on protobuf enum numbers.
#[derive(Serialize)]
#[serde(remote = "NicFirmwareUpdateState")]
enum UpdateState {
    Unspecified,
    NoRequest,
    Pending,
    Started,
}

/// `write_status` renders saved progress with separate target and verified-card rows.
/// An empty request is still shown as a host row; historical verification never
/// becomes a completed-request result.
///
/// # Arguments
///
/// * `status` - Core's saved request, current operation and firmware evidence.
/// * `expected_host` - Requested host, checked before displaying the response.
/// * `ctx` - Selected output format and destination.
pub(super) async fn write_status(
    status: forge::NicFirmwareUpdateStatus,
    expected_host: HostMachineId,
    ctx: &mut RuntimeContext,
) -> CarbideCliResult<()> {
    if status.machine_id != Some(expected_host.into()) {
        return Err(
            eyre!("core returned NIC update status for an unexpected host")
                .wrap_err("while attempting to display NIC update status")
                .into(),
        );
    }
    let state = NicFirmwareUpdateState::try_from(status.state)
        .wrap_err("while attempting to decode the NIC update request state")?;
    if state == NicFirmwareUpdateState::Unspecified {
        return Err(
            eyre!("core returned NIC update status without a request state")
                .wrap_err("while attempting to display NIC update status")
                .into(),
        );
    }
    let output = UpdateOutput {
        machine_id: expected_host,
        state,
        initiator: status.initiator,
        requested_at: status
            .requested_at
            .map(DateTime::try_from)
            .transpose()
            .wrap_err("while attempting to decode the NIC update request time")?,
        started_at: status
            .started_at
            .map(DateTime::try_from)
            .transpose()
            .wrap_err("while attempting to decode the NIC maintenance start time")?,
        host_state: status.host_state,
        state_reason: status.state_reason,
        diagnostic: status.diagnostic,
        operation_id: status.operation_id,
        phase: status.phase,
        targets: status.targets,
        verified_cards: status.verified_cards,
    };
    match ctx.config.format {
        OutputFormat::Json => {
            let text = serde_json::to_string_pretty(&output)
                .wrap_err("while attempting to serialize NIC update status as JSON")?;
            async_writeln!(ctx.output_file, "{text}")
                .wrap_err("while attempting to write NIC update status")?;
        }
        OutputFormat::Yaml => {
            let text = serde_yaml::to_string(&output)
                .wrap_err("while attempting to serialize NIC update status as YAML")?;
            async_write!(ctx.output_file, "{text}")
                .wrap_err("while attempting to write NIC update status")?;
        }
        OutputFormat::AsciiTable | OutputFormat::Csv => {
            let mut table = Table::new();
            table.set_titles(row![
                "Machine ID",
                "Request",
                "Kind",
                "Selector",
                "PCI",
                "Profile",
                "Firmware",
                "Status",
                "Details"
            ]);
            let request_state = format!("{:?}", output.state);
            table.add_row(row![
                output.machine_id,
                request_state,
                "Host",
                "",
                "",
                "",
                "",
                output.phase.as_deref().unwrap_or(&output.host_state),
                output
                    .diagnostic
                    .as_deref()
                    .or_else(|| output
                        .state_reason
                        .as_ref()
                        .and_then(|reason| reason.outcome_msg.as_deref()))
                    .unwrap_or("")
            ]);
            for card in &output.targets {
                let selector = selector(card.selector.clone())
                    .wrap_err("while attempting to display a NIC update target")?;
                let execution = card
                    .receipt
                    .as_ref()
                    .map(|receipt| {
                        rpc::protos::mlx_device::FirmwareOperationState::try_from(receipt.state)
                            .map(|state| format!("{state:?}"))
                    })
                    .transpose()
                    .wrap_err("while attempting to decode the NIC execution state")?;
                table.add_row(row![
                    output.machine_id,
                    request_state,
                    "Target",
                    selector,
                    card.pci_name,
                    card.profile_id,
                    card.firmware
                        .as_ref()
                        .map_or("", |firmware| firmware.version.as_str()),
                    execution.as_deref().unwrap_or(""),
                    card.diagnostic
                        .as_deref()
                        .or_else(|| card
                            .receipt
                            .as_ref()
                            .and_then(|receipt| receipt.diagnostic.as_deref()))
                        .unwrap_or("")
                ]);
            }
            for card in &output.verified_cards {
                let selector = selector(card.selector.clone())
                    .wrap_err("while attempting to display a verified NIC")?;
                table.add_row(row![
                    output.machine_id,
                    request_state,
                    "Verified",
                    selector,
                    "",
                    card.profile_id,
                    card.firmware
                        .as_ref()
                        .map_or("", |firmware| firmware.version.as_str()),
                    if card.has_unresolved_write {
                        "Unresolved write"
                    } else {
                        "Verified"
                    },
                    ""
                ]);
            }
            match ctx.config.format {
                OutputFormat::Csv => async_write_table_as_csv!(ctx.output_file, table)
                    .wrap_err("while attempting to write NIC update status as CSV")?,
                _ => async_write!(ctx.output_file, "{table}")
                    .wrap_err("while attempting to write NIC update status")?,
            }
        }
    }
    Ok(())
}

/// Decode a card's required identity rather than displaying a missing selector
/// as an empty cell that an operator could mistake for absent progress.
///
/// # Arguments
///
/// * `selector` - Identity returned for a target or historical verified card.
fn selector(
    selector: Option<forge::NicFirmwareCardSelector>,
) -> eyre::Result<NicFirmwareCardSelector> {
    selector
        .ok_or_else(|| eyre!("core returned a NIC update card without a selector"))?
        .try_into()
        .wrap_err("while attempting to decode a NIC update card selector")
}
