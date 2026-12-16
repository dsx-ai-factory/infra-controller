// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::borrow::Cow;

use color_eyre::owo_colors::OwoColorize;
use prettytable::{Cell, Row, Table};
use serde_json::{Value, json};

const TEXT_WIDTH: usize = 108;

#[derive(Clone, Copy)]
enum Tone {
    Heading,
    Ready,
    Warning,
    Error,
    Plain,
}

struct Report {
    output: String,
    color: bool,
}

impl Report {
    fn paint(&self, text: &str, tone: Tone) -> String {
        if !self.color {
            return text.to_owned();
        }
        match tone {
            Tone::Heading => text.bold().cyan().to_string(),
            Tone::Ready => text.green().to_string(),
            Tone::Warning => text.yellow().to_string(),
            Tone::Error => text.red().to_string(),
            Tone::Plain => text.to_owned(),
        }
    }

    fn text(&mut self, indent: usize, text: &str, tone: Tone) {
        if text.trim().is_empty() {
            return;
        }
        for line in wrap(text, TEXT_WIDTH - indent).split('\n') {
            self.output.push_str(&" ".repeat(indent));
            self.output.push_str(&self.paint(line, tone));
            self.output.push('\n');
        }
    }

    fn heading(&mut self, title: &str) {
        self.output.push('\n');
        self.text(0, &format!("== {title} =="), Tone::Heading);
    }

    fn table(&mut self, headers: &[&str], widths: &[usize], rows: Vec<Vec<String>>) {
        let rows = rows
            .into_iter()
            .filter(|row| row.iter().any(|value| !value.trim().is_empty()))
            .collect::<Vec<_>>();
        if rows.is_empty() {
            return;
        }
        let columns = (0..headers.len())
            .filter(|index| rows.iter().any(|row| !row[*index].trim().is_empty()))
            .collect::<Vec<_>>();
        let mut table = Table::new();
        table.set_format(*prettytable::format::consts::FORMAT_NO_LINESEP_WITH_TITLE);
        table.set_titles(Row::new(
            columns
                .iter()
                .map(|index| Cell::new(headers[*index]))
                .collect(),
        ));
        for row in rows {
            table.add_row(Row::new(
                columns
                    .iter()
                    .map(|index| Cell::new(&wrap(&row[*index], widths[*index])))
                    .collect(),
            ));
        }
        // Color status cells only after layout so escape sequences cannot affect column widths.
        let status_column = columns.iter().position(|index| headers[*index] == "Status");
        for line in table.to_string().split_inclusive('\n') {
            let bounds = status_column.and_then(|column| {
                let mut separators = line.match_indices('|').map(|(index, _)| index);
                Some((separators.nth(column)? + 1, separators.next()?))
            });
            if let Some((start, end)) = bounds
                && matches!(line[start..end].trim(), "True" | "False" | "Unknown")
            {
                self.output.push_str(&line[..start]);
                self.output.push_str(
                    &self.paint(&line[start..end], condition_tone(line[start..end].trim())),
                );
                self.output.push_str(&line[end..]);
            } else {
                self.output.push_str(line);
            }
        }
    }

    fn facts(&mut self, facts: Vec<(String, Value)>) {
        let mut rows = Vec::new();
        for (key, value) in facts {
            flatten(&key, &value, &mut rows);
        }
        self.table(&["Field", "Value"], &[32, 66], rows);
    }

    fn conditions(&mut self, title: &str, value: &Value) {
        match value.as_array() {
            None => self.text(0, &format!("{title}: not reported"), Tone::Warning),
            Some(conditions) if conditions.is_empty() => {
                self.text(0, &format!("{title}: none"), Tone::Plain)
            }
            Some(conditions) => {
                self.heading(title);
                self.table(
                    &["Type", "Status", "Reason"],
                    &[34, 8, 50],
                    conditions
                        .iter()
                        .map(|condition| {
                            ["type", "status", "reason"]
                                .iter()
                                .map(|key| scalar(&condition[key]))
                                .collect()
                        })
                        .collect(),
                );
                for condition in conditions {
                    if let Some(message) = condition["message"]
                        .as_str()
                        .filter(|message| !message.trim().is_empty())
                    {
                        self.text(
                            2,
                            &format!(
                                "{} [{}]:",
                                scalar(&condition["type"]),
                                scalar(&condition["status"])
                            ),
                            condition_tone(&scalar(&condition["status"])),
                        );
                        self.text(4, message, Tone::Plain);
                    }
                }
            }
        }
    }

