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
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use ::rpc::Machine;
use ::rpc::admin_cli::OutputFormat;
use carbide_uuid::machine::DpuMachineId;
use health_report::HealthProbeAlert;
use prettytable::{Cell, Row, Table};
use serde::Serialize;
use tracing::warn;

use super::args::Args;
use crate::cfg::cli_options::SortField;
use crate::errors::{CarbideCliError, CarbideCliResult};
use crate::rpc::ApiClient;
use crate::table_utils::{ColumnWidths, wrap_line};
use crate::{async_write_table_as_csv, async_writeln};

const UNKNOWN: &str = "Unknown";
const STATE_LINE_WIDTH: usize = 50;

#[derive(Default, Serialize)]
struct ManagedHostOutputWrapper {
    options: ManagedHostOutputOptions,
    managed_host_output: carbide_rpc_utils::ManagedHostOutput,
}

#[derive(Serialize)]
struct ManagedHostList<'a> {
    managed_hosts: &'a [carbide_rpc_utils::ManagedHostOutput],
}

#[derive(Default, Clone, Copy, Serialize)]
struct ManagedHostOutputOptions {
    show_ips: bool,
    more_details: bool,
    has_maintenance: bool,
    show_quarantine_reason: bool,
    single_host_detail_view: bool,
    wrap_state: bool,
}

macro_rules! concat_host_and_dpu_props {
    ($host:ident, $host_prop:ident, $dpu_prop:ident) => {
        [
            vec![
                $host
                    .$host_prop
                    .as_ref()
                    .map(|s| s.as_str())
                    .unwrap_or(UNKNOWN),
            ],
            $host
                .dpus
                .iter()
                .map(|d| d.$dpu_prop.as_ref().map(|s| s.as_str()).unwrap_or(UNKNOWN))
                .collect(),
        ]
        .concat()
        .join("\n")
    };
}

fn build_row(src: ManagedHostOutputWrapper, headers: &[&str], widths: &ColumnWidths) -> Row {
    let value = src.managed_host_output;
    let machine_ids = concat_host_and_dpu_props!(value, machine_id, machine_id);
    let bmc_ip = concat_host_and_dpu_props!(value, host_bmc_ip, bmc_ip);
    let bmc_mac = concat_host_and_dpu_props!(value, host_bmc_mac, bmc_mac);

    let ips = concat_host_and_dpu_props!(value, host_admin_ip, oob_ip);
    let macs = concat_host_and_dpu_props!(value, host_admin_mac, oob_mac);

    let mut states = vec![value.state];

    let dpu_state = value
        .dpus
        .first()
        .map(|x| x.state.as_deref().unwrap_or_default())
        .unwrap_or_default();

    if states[0] != dpu_state {
        let dpu_states = value
            .dpus
            .iter()
            .enumerate()
            .map(|(i, x)| format!("DPU{}:{}", i, x.state.as_deref().unwrap_or("Unknown State")))
            .collect::<Vec<String>>();

        states.extend(dpu_states);
    }

    let mut state = String::new();
    for (index, observed_state) in states.iter().enumerate() {
        if index != 0 {
            state.push('\n');
        }
        if src.options.wrap_state {
            const INDENT: &str = "  ";
            let (name, details) = observed_state
                .split_once(char::is_whitespace)
                .unwrap_or((observed_state, ""));
            state.push_str(&wrap_line(name, STATE_LINE_WIDTH));
            if !details.is_empty() {
                for line in details.split('\n') {
                    for wrapped in wrap_line(line, STATE_LINE_WIDTH - INDENT.len()).split('\n') {
                        state.push('\n');
                        state.push_str(INDENT);
                        state.push_str(wrapped);
                    }
                }
            }
        } else if let Some((name, details)) = observed_state.split_once(' ') {
            state.push_str(name);
            state.push('\n');
            for (detail_index, detail) in details.split(", ").enumerate() {
                if detail_index != 0 {
                    state.push('\n');
                }
                state.push_str(detail);
            }
        } else {
            state.push_str(observed_state);
        }
    }

    let is_unhealthy =
        !value.health.alerts.is_empty() | value.dpus.iter().any(|x| !x.health.alerts.is_empty());

    let mut row_data = vec![
        String::from(if is_unhealthy { "U" } else { "H" }),
        machine_ids,
        state,
    ];

    if src.options.has_maintenance {
        row_data.extend_from_slice(&[format!(
            "{}\n{}",
            value.maintenance_reference.unwrap_or_default(),
            value.maintenance_start_time.unwrap_or_default()
        )]);
    }

    if src.options.show_ips {
        row_data.extend_from_slice(&[bmc_ip, bmc_mac, ips, macs]);
    }

    if src.options.more_details {
        row_data.extend_from_slice(&[
            value.host_gpu_count.to_string(),
            value.host_ib_ifs_count.to_string(),
            value.host_memory.unwrap_or_else(|| UNKNOWN.to_owned()),
            value.instance_type_id.unwrap_or_default(),
        ]);
    }

    if src.options.show_quarantine_reason {
        row_data.extend_from_slice(&[value
            .quarantine_state
            .and_then(|s| s.reason)
            .unwrap_or_default()]);
    }

    assert_eq!(
        row_data.len(),
        headers.len(),
        "row cells must match headers_for() output"
    );

    Row::new(
        row_data
            .into_iter()
            .zip(headers)
            .map(|(v, header)| Cell::new(&widths.truncate(header, &v)))
            .collect(),
    )
}