    fn nested_conditions(&mut self, title: &str, value: &Value) {
        if let Some(object) = value.as_object() {
            for (key, value) in object {
                let path = format!("{title}.{key}");
                if key == "conditions" {
                    self.conditions(&path, value);
                } else {
                    self.nested_conditions(&path, value);
                }
            }
        }
    }

    fn related(&mut self, title: &str, value: Option<&Value>, spec: &[&str], status: &[&str]) {
        match value {
            None => self.text(
                0,
                &format!("{title}: not reported by this server"),
                Tone::Warning,
            ),
            Some(value) if value.is_null() => {
                self.text(0, &format!("{title}: Not found"), Tone::Warning)
            }
            Some(value) => {
                self.heading(title);
                let mut facts = fields(&value["metadata"], "metadata.", &["name"]);
                facts.extend(fields(&value["spec"], "spec.", spec));
                facts.extend(fields(&value["status"], "status.", status));
                self.facts(facts);
                self.conditions("Conditions", &value["status"]["conditions"]);
            }
        }
    }
}

fn condition_tone(status: &str) -> Tone {
    match status {
        "True" => Tone::Ready,
        "False" => Tone::Error,
        _ => Tone::Warning,
    }
}

fn scalar(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(value) => value.clone(),
        _ => value.to_string(),
    }
}

fn wrap(value: &str, width: usize) -> String {
    value
        .split('\n')
        .map(|line| crate::table_utils::wrap_line(line, width))
        .collect::<Vec<_>>()
        .join("\n")
}

fn flatten(key: &str, value: &Value, rows: &mut Vec<Vec<String>>) {
    match value {
        Value::Null => {}
        Value::String(value) if value.trim().is_empty() => {}
        Value::Object(object) => {
            for (name, value) in object {
                if name != "conditions" {
                    flatten(&format!("{key}.{name}"), value, rows);
                }
            }
        }
        Value::Array(values) if values.is_empty() => {
            rows.push(vec![key.to_owned(), "none".to_owned()])
        }
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                flatten(&format!("{key}[{index}]"), value, rows);
            }
        }
        _ => rows.push(vec![key.to_owned(), scalar(value)]),
    }
}

fn has_content(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(value) => !value.trim().is_empty(),
        Value::Array(values) => values.iter().any(has_content),
        Value::Object(values) => values.values().any(has_content),
        Value::Bool(_) | Value::Number(_) => true,
    }
}

fn fields(value: &Value, prefix: &str, names: &[&str]) -> Vec<(String, Value)> {
    names
        .iter()
        .map(|name| (format!("{prefix}{name}"), value[name].clone()))
        .collect()
}