fn headers_for(options: &ManagedHostOutputOptions) -> Vec<&'static str> {
    let mut headers = vec!["", "Machine IDs (H/D)", "State"];
    // if any machines in the list are in maintenance mode we add the columns
    if options.has_maintenance {
        headers.extend_from_slice(&["Maintenance reference/since"]);
    }

    if options.show_ips {
        headers.extend_from_slice(&[
            "BMC IP(H/D)",
            "BMC MAC(H/D)",
            "ADMIN/OOB IP",
            "ADMIN/OOB MAC",
        ])
    }

    if options.more_details {
        headers.extend_from_slice(&["GPU #", "IB IFs #", "Host Memory", "Instance Type"]);
    }

    if options.show_quarantine_reason {
        headers.extend_from_slice(&["Quarantine reason"]);
    }

    headers
}

fn convert_managed_hosts_to_nice_output(
    managed_hosts: Vec<carbide_rpc_utils::ManagedHostOutput>,
    options: ManagedHostOutputOptions,
    widths: &ColumnWidths,
) -> (Box<Table>, Vec<String>) {
    let managed_hosts_wrapper = managed_hosts
        .into_iter()
        .map(|x| ManagedHostOutputWrapper {
            options,
            managed_host_output: x,
        })
        .collect::<Vec<ManagedHostOutputWrapper>>();

    let mut table = Table::new();

    // TODO additional discovery work needed for remaining information
    let headers = headers_for(&options);
    table.set_titles(Row::new(
        headers.iter().map(|h| Cell::new(h)).collect::<Vec<Cell>>(),
    ));

    let mut is_dpf_not_used = false;
    for managed_host in managed_hosts_wrapper {
        if let Some(dpf) = &managed_host.managed_host_output.dpf {
            is_dpf_not_used |= !dpf.used_for_ingestion;
        }
        table.add_row(build_row(managed_host, &headers, widths));
    }

    let mut warnings = Vec::new();
    if is_dpf_not_used {
        warnings.push(
            "One or more DPUs are using a provisioning strategy (internal) which is \
deprecated and will be removed in a future release, see https://docs.nvidia.com/infra-controller/documentation/getting-started/installation-options/dpf-setup for how to enable DPF management for DPUs"
                .to_string(),
        );
    }

    (table.into(), warnings)
}

async fn show_managed_hosts(
    managed_host_data: carbide_rpc_utils::ManagedHostMetadata,
    output_file: &mut Box<dyn tokio::io::AsyncWrite + Unpin>,
    output_format: OutputFormat,
    output_options: ManagedHostOutputOptions,
    sort_by: SortField,
    widths: &ColumnWidths,
) -> CarbideCliResult<()> {
    let mut managed_hosts = carbide_rpc_utils::get_managed_host_output(managed_host_data);
    match sort_by {
        SortField::PrimaryId => managed_hosts.sort_by(|m1, m2| m1.machine_id.cmp(&m2.machine_id)),
        SortField::State => managed_hosts.sort_by(|m1, m2| m1.state.cmp(&m2.state)),
    };
    match output_format {
        OutputFormat::Json => {
            if output_options.single_host_detail_view {
                // Print a single object, not an array
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        managed_hosts.first().ok_or(CarbideCliError::Empty)?
                    )?
                )
            } else {
                let wrapped = ManagedHostList {
                    managed_hosts: &managed_hosts,
                };
                println!("{}", serde_json::to_string_pretty(&wrapped)?)
            }
        }
        OutputFormat::Yaml => {
            // Print a single object, not an array
            if output_options.single_host_detail_view {
                println!(
                    "{}",
                    serde_yaml::to_string(managed_hosts.first().ok_or(CarbideCliError::Empty)?)?
                )
            } else {
                let wrapped = ManagedHostList {
                    managed_hosts: &managed_hosts,
                };
                println!("{}", serde_yaml::to_string(&wrapped)?)
            }
        }
        OutputFormat::Csv => {
            let (result, _) = convert_managed_hosts_to_nice_output(
                managed_hosts,
                output_options,
                &ColumnWidths::default(),
            );
            async_write_table_as_csv!(output_file, result)?;
        }
        _ => {
            if output_options.single_host_detail_view {
                show_managed_host_details_view(
                    managed_hosts
                        .into_iter()
                        .next()
                        .ok_or(CarbideCliError::Empty)?,
                )?;
            } else {
                let (result, warnings) =
                    convert_managed_hosts_to_nice_output(managed_hosts, output_options, widths);
                crate::async_writeln!(output_file, "{}", result)?;
                for warning in &warnings {
                    async_writeln!(output_file, "WARNING: {warning}")?;
                }
            }
        }
    }
    Ok(())
}