/// Older Core servers expose the original flat summaries, without the related-resource overview.
/// Adapt only reported fields; unavailable relationships must not be presented as missing CRs.
fn overview(snapshot: &Value) -> Cow<'_, Value> {
    if snapshot.get("overview").is_some() {
        return Cow::Borrowed(snapshot);
    }
    let node = &snapshot["dpu_node"];
    let node = if node.is_null() {
        Value::Null
    } else {
        json!({
            "metadata": {"name": node["name"], "labels": node["labels"], "annotations": node["annotations"]},
            "spec": {"dpus": node["dpu_device_refs"]},
        })
    };
    let dpus = snapshot["dpus"].as_array().into_iter().flatten().map(|dpu| {
        let device = dpu["spec_dpu_device_name"].as_str().and_then(|name| {
            snapshot["dpu_devices"].as_array()?.iter().find(|device| device["name"].as_str() == Some(name))
        });
        let device = device.map(|device| json!({
            "metadata": {"name": device["name"], "labels": device["labels"]},
            "spec": {"bmcIp": device["bmc_ip"], "bmcPort": device["bmc_port"], "serialNumber": device["serial_number"]},
        }));
        let mut view = json!({
            "dpu": {"metadata": {"name": dpu["name"], "labels": dpu["labels"]},
                "spec": {"bfb": dpu["spec_bfb"], "dpuFlavor": dpu["spec_dpu_flavor"], "dpuDeviceName": dpu["spec_dpu_device_name"], "dpuNodeName": dpu["spec_dpu_node_name"]},
                "status": {"phase": dpu["status_phase"], "conditions": dpu["status_conditions"], "operationalConditions": dpu["status_operational_conditions"], "agentStatus": dpu["status_agent_status"]}},
        });
        if let Some(device) = device { view["dpu_device"] = device; }
        if node["metadata"]["name"].as_str().is_some_and(|name| dpu["spec_dpu_node_name"].as_str() == Some(name)) {
            view["dpu_node"] = node.clone();
        }
        view
    }).collect::<Vec<_>>();
    let mut normalized = snapshot.clone();
    normalized["overview"] = json!(dpus);
    Cow::Owned(normalized)
}