fn show_managed_host_details_view(m: carbide_rpc_utils::ManagedHostOutput) -> CarbideCliResult<()> {
    let width = 27;
    let mut lines = String::new();

    writeln!(
        &mut lines,
        "Hostname    : {}",
        m.hostname.as_deref().unwrap_or(UNKNOWN)
    )?;

    writeln!(&mut lines, "State       : {}", m.state)?;
    writeln!(&mut lines, "    Time in State : {}", m.time_in_state)?;
    writeln!(
        &mut lines,
        "    State SLA     : {}",
        m.state_sla_duration.unwrap_or_default()
    )?;
    writeln!(
        &mut lines,
        "    In State > SLA: {}",
        m.time_in_state_above_sla
    )?;
    if !m.state_reason.is_empty() {
        writeln!(&mut lines, "    Reason        : {}", m.state_reason)?;
    }

    if let Some(maintenance_reference) = &m.maintenance_reference {
        writeln!(&mut lines, "Host is in maintenance mode")?;
        writeln!(&mut lines, "  Reference  : {maintenance_reference}")?;
        writeln!(
            &mut lines,
            "  Started at : {}",
            m.maintenance_start_time
                .expect("Missing maintenance_start_time - impossible")
        )?;
    }

    writeln!(
        &mut lines,
        "\nHost:\n----------------------------------------"
    )?;

    let mut data = vec![
        ("  ID", m.machine_id),
        ("  Slot Number", m.slot_number.map(|n| n.to_string())),
        ("  Tray Index", m.tray_index.map(|n| n.to_string())),
        ("  Serial Number", m.host_serial_number),
        ("  Rack ID", m.rack_id),
        ("  BIOS Version", m.host_bios_version),
        ("  GPU Count", Some(m.host_gpu_count.to_string())),
        (
            "  IB Interface Count",
            Some(m.host_ib_ifs_count.to_string()),
        ),
        ("  Memory", m.host_memory),
        ("  Admin IP", m.host_admin_ip),
        ("  Admin MAC", m.host_admin_mac),
        ("  Last reboot completed", m.host_last_reboot_time),
        (
            "  Last reboot requested",
            m.host_last_reboot_requested_time_and_mode,
        ),
        (
            "  Associated Instance Type",
            Some(
                m.instance_type_id
                    .unwrap_or_else(|| "Unassociated".to_string()),
            ),
        ),
        (
            "  Quarantined",
            Some(
                m.quarantine_state
                    .map(|q| format!("yes (reason: {})", q.reason.as_deref().unwrap_or("<none>")))
                    .unwrap_or_else(|| "no".to_string()),
            ),
        ),
    ];
    if m.failure_details.is_some() {
        data.push(("  Failure Details", m.failure_details))
    }

    let mut health_details = vec![
        ("  Health", Some("".to_string())),
        (
            "    Probe Alerts",
            Some(format_health_alerts(&m.health.alerts, width)),
        ),
        ("    Health Reports", Some(m.health_sources.join(","))),
    ];
    data.append(&mut health_details);

    let mut bmc_details = vec![
        ("  BMC", Some("".to_string())),
        ("    Version", m.host_bmc_version),
        ("    Firmware Version", m.host_bmc_firmware_version),
        ("    IP", m.host_bmc_ip),
        ("    MAC", m.host_bmc_mac),
    ];
    data.append(&mut bmc_details);

    let mut dpf = vec![
        ("  Dpf", Some("".to_string())),
        ("    Enabled", m.dpf.as_ref().map(|x| x.enabled.to_string())),
        (
            "    Used For Ingestion",
            m.dpf.as_ref().map(|x| x.used_for_ingestion.to_string()),
        ),
    ];
    if let Some(dpf_state) = m.dpf
        && !dpf_state.used_for_ingestion
    {
        dpf.push((
            "    WARN! One or more DPUs are using a provisioning strategy (internal) which is \
deprecated and will be removed in a future release, see https://docs.nvidia.com/infra-controller/documentation/getting-started/installation-options/dpf-setup for how to enable DPF management for DPUs",
            Some("".to_string()),
        ));
    }
    data.append(&mut dpf);

    for (key, value) in data {
        if matches!(&value, Some(x) if x.is_empty()) {
            writeln!(&mut lines, "{key:<width$}")?;
        } else {
            writeln!(
                &mut lines,
                "{:<width$}: {}",
                key,
                value.as_deref().unwrap_or(UNKNOWN)
            )?;
        }
    }

    for (i, dpu) in m.dpus.into_iter().enumerate() {
        writeln!(
            &mut lines,
            "\nDPU{i}:\n----------------------------------------"
        )?;
        let data = vec![
            ("  ID", dpu.machine_id),
            ("  State", dpu.state),
            ("  Primary", Some(dpu.is_primary.to_string())),
            ("  Failure details", dpu.failure_details),
            ("  Last reboot", dpu.last_reboot_time),
            (
                "  Last reboot requested",
                dpu.last_reboot_requested_time_and_mode,
            ),
            ("  Last seen", dpu.last_observation_time),
            ("  Serial Number", dpu.serial_number),
            ("  BIOS Version", dpu.bios_version),
            ("  Admin IP", dpu.oob_ip),
            ("  Admin MAC", dpu.oob_mac),
            ("  BMC", Some("".to_string())),
            ("    Version", dpu.bmc_version),
            ("    Firmware Version", dpu.bmc_firmware_version),
            ("    IP", dpu.bmc_ip),
            ("    MAC", dpu.bmc_mac),
            ("  Health", Some("".to_string())),
            (
                "    Probe Alerts",
                Some(format_health_alerts(&dpu.health.alerts, width)),
            ),
        ];

        for (key, value) in data {
            if matches!(&value, Some(x) if x.is_empty()) {
                writeln!(&mut lines, "{key:<width$}")?;
            } else {
                writeln!(
                    &mut lines,
                    "{:<width$}: {}",
                    key,
                    value.as_deref().unwrap_or(UNKNOWN)
                )?;
            }
        }
    }

    println!("{lines}");

    Ok(())
}

fn format_health_alerts(alerts: &[HealthProbeAlert], width: usize) -> String {
    let mut output = String::new();
    for alert in alerts {
        let mut dup_map: HashMap<&str, i32> = HashMap::default();
        for message in alert.message.split('\n') {
            dup_map
                .entry(message)
                .and_modify(|count| *count += 1)
                .or_insert(1);
        }
        for (message, count) in dup_map {
            if !output.is_empty() {
                write!(output, "\n{:<width$}: ", " ").expect("writing to a String cannot fail");
            }
            if let Some(target) = &alert.target {
                write!(output, "{} [Target: {}]: {}", alert.id, target, message)
                    .expect("writing to a String cannot fail");
            } else {
                write!(output, "{}: {}", alert.id, message)
                    .expect("writing to a String cannot fail");
            }
            if count > 1 {
                write!(output, " (x{count})").expect("writing to a String cannot fail");
            }
        }
    }
    output
}

pub(super) async fn show(
    output_file: &mut Box<dyn tokio::io::AsyncWrite + Unpin>,
    args: Args,
    output_format: OutputFormat,
    api_client: &ApiClient,
    page_size: usize,
    sort_by: SortField,
) -> CarbideCliResult<()> {
    // TODO(chet): Remove this ~March 2024.
    // Use tracing::warn for this so its both a little more
    // noticeable, and a little more annoying/naggy. If people
    // complain, it means its working.
    if args.all && args.machine.is_none() {
        warn!("redundant `--all` with basic `show` is deprecated. just do `mh show`")
    }

    let show_all_machines = args.all || args.machine.is_none();

    let machines: Vec<Machine> = if let Some(machine_id) = args.machine {
        // Get a single managed host: We need to find associated DPU IDs along with the machine ID,
        // so make a few RPC fetches to get everything in the managed host.
        // Start by getting the requested machine
        let requested_machine = api_client.get_machine(machine_id).await?;
        let status = requested_machine.status.as_ref();
        let associated_dpu_machine_ids = status
            .map(|status| status.associated_dpu_machine_ids.as_slice())
            .unwrap_or_default();

        if !associated_dpu_machine_ids.is_empty() {
            // If requested machine is a host, get the DPUs too.
            let dpu_machines = api_client
                .get_machines_by_ids(associated_dpu_machine_ids)
                .await?
                .machines;
            [&[requested_machine], dpu_machines.as_slice()].concat()
        } else if let Some(ref host_id) =
            status.and_then(|status| status.associated_host_machine_id)
        {
            // the requested machine is a DPU, get the host machine...
            if let Some(host_machine) = api_client
                .get_machines_by_ids(&[*host_id])
                .await?
                .machines
                .into_iter()
                .next()
            {
                let dpu_machine_ids = host_machine
                    .status
                    .as_ref()
                    .map(|status| status.associated_dpu_machine_ids.as_slice())
                    .unwrap_or_default();
                // ... plus get all the other attached DPUs of that host machine.
                let dpu_machines = api_client
                    .get_machines_by_ids(dpu_machine_ids)
                    .await?
                    .machines;

                [&[host_machine], dpu_machines.as_slice()].concat()
            } else {
                vec![requested_machine]
            }
        } else {
            // Host has no associated DPUs nor associated host, it must not be completely set up.
            vec![requested_machine]
        }
    } else {
        // Get all machines: DPUs will arrive as part of this request
        api_client
            .get_all_machines(
                rpc::forge::MachineSearchConfig {
                    include_dpus: true,
                    only_maintenance: args.fix,
                    only_quarantine: args.quarantine,
                    include_predicted_host: true,
                    ..Default::default()
                },
                page_size,
            )
            .await?
            .machines
    };

    // Find connected devices for all machines
    let dpu_machine_ids = machines
        .iter()
        .filter_map(|m| m.id.and_then(|id| DpuMachineId::try_from(id).ok()))
        .collect::<Vec<_>>();

    let connected_devices = api_client
        .0
        .find_connected_devices_by_dpu_machine_ids(dpu_machine_ids)
        .await?
        .connected_devices;

    let network_device_ids: HashSet<String> = connected_devices
        .iter()
        .filter_map(|d| d.network_device_id.clone())
        .collect();

    let network_devices = api_client
        .0
        .find_network_devices_by_device_ids(network_device_ids.into_iter().collect::<Vec<_>>())
        .await?
        .network_devices;

    let output_options = ManagedHostOutputOptions {
        show_ips: args.ips,
        more_details: args.more,
        has_maintenance: args.fix,
        show_quarantine_reason: args.quarantine,
        single_host_detail_view: !show_all_machines,
        wrap_state: args.machine.is_none()
            && output_format == OutputFormat::AsciiTable
            && args.width.max_width.is_empty(),
    };
    let widths = args.width.widths();
    if let Some(message) = widths.describe_unmatched_columns(&headers_for(&output_options)) {
        warn!("{message}");
    }

    show_managed_hosts(
        carbide_rpc_utils::ManagedHostMetadata {
            machines,
            connected_devices,
            network_devices,
            exploration_reports: vec![], //Todo - add exploration reports
        },
        output_file,
        output_format,
        output_options,
        sort_by,
        &widths,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table_utils::MaxWidthSpec;

    #[test]
    fn state_cells_preserve_empty_lines_and_detail_separators() {
        carbide_test_support::value_scenarios!(run = |(host_state, dpu_states): (&str, &[&str])| {
            let options = ManagedHostOutputOptions::default();
            let host = carbide_rpc_utils::ManagedHostOutput {
                state: host_state.to_string(),
                dpus: dpu_states.iter().map(|state| {
                    carbide_rpc_utils::managed_host_display::ManagedHostAttachedDpu {
                        state: Some((*state).to_string()),
                        ..Default::default()
                    }
                }).collect(),
                ..Default::default()
            };
            let row = build_row(
                ManagedHostOutputWrapper { options, managed_host_output: host },
                &headers_for(&options),
                &ColumnWidths::default(),
            );
            row.get_cell(2).expect("state cell").get_content()
        };
            "an empty host state still separates the DPU state" {
                ("", &["Ready"][..]) => "\nDPU0:Ready".to_string(),
            }
            "Unicode and existing empty detail lines are preserved" {
                ("é alpha, , beta\nnext", &[][..]) => "é\nalpha\n\nbeta\nnext".to_string(),
            }
        );
    }

    #[test]
    fn health_alerts_keep_per_alert_counts_targets_and_indentation() {
        let targeted = HealthProbeAlert {
            id: health_report::HealthProbeId::heartbeat_timeout(),
            target: Some("fan 1".to_string()),
            in_alert_since: None,
            message: "fan stopped\nfan stopped".to_string(),
            tenant_message: None,
            classifications: Vec::new(),
        };
        let untargeted = HealthProbeAlert {
            target: None,
            message: "fan stopped".to_string(),
            ..targeted.clone()
        };
        carbide_test_support::check_values(
            [
                carbide_test_support::Check {
                    scenario: "empty alerts",
                    input: Vec::new(),
                    expect: "".to_string(),
                },
                carbide_test_support::Check {
                    scenario: "duplicate lines stay within their alert",
                    input: vec![targeted, untargeted],
                    expect: concat!(
                        "HeartbeatTimeout [Target: fan 1]: fan stopped (x2)",
                        "\n    : HeartbeatTimeout: fan stopped"
                    )
                    .to_string(),
                },
            ],
            |alerts| format_health_alerts(&alerts, 4),
        );
    }

    #[test]
    fn max_width_narrower_than_header_floors_at_header_length() {
        let host = carbide_rpc_utils::ManagedHostOutput {
            state: "a very long error message".to_string(),
            ..Default::default()
        };
        // "State" is 5 characters; requesting width 1 must not truncate
        // values below what's already needed to fit the header, since the
        // column can't render narrower than its header anyway. Turning on
        // `show_quarantine_reason` adds a column that's genuinely empty for
        // a default host, giving an empty-cell case alongside the
        // populated, truncated "State" cell.
        let options = ManagedHostOutputOptions {
            show_quarantine_reason: true,
            ..Default::default()
        };
        let widths = ColumnWidths::new(&[MaxWidthSpec::Column("State".to_string(), 1)]);

        let (table, _warnings) = convert_managed_hosts_to_nice_output(vec![host], options, &widths);

        assert!(
            table.to_string().contains("State"),
            "header should render in full"
        );

        let headers = headers_for(&options);
        let row = table.get_row(0).expect("one data row");
        let state_idx = headers.iter().position(|h| *h == "State").unwrap();
        let quarantine_idx = headers
            .iter()
            .position(|h| *h == "Quarantine reason")
            .unwrap();

        assert_eq!(
            row.get_cell(state_idx).unwrap().get_content(),
            "a\nve...",
            "populated value should truncate to the header's length (5), not the requested width (1)"
        );
        assert_eq!(
            row.get_cell(quarantine_idx).unwrap().get_content(),
            "",
            "a column with no data should render as an empty cell"
        );
    }
}