pub(super) fn render_overview(snapshot: &Value, color: bool) -> String {
    let legacy = snapshot.get("overview").is_none();
    let snapshot = overview(snapshot);
    let mut report = Report {
        output: String::new(),
        color,
    };
    report.heading("DPF incident snapshot");
    if let Some(namespace) = snapshot["namespace"]
        .as_str()
        .filter(|namespace| !namespace.trim().is_empty())
    {
        report.text(0, &format!("DPF namespace: {namespace}"), Tone::Plain);
    }
    if legacy {
        report.text(0, "WARNING: This server returned a legacy snapshot. Related deployment and software details are not reported.", Tone::Warning);
    }
    for name in snapshot["missing_dpus"].as_array().into_iter().flatten() {
        report.text(
            0,
            &format!("DPU {}: Not found", scalar(name)),
            Tone::Warning,
        );
    }
    if snapshot["dpu_node"].is_null() {
        report.text(0, "DPUNode: Not found", Tone::Warning);
    }
    if snapshot["overview"].as_array().is_some_and(Vec::is_empty) {
        report.text(0, "DPUs: none", Tone::Plain);
    }
    for view in snapshot["overview"].as_array().into_iter().flatten() {
        let dpu = &view["dpu"];
        let status = &dpu["status"];
        report.heading("DPU incident overview");
        if let Some(phase) = status["phase"]
            .as_str()
            .filter(|phase| !phase.trim().is_empty())
        {
            let tone = match phase {
                "Ready" => Tone::Ready,
                "Error" | "Failed" => Tone::Error,
                _ => Tone::Warning,
            };
            report.text(0, &format!("Phase: {phase}"), tone);
        }
        let mut identity = vec![
            (
                "Machine ID".to_owned(),
                view["dpu_device"]["metadata"]["labels"]["carbide.nvidia.com/dpu-machine-id"]
                    .clone(),
            ),
            ("DPU CR name".to_owned(), dpu["metadata"]["name"].clone()),
            ("Phase".to_owned(), status["phase"].clone()),
        ];
        identity.extend(fields(
            &dpu["spec"],
            "spec.",
            &[
                "dpuDeviceName",
                "dpuNodeName",
                "dpuFlavor",
                "bfb",
                "blueFieldSoftware",
                "bmcIP",
            ],
        ));
        identity.extend(fields(
            status,
            "status.",
            &["observedGeneration", "agentLastStartupTime", "identityMode"],
        ));
        report.facts(identity);
        if !has_content(&status["outdated"]) {
            report.text(
                0,
                "WARNING: Outdated status: not reported (currentness unknown)",
                Tone::Warning,
            );
        } else {
            report.heading("Outdated status");
            report.text(
                0,
                "WARNING: DPU reports outdated configuration",
                Tone::Warning,
            );
            report.facts(fields(&status["outdated"], "", &["reason", "timeStamp"]));
            if let Some(message) = status["outdated"]["message"].as_str() {
                report.text(2, message, Tone::Plain);
            }
        }
        if has_content(&status["dpuReconfig"]) {
            report.heading("DPU reconfiguration (status.dpuReconfig)");
            report.facts(fields(
                &status["dpuReconfig"],
                "",
                &["inProgress", "round", "completedRound"],
            ));
        }
        report.conditions("Lifecycle conditions", &status["conditions"]);
        report.conditions("Operational conditions", &status["operationalConditions"]);
        let agent = &status["agentStatus"];
        let agent_fields = fields(
            agent,
            "",
            &[
                "lastStartupTime",
                "kubeletVersion",
                "initialBootID",
                "rebootMethod",
                "rebootSequenceCount",
            ],
        );
        if agent_fields.iter().any(|(_, value)| has_content(value)) {
            report.heading("Agent status");
            report.facts(agent_fields);
        }
        for name in ["hostOSInit", "preInstall"] {
            if has_content(&agent[name]) {
                report.heading(name);
                report.facts(vec![(name.to_owned(), agent[name].clone())]);
                report.nested_conditions(name, &agent[name]);
            }
        }
        report.conditions("Agent conditions", &agent["conditions"]);
        let pending = &agent["lastObservedPendingNvconfig"];
        if has_content(pending) {
            report.heading("Last observed pending NVCONFIG");
            if let Some(boot) = pending["bootID"]
                .as_str()
                .filter(|boot| !boot.trim().is_empty())
            {
                report.text(0, &format!("Boot ID: {boot}"), Tone::Plain);
            }
            for device in pending["devices"].as_array().into_iter().flatten() {
                if let Some(name) = device["device"]
                    .as_str()
                    .filter(|name| !name.trim().is_empty())
                {
                    report.text(0, &format!("Device: {name}"), Tone::Heading);
                }
                report.table(
                    &["Parameter", "Default", "Current", "next_boot"],
                    &[40, 12, 12, 12],
                    device["entries"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|entry| {
                            ["name", "default", "current", "next_boot"]
                                .iter()
                                .map(|key| scalar(&entry[key]))
                                .collect()
                        })
                        .collect(),
                );
            }
        }
        report.related(
            "DPUDevice",
            view.get("dpu_device"),
            &["bmcIp", "bmcPort", "serialNumber"],
            &["bmcIp", "bmcPort"],
        );
        report.related("DPUNode", view.get("dpu_node"), &["dpus"], &["kubeNodeRef"]);
        let node = &view["dpu_node"];
        report.facts(vec![(
            "Host BMC IP".to_owned(),
            node["metadata"]["labels"]["carbide.nvidia.com/host-bmc-ip"].clone(),
        )]);
        if let Some(annotations) = node["metadata"]["annotations"]
            .as_object()
            .filter(|annotations| annotations.values().any(has_content))
        {
            report.heading("DPUNode annotations");
            report.facts(
                annotations
                    .iter()
                    .collect::<std::collections::BTreeMap<_, _>>()
                    .into_iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            );
        }
        report.related(
            "DPUDeployment (desired configuration)",
            view.get("deployment"),
            &["dpus"],
            &["phase"],
        );
        report.related("BFB", view.get("bfb"), &["url"], &["phase"]);
        report.related(
            "BlueFieldSoftware",
            view.get("bluefield_software"),
            &["osIso"],
            &["phase"],
        );
        report.related("DPUFlavor", view.get("flavor"), &["dpuType"], &["phase"]);
        match view["services"].as_array() {
            None => report.text(0, "DPUServices: not reported", Tone::Warning),
            Some(services) => {
                report.heading(&format!("DPUServices ({})", services.len()));
                if services.is_empty() {
                    report.text(2, "none", Tone::Plain);
                }
                report.table(
                    &["DPUService name"],
                    &[98],
                    services
                        .iter()
                        .map(|service| vec![scalar(service)])
                        .collect(),
                );
            }
        }
    }
    report.output
}
