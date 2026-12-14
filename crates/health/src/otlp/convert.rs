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

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::time::SystemTime;

use opentelemetry::logs::AnyValue;
use opentelemetry::{Key, KeyValue};
use opentelemetry_proto::transform::common::tonic::Attributes;
use serde::Serialize;

use super::collector_logs::ExportLogsServiceRequest;
use super::collector_metrics::ExportMetricsServiceRequest;
use super::common::{AnyValue as OtlpAnyValue, KeyValue as OtlpKeyValue, any_value};
use super::logs::{LogRecord as OtlpLogRecord, ResourceLogs, ScopeLogs, SeverityNumber};
use super::metrics::{
    AggregationTemporality, DataPointFlags, Gauge as OtlpGauge, Metric as OtlpMetric,
    NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum as OtlpSum, metric, number_data_point,
};
use super::resource::Resource;
use crate::endpoint::SwitchEndpointRole;
use crate::sink::{
    CollectorEvent, EventContext, HealthReport, HealthReportAlert, HealthReportSuccess,
    LogSeverity, MetricSample, MetricSemantics, PrometheusSink, ResourceStatusHealth,
    ResourceStatusInfo, ResourceStatusReport,
};

/// Maximum active conditions serialized across one resource-status OTLP record.
const MAX_SERIALIZED_RESOURCE_CONDITIONS: usize = 64;
/// Upper bound for the body even when the target accepts larger requests.
const MAX_SERIALIZED_RESOURCE_STATUS_BODY_BYTES: usize = 1024 * 1024;
/// Reserved from a target's request limit for the OTLP envelope and resource attributes.
const RESOURCE_STATUS_OTLP_ENVELOPE_RESERVE_BYTES: usize = 64 * 1024;
/// JSON wrapper size reserved with the largest decimal `usize` dropped count.
const RESOURCE_STATUS_BODY_FIXED_OVERHEAD: usize =
    r#"{"resources":[],"resourcesDropped":18446744073709551615}"#.len();
const RESOURCE_STATUS_SCHEMA_VERSION: &str = "v2";
const RESOURCE_STATUS_SCHEMA_VERSION_KEY: &str = "redfish.resource_status.schema_version";
const RESOURCE_TYPE_KEY: &str = "redfish.resource.type";
const RESOURCE_COUNT_KEY: &str = "redfish.resource.count";
const RESOURCE_STATUS_AGGREGATE_HEALTH_KEY: &str = "redfish.resource_status.aggregate_health";

/// Maximum alerts serialized into the `health_report.alerts` attribute.
///
/// A fully degraded endpoint reports an alert per failing sensor, and an export
/// that exceeds the collector's receive limit fails as `ResourceExhausted`,
/// which the drain retries before dropping the whole batch. Truncating here
/// keeps one degraded endpoint from taking unrelated records down with it.
const MAX_SERIALIZED_ALERTS: usize = 64;

const HEALTH_REPORT_SCHEMA_VERSION: &str = "v1";
const HEALTH_REPORT_SCHEMA_VERSION_KEY: &str = "health_report.schema_version";
const HEALTH_REPORT_SOURCE_KEY: &str = "health_report.source";
const HEALTH_REPORT_TARGET_KEY: &str = "health_report.target";
const HEALTH_REPORT_OBSERVED_AT_KEY: &str = "health_report.observed_at";
const HEALTH_REPORT_SUCCESS_COUNT_KEY: &str = "health_report.success_count";
const HEALTH_REPORT_ALERT_COUNT_KEY: &str = "health_report.alert_count";
const HEALTH_REPORT_SUCCESSES_KEY: &str = "health_report.successes";
const HEALTH_REPORT_SUCCESS_PROBE_ID_KEY: &str = "probe_id";
const HEALTH_REPORT_SUCCESS_TARGET_KEY: &str = "target";
const HEALTH_REPORT_POWERSUPPLY_ID_KEY: &str = "powersupply_id";
const HEALTH_REPORT_PHYSICAL_CONTEXT_KEY: &str = "physical_context";

fn severity_number(severity: LogSeverity) -> i32 {
    match severity {
        LogSeverity::Unspecified => SeverityNumber::Unspecified as i32,
        LogSeverity::Trace => SeverityNumber::Trace as i32,
        LogSeverity::Debug => SeverityNumber::Debug as i32,
        LogSeverity::Info => SeverityNumber::Info as i32,
        LogSeverity::Warn => SeverityNumber::Warn as i32,
        LogSeverity::Error => SeverityNumber::Error as i32,
        LogSeverity::Fatal => SeverityNumber::Fatal as i32,
    }
}

fn resource_group_key(context: &EventContext) -> String {
    format!("{}|{}", context.endpoint_key, context.collector_type)
}

/// Lowers [`KeyValue`] attributes onto the wire.
///
/// [`Attributes`] is opentelemetry-proto's newtype over the OTLP attribute list;
/// it owns the [`KeyValue`] conversion, so this only unwraps it.
fn otlp_attributes(attributes: impl IntoIterator<Item = KeyValue>) -> Vec<OtlpKeyValue> {
    Attributes::from(attributes).0
}

fn resource_attributes(context: &EventContext) -> Vec<KeyValue> {
    let mut attrs = Vec::new();
    match context.switch_endpoint_role() {
        Some(SwitchEndpointRole::Host) => {
            attrs.push(KeyValue::new(
                "switch_endpoint",
                context.endpoint_key.clone(),
            ));
            attrs.push(KeyValue::new("switch_ip", context.addr.ip.to_string()));
        }
        _ => {
            attrs.push(KeyValue::new("bmc_endpoint", context.endpoint_key.clone()));
            attrs.push(KeyValue::new("bmc_ip", context.addr.ip.to_string()));
        }
    }
    attrs.push(KeyValue::new("collector_type", context.collector_type));
    if let Some(machine_id) = context.machine_id() {
        attrs.push(KeyValue::new("machine_id", machine_id.to_string()));
    }
    if let Some(system_uuid) = context.system_uuid() {
        attrs.push(KeyValue::new("system_uuid", system_uuid.to_string()));
    }
    if let Some(machine_serial) = context.machine_serial() {
        attrs.push(KeyValue::new("machine_serial", machine_serial.to_string()));
    }
    if let Some(driver_version) = context.driver_version() {
        attrs.push(KeyValue::new("driver_version", driver_version.to_string()));
    }
    if let Some(component_type) = context.component_type() {
        attrs.push(KeyValue::new("component_type", component_type.to_string()));
    }
    if let Some(power_shelf_id) = context.power_shelf_id() {
        attrs.push(KeyValue::new("power_shelf_id", power_shelf_id.to_string()));
    }
    if context.component_type() == Some("power_shelf")
        && let Some(serial) = context.serial_number()
    {
        attrs.push(KeyValue::new(
            "power_shelf_serial_number",
            serial.to_string(),
        ));
    }
    if let Some(switch_id) = context.switch_id() {
        attrs.push(KeyValue::new("switch_id", switch_id.to_string()));
    }
    if let Some(serial) = context.switch_serial() {
        attrs.push(KeyValue::new("switch_serial_number", serial.to_string()));
    }
    if let Some(role) = context.switch_endpoint_role() {
        let endpoint_role = match role {
            SwitchEndpointRole::Bmc => "bmc",
            SwitchEndpointRole::Host => "host",
        };
        attrs.push(KeyValue::new("switch_endpoint_role", endpoint_role));
    }
    if let Some(is_primary) = context.switch_is_primary() {
        attrs.push(KeyValue::new("switch_is_primary", is_primary));
    }
    if let Some(rack_id) = context.rack_id() {
        attrs.push(KeyValue::new("rack_id", rack_id.to_string()));
    }
    if let Some(slot) = context.slot_number() {
        attrs.push(KeyValue::new("machine_slot_number", i64::from(slot)));
    }
    if let Some(tray) = context.tray_index() {
        attrs.push(KeyValue::new("machine_tray_index", i64::from(tray)));
    }
    if let Some(domain) = context.nvlink_domain_uuid() {
        attrs.push(KeyValue::new("nvlink_domain_uuid", domain.to_string()));
    }
    if let Some(slot) = context.switch_slot_number() {
        attrs.push(KeyValue::new("switch_slot_number", i64::from(slot)));
    }
    if let Some(tray) = context.switch_tray_index() {
        attrs.push(KeyValue::new("switch_tray_index", i64::from(tray)));
    }
    attrs.extend(
        context
            .labels()
            .iter()
            .map(|(name, value)| KeyValue::new(name.to_owned(), value.clone())),
    );
    attrs
}

fn convert_log(log: &crate::sink::LogRecord, observed_nanos: u64) -> OtlpLogRecord {
    let attributes = log
        .attributes
        .iter()
        .map(|(k, v)| KeyValue::new(k.to_string(), v.clone()));

    OtlpLogRecord {
        time_unix_nano: observed_nanos,
        observed_time_unix_nano: observed_nanos,
        severity_number: severity_number(log.severity),
        severity_text: log.severity.as_str().to_string(),
        body: Some(AnyValue::from(log.body.clone()).into()),
        attributes: otlp_attributes(attributes),
        ..Default::default()
    }
}

/// One passing probe, as a nested kvlist under `health_report.successes`.
fn health_report_success_value(success: &HealthReportSuccess) -> AnyValue {
    let mut entries = HashMap::from([(
        Key::from_static_str(HEALTH_REPORT_SUCCESS_PROBE_ID_KEY),
        AnyValue::from(success.probe_id.as_str()),
    )]);
    if let Some(target) = &success.target {
        entries.insert(
            Key::from_static_str(HEALTH_REPORT_SUCCESS_TARGET_KEY),
            AnyValue::from(target.clone()),
        );
    }
    if let Some(attribution) = &success.attribution {
        for (key, value) in [
            (
                HEALTH_REPORT_POWERSUPPLY_ID_KEY,
                &attribution.powersupply_id,
            ),
            (
                HEALTH_REPORT_PHYSICAL_CONTEXT_KEY,
                &attribution.physical_context,
            ),
        ] {
            if let Some(value) = value {
                entries.insert(Key::from_static_str(key), AnyValue::from(value.clone()));
            }
        }
    }

    AnyValue::Map(Box::new(entries))
}

/// The versioned `health_report.*` attribute contract.
///
/// Scalar routing fields let a consumer filter without parsing the summary body;
/// `health_report.successes` carries the passing probes as nested kvlists.
fn health_report_attributes(report: &HealthReport) -> Vec<(&'static str, AnyValue)> {
    let successes = report
        .successes
        .iter()
        .map(health_report_success_value)
        .collect();

    let mut attributes = vec![
        ("event.type", AnyValue::from("health_report")),
        (
            HEALTH_REPORT_SCHEMA_VERSION_KEY,
            AnyValue::from(HEALTH_REPORT_SCHEMA_VERSION),
        ),
        (
            HEALTH_REPORT_SOURCE_KEY,
            AnyValue::from(report.source.as_str()),
        ),
        (
            HEALTH_REPORT_SUCCESS_COUNT_KEY,
            AnyValue::from(i64::try_from(report.successes.len()).unwrap_or(i64::MAX)),
        ),
        (
            HEALTH_REPORT_ALERT_COUNT_KEY,
            AnyValue::from(i64::try_from(report.alerts.len()).unwrap_or(i64::MAX)),
        ),
        (
            HEALTH_REPORT_SUCCESSES_KEY,
            AnyValue::ListAny(Box::new(successes)),
        ),
    ];
    if let Some(target) = report.target {
        attributes.push((HEALTH_REPORT_TARGET_KEY, AnyValue::from(target.as_str())));
    }
    if let Some(observed_at) = &report.observed_at {
        attributes.push((
            HEALTH_REPORT_OBSERVED_AT_KEY,
            AnyValue::from(observed_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)),
        ));
    }

    attributes
}

/// When the report was observed, falling back to the export time for reports
/// without an observation time or dated before the Unix epoch.
fn health_report_event_time(report: &HealthReport, fallback_nanos: u64) -> u64 {
    report
        .observed_at
        .as_ref()
        .and_then(chrono::DateTime::timestamp_nanos_opt)
        .and_then(|nanos| u64::try_from(nanos).ok())
        .unwrap_or(fallback_nanos)
}

/// Alert detail as it appears inside the `health_report.alerts` JSON array.
///
/// Probe and classification identities use the wire names the health API
/// already accepts, so `Probe::GpuInventory` reports as `SkuValidation`.
#[derive(Serialize)]
struct AlertDetail<'a> {
    probe_id: &'static str,

    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<&'a str>,

    message: &'a str,
    classifications: Vec<&'static str>,

    #[serde(skip_serializing_if = "Option::is_none")]
    powersupply_id: Option<&'a str>,

    #[serde(skip_serializing_if = "Option::is_none")]
    physical_context: Option<&'a str>,
}

/// Serializes alert detail, truncating to [`MAX_SERIALIZED_ALERTS`].
///
/// Returns no attributes when serialization fails so a malformed report costs
/// only the detail, not the record.
fn alert_detail_attributes(alerts: &[HealthReportAlert]) -> Vec<(&'static str, AnyValue)> {
    let details: Vec<AlertDetail<'_>> = alerts
        .iter()
        .take(MAX_SERIALIZED_ALERTS)
        .map(|alert| AlertDetail {
            probe_id: alert.probe_id.as_str(),
            target: alert.target.as_deref(),
            message: &alert.message,
            classifications: alert
                .classifications
                .iter()
                .map(|classification| classification.as_str())
                .collect(),
            powersupply_id: alert
                .attribution
                .as_ref()
                .and_then(|attribution| attribution.powersupply_id.as_deref()),
            physical_context: alert
                .attribution
                .as_ref()
                .and_then(|attribution| attribution.physical_context.as_deref()),
        })
        .collect();

    let json = match serde_json::to_string(&details) {
        Ok(json) => json,
        Err(error) => {
            tracing::warn!(
                ?error,
                alert_count = alerts.len(),
                "failed to serialize health report alert details"
            );

            return Vec::new();
        }
    };

    let mut attributes = vec![("health_report.alerts", AnyValue::from(json))];
    let dropped = alerts.len().saturating_sub(MAX_SERIALIZED_ALERTS);

    if dropped > 0 {
        attributes.push((
            "health_report.alerts.dropped",
            AnyValue::from(i64::try_from(dropped).unwrap_or(i64::MAX)),
        ));
    }

    attributes
}

fn resource_status_attributes(report: &ResourceStatusReport) -> Vec<(&'static str, AnyValue)> {
    vec![
        ("event.type", AnyValue::from("redfish.resource_status")),
        (
            RESOURCE_STATUS_SCHEMA_VERSION_KEY,
            AnyValue::from(RESOURCE_STATUS_SCHEMA_VERSION),
        ),
        (
            RESOURCE_TYPE_KEY,
            AnyValue::from(report.resource_type.as_str()),
        ),
        (
            RESOURCE_COUNT_KEY,
            AnyValue::from(i64::try_from(report.resources.len()).unwrap_or(i64::MAX)),
        ),
        (
            RESOURCE_STATUS_AGGREGATE_HEALTH_KEY,
            AnyValue::from(report.aggregate_health().as_str()),
        ),
    ]
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceStatusBodyResource<'a> {
    id: &'a str,
    name: &'a str,
    status: Option<ResourceStatusBodyStatus<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceStatusBodyStatus<'a> {
    state: Option<&'a str>,
    health: Option<&'a str>,
    health_rollup: Option<&'a str>,
    conditions: Option<Vec<ResourceStatusBodyCondition<'a>>>,
    conditions_dropped: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceStatusBodyCondition<'a> {
    timestamp: Option<&'a str>,
    message_id: &'a str,
    severity: Option<&'a str>,
    condition_type: Option<&'a str>,
}

fn resource_status_body_resource<'a>(
    resource: &'a ResourceStatusInfo,
    selected_conditions: &[usize],
    condition_limit: usize,
) -> (ResourceStatusBodyResource<'a>, usize) {
    let mut serialized_condition_count = 0;
    let status = resource.status.as_ref().map(|status| {
        let conditions = status.conditions.as_ref().map(|conditions| {
            let serialized = selected_conditions
                .iter()
                .take(condition_limit)
                .filter_map(|index| conditions.get(*index))
                .map(|condition| ResourceStatusBodyCondition {
                    timestamp: condition.timestamp.as_deref(),
                    message_id: &condition.message_id,
                    severity: condition.severity.as_deref(),
                    condition_type: condition.condition_type.as_deref(),
                })
                .collect::<Vec<_>>();
            serialized_condition_count = serialized.len();
            serialized
        });
        let conditions_dropped = status.conditions.as_ref().map_or(0, |conditions| {
            conditions.len().saturating_sub(serialized_condition_count)
        });
        ResourceStatusBodyStatus {
            state: status.state.as_deref(),
            health: status.health.as_deref(),
            health_rollup: status.health_rollup.as_deref(),
            conditions,
            conditions_dropped,
        }
    });

    (
        ResourceStatusBodyResource {
            id: &resource.id,
            name: &resource.name,
            status,
        },
        serialized_condition_count,
    )
}

fn resource_status_condition_candidates(
    report: &ResourceStatusReport,
    included_resources: &[bool],
) -> Vec<(usize, usize)> {
    let mut candidates = report
        .resources
        .iter()
        .enumerate()
        .filter(|(resource_index, _)| included_resources[*resource_index])
        .flat_map(|(resource_index, resource)| {
            resource
                .status
                .iter()
                .flat_map(|status| status.conditions.iter().flatten())
                .enumerate()
                .map(move |(condition_index, condition)| {
                    let priority = match condition.severity.as_deref() {
                        Some("Critical") => 0,
                        Some("Warning") => 1,
                        _ => 2,
                    };
                    (priority, resource_index, condition_index)
                })
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|&(priority, resource_index, condition_index)| {
        (priority, resource_index, condition_index)
    });
    candidates
        .into_iter()
        .map(|(_, resource_index, condition_index)| (resource_index, condition_index))
        .collect()
}

fn resource_status_body(report: &ResourceStatusReport, max_body_bytes: usize) -> String {
    let max_body_bytes = max_body_bytes.clamp(
        RESOURCE_STATUS_BODY_FIXED_OVERHEAD,
        MAX_SERIALIZED_RESOURCE_STATUS_BODY_BYTES,
    );
    let mut resources = Vec::new();
    let mut resource_positions = vec![None; report.resources.len()];
    let mut serialized_bytes = RESOURCE_STATUS_BODY_FIXED_OVERHEAD;

    for (resource_index, resource) in report.resources.iter().enumerate() {
        let separator_bytes = usize::from(!resources.is_empty());
        let available_bytes = max_body_bytes.saturating_sub(serialized_bytes + separator_bytes);
        let (detail, _) = resource_status_body_resource(resource, &[], 0);
        let serialized = match serde_json::to_string(&detail) {
            Ok(serialized) if serialized.len() <= available_bytes => serialized,
            Ok(_) => continue,
            Err(error) => {
                tracing::warn!(
                    ?error,
                    resource_id = resource.id,
                    "failed to serialize Redfish resource status detail"
                );
                continue;
            }
        };
        serialized_bytes += separator_bytes + serialized.len();
        resource_positions[resource_index] = Some(resources.len());
        resources.push((serialized, Vec::<usize>::new()));
    }

    let included_resources = resource_positions
        .iter()
        .map(Option::is_some)
        .collect::<Vec<_>>();
    let mut included_condition_count = 0;
    for (resource_index, condition_index) in
        resource_status_condition_candidates(report, &included_resources)
    {
        if included_condition_count == MAX_SERIALIZED_RESOURCE_CONDITIONS {
            break;
        }
        let Some(resource_position) = resource_positions[resource_index] else {
            continue;
        };
        let (current, selected_conditions) = &mut resources[resource_position];
        let insertion = selected_conditions
            .binary_search(&condition_index)
            .unwrap_or_else(|position| position);
        selected_conditions.insert(insertion, condition_index);
        let (detail, _) = resource_status_body_resource(
            &report.resources[resource_index],
            selected_conditions,
            selected_conditions.len(),
        );
        let candidate = match serde_json::to_string(&detail) {
            Ok(candidate) => candidate,
            Err(error) => {
                selected_conditions.remove(insertion);
                tracing::warn!(
                    ?error,
                    resource_id = report.resources[resource_index].id,
                    "failed to serialize Redfish resource status condition"
                );
                continue;
            }
        };
        let candidate_total = serialized_bytes
            .saturating_sub(current.len())
            .saturating_add(candidate.len());
        if candidate_total <= max_body_bytes {
            serialized_bytes = candidate_total;
            *current = candidate;
            included_condition_count += 1;
        } else {
            selected_conditions.remove(insertion);
        }
    }

    let resources_dropped = report.resources.len().saturating_sub(resources.len());
    let body = format!(
        r#"{{"resources":[{}],"resourcesDropped":{resources_dropped}}}"#,
        resources
            .iter()
            .map(|(serialized, _)| serialized.as_str())
            .collect::<Vec<_>>()
            .join(",")
    );
    debug_assert!(body.len() <= max_body_bytes);
    body
}

fn resource_status_report_severity(report: &ResourceStatusReport) -> LogSeverity {
    match report.aggregate_health() {
        ResourceStatusHealth::Critical => LogSeverity::Error,
        ResourceStatusHealth::Warning => LogSeverity::Warn,
        ResourceStatusHealth::Unknown | ResourceStatusHealth::Ok => LogSeverity::Info,
    }
}

fn convert_event(
    event: &CollectorEvent,
    observed_nanos: u64,
    include_alert_details: bool,
    max_resource_status_body_bytes: usize,
) -> Option<OtlpLogRecord> {
    match event {
        CollectorEvent::Log(log) => Some(convert_log(log, observed_nanos)),
        CollectorEvent::HealthReport(report) => {
            let body = format!(
                "health report: {} alerts, {} ok (source: {:?})",
                report.alerts.len(),
                report.successes.len(),
                report.source,
            );
            let severity = if report.alerts.is_empty() {
                LogSeverity::Info
            } else {
                LogSeverity::Warn
            };

            let mut attributes = health_report_attributes(report);

            if include_alert_details && !report.alerts.is_empty() {
                attributes.extend(alert_detail_attributes(&report.alerts));
            }

            Some(OtlpLogRecord {
                time_unix_nano: health_report_event_time(report, observed_nanos),
                observed_time_unix_nano: observed_nanos,
                severity_number: severity_number(severity),
                severity_text: severity.as_str().to_string(),
                body: Some(AnyValue::from(body).into()),
                attributes: attributes.into_iter().collect::<Attributes>().0,
                ..Default::default()
            })
        }
        CollectorEvent::Firmware(info) => {
            let body = format!("{}: {}", info.component, info.version);
            Some(OtlpLogRecord {
                time_unix_nano: observed_nanos,
                observed_time_unix_nano: observed_nanos,
                severity_number: severity_number(LogSeverity::Info),
                severity_text: LogSeverity::Info.as_str().to_string(),
                body: Some(AnyValue::from(body).into()),
                attributes: otlp_attributes([KeyValue::new("event.type", "firmware")]),
                ..Default::default()
            })
        }
        CollectorEvent::ResourceStatus(report) => {
            let body = resource_status_body(report, max_resource_status_body_bytes);
            let severity = resource_status_report_severity(report);
            Some(OtlpLogRecord {
                time_unix_nano: observed_nanos,
                observed_time_unix_nano: observed_nanos,
                severity_number: severity_number(severity),
                severity_text: severity.as_str().to_string(),
                body: Some(AnyValue::from(body).into()),
                attributes: resource_status_attributes(report)
                    .into_iter()
                    .collect::<Attributes>()
                    .0,
                ..Default::default()
            })
        }
        CollectorEvent::ResourceStatusObservation(_)
        | CollectorEvent::Metric(_)
        | CollectorEvent::MetricCollectionStart
        | CollectorEvent::MetricCollectionEnd
        | CollectorEvent::CollectorRemoved => None,
    }
}

/// Current time in nanoseconds since the Unix epoch, recorded once per export
/// batch as its observed time.
pub fn export_time_nanos() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

/// Builds an OTLP log export request grouped by endpoint.
///
/// `observed_nanos` is the batch's export time; building the same batch with
/// the same time yields the same records. `include_alert_details` is the
/// receiving target's policy, so one target can carry per-alert detail while
/// another receives only the report counts.
pub fn build_export_request(
    batch: &[(EventContext, CollectorEvent)],
    observed_nanos: u64,
    include_alert_details: bool,
    max_request_bytes: usize,
) -> ExportLogsServiceRequest {
    let mut by_endpoint: HashMap<String, (Vec<KeyValue>, Vec<OtlpLogRecord>)> = HashMap::new();
    let max_resource_status_body_bytes =
        max_request_bytes.saturating_sub(RESOURCE_STATUS_OTLP_ENVELOPE_RESERVE_BYTES);

    for (context, event) in batch {
        let Some(record) = convert_event(
            event,
            observed_nanos,
            include_alert_details,
            max_resource_status_body_bytes,
        ) else {
            continue;
        };
        by_endpoint
            .entry(resource_group_key(context))
            .or_insert_with(|| (resource_attributes(context), Vec::new()))
            .1
            .push(record);
    }

    let resource_logs = by_endpoint
        .into_values()
        .map(|(attrs, records)| ResourceLogs {
            resource: Some(Resource {
                attributes: otlp_attributes(attrs),
                ..Default::default()
            }),
            scope_logs: vec![ScopeLogs {
                scope: None,
                log_records: records,
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        })
        .collect();

    ExportLogsServiceRequest { resource_logs }
}

/// `build_metrics_export_request` groups metric samples by endpoint and descriptor.
///
/// Samples with the same name, type, and unit share a descriptor within an
/// endpoint. Each sample adds a `Gauge` point. Finite, nonnegative cumulative
/// readings also add a monotonic cumulative `Sum` point under the same name
/// with `_total` appended.
///
/// Points use `observed_nanos`, the batch's export time. Samples sharing a
/// descriptor within an endpoint keep their input order and individual starts.
/// Sum points preserve a source accumulation start when it fits in Unix
/// nanoseconds and does not follow the export time; zero means an unknown start.
pub fn build_metrics_export_request(
    batch: &[(EventContext, MetricSample)],
    observed_nanos: u64,
    metric_name_prefix: &str,
) -> ExportMetricsServiceRequest {
    build_metrics_export_request_from_pairs(
        batch
            .iter()
            .map(|(context, sample)| (context, sample, false)),
        observed_nanos,
        metric_name_prefix,
    )
}

/// Builds the same wire format from owned or shared queue entries.
pub(crate) fn build_queued_metrics_export_request(
    batch: &[crate::sink::otlp::QueuedMetric],
    observed_nanos: u64,
    metric_name_prefix: &str,
) -> ExportMetricsServiceRequest {
    build_metrics_export_request_from_pairs(
        batch.iter().map(|queued| {
            let (context, sample) = queued.pair();
            (context, sample, queued.is_retired())
        }),
        observed_nanos,
        metric_name_prefix,
    )
}

/// The labels each metric point of `context` carries besides its own: those
/// the Prometheus sink puts on its series, custom endpoint labels included. A
/// backend that keeps resource attributes off its series, like the
/// collector's Prometheus exporter, would otherwise lose which endpoint,
/// switch, or rack a point belongs to.
fn point_identity(context: &EventContext) -> Vec<(Cow<'static, str>, String)> {
    let mut identity = context.series_labels();
    identity.extend(
        context
            .labels()
            .iter()
            .map(|(name, value)| (Cow::Owned(name.clone()), value.clone())),
    );
    identity
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum MetricOutput {
    Gauge,
    CumulativeCounter,
}

/// Each entry's flag marks a retired series, exported as a point with no
/// recorded value: OTLP's equivalent of a Prometheus staleness marker.
fn build_metrics_export_request_from_pairs<'a>(
    batch: impl IntoIterator<Item = (&'a EventContext, &'a MetricSample, bool)>,
    observed_nanos: u64,
    metric_name_prefix: &str,
) -> ExportMetricsServiceRequest {
    type EndpointMetrics<'a> = (
        Vec<KeyValue>,
        Vec<OtlpMetric>,
        HashMap<(&'a str, &'a str, &'a str, MetricOutput), usize>,
    );

    let mut by_endpoint: HashMap<(&str, &str), EndpointMetrics<'_>> = HashMap::new();

    for (context, sample, retired) in batch {
        let (_, metrics, descriptor_indices) = by_endpoint
            .entry((&context.endpoint_key, context.collector_type))
            .or_insert_with(|| (resource_attributes(context), Vec::new(), HashMap::new()));
        // Built from each point's own context: points grouped under one
        // endpoint key can still carry different labels or metadata.
        let identity = point_identity(context);

        // A label the sample sets itself keeps the sample's value, compared
        // as Prometheus names them, so the two cannot meet under one name.
        let own_names: Vec<_> = sample
            .labels
            .iter()
            .map(|(name, _)| PrometheusSink::normalize_label_name(name.clone()))
            .collect();
        let attributes = sample
            .labels
            .iter()
            .map(|(name, value)| (name.clone(), Cow::Borrowed(value.as_str())))
            .chain(
                identity
                    .into_iter()
                    .filter(|(name, _)| !own_names.contains(name))
                    .map(|(name, value)| (name, Cow::Owned(value))),
            )
            .map(|(name, value)| OtlpKeyValue {
                key: name.into_owned(),
                value: Some(OtlpAnyValue {
                    value: Some(any_value::Value::StringValue(value.into_owned())),
                }),
                ..Default::default()
            })
            .collect();

        let data_point = if retired {
            NumberDataPoint {
                attributes,
                time_unix_nano: observed_nanos,
                value: None,
                flags: DataPointFlags::NoRecordedValueMask as u32,
                ..Default::default()
            }
        } else {
            NumberDataPoint {
                attributes,
                time_unix_nano: observed_nanos,
                value: Some(number_data_point::Value::AsDouble(sample.value)),
                ..Default::default()
            }
        };

        let counter_point = match sample.semantics {
            MetricSemantics::CumulativeCounter {
                description,
                start_time,
            } if sample.semantics.exports_counter(sample.value) => {
                Some((
                    MetricOutput::CumulativeCounter,
                    NumberDataPoint {
                        // The device's accumulation can predate this process and survive
                        // a reconnect. Only a source timestamp establishes its start.
                        // A source start after our export clock would invert the interval,
                        // so leave it unset.
                        start_time_unix_nano: start_time
                            .and_then(|start| start.duration_since(SystemTime::UNIX_EPOCH).ok())
                            .and_then(|duration| u64::try_from(duration.as_nanos()).ok())
                            .filter(|start| *start <= observed_nanos)
                            .unwrap_or_default(),
                        ..data_point.clone()
                    },
                    description,
                ))
            }
            _ => None,
        };

        for (output, point, description) in
            std::iter::once((MetricOutput::Gauge, data_point, "")).chain(counter_point)
        {
            let metric_index = match descriptor_indices.entry((
                &sample.name,
                &sample.metric_type,
                &sample.unit,
                output,
            )) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => {
                    entry.insert(metrics.len());

                    // Keep these names in sync with `GaugeMetrics::collect` in `metrics.rs`.
                    let mut name = format!(
                        "{}_{}_{}_{}",
                        metric_name_prefix, sample.name, sample.metric_type, sample.unit
                    );
                    let data = match output {
                        MetricOutput::Gauge => metric::Data::Gauge(OtlpGauge {
                            data_points: Vec::new(),
                        }),
                        MetricOutput::CumulativeCounter => {
                            name.push_str("_total");
                            metric::Data::Sum(OtlpSum {
                                data_points: Vec::new(),
                                aggregation_temporality: AggregationTemporality::Cumulative as i32,
                                is_monotonic: true,
                            })
                        }
                    };

                    metrics.push(OtlpMetric {
                        name,
                        description: description.to_string(),
                        unit: sample.unit.clone(),
                        data: Some(data),
                        ..Default::default()
                    });

                    metrics.len() - 1
                }
            };

            // Each descriptor indexes the metric created for its output kind.
            match metrics
                .get_mut(metric_index)
                .and_then(|metric| metric.data.as_mut())
            {
                Some(metric::Data::Gauge(gauge)) => gauge.data_points.push(point),
                Some(metric::Data::Sum(sum)) => sum.data_points.push(point),
                _ => unreachable!("metric descriptor map contains only gauges and sums"),
            }
        }
    }

    let resource_metrics = by_endpoint
        .into_values()
        .map(|(attrs, metrics, _)| ResourceMetrics {
            resource: Some(Resource {
                attributes: otlp_attributes(attrs),
                ..Default::default()
            }),
            scope_metrics: vec![ScopeMetrics {
                scope: None,
                metrics,
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        })
        .collect();

    ExportMetricsServiceRequest { resource_metrics }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::net::{IpAddr, Ipv4Addr};
    use std::str::FromStr;
    use std::time::Duration;

    use carbide_test_support::value_scenarios;
    use carbide_uuid::nvlink::NvLinkDomainId;
    use carbide_uuid::power_shelf::PowerShelfId;
    use carbide_uuid::rack::RackId;
    use carbide_uuid::switch::{SwitchId, SwitchIdSource, SwitchType};
    use chrono::{TimeZone, Utc};
    use mac_address::MacAddress;
    use prost::Message;

    use super::*;
    use crate::endpoint::{
        BmcAddr, EndpointMetadata, MachineData, PowerShelfData, SharedSystemUuid, SwitchData,
        SwitchEndpointRole,
    };
    use crate::otlp::common::{AnyValue as OtlpAnyValue, any_value};
    use crate::sink::{
        Classification, HealthReport, HealthReportAlert, HealthReportSuccess, HealthReportTarget,
        LogRecord, Probe, RedfishCondition, RedfishResourceType, RedfishStatus, ReportSource,
        ResourceStatusInfo, SensorAttribution,
    };

    fn test_context() -> EventContext {
        EventContext {
            endpoint_key: "42:9e:b1:bd:9d:dd".to_string(),
            addr: BmcAddr {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                port: Some(443),
                mac: Some(MacAddress::from_str("42:9e:b1:bd:9d:dd").expect("valid mac")),
            },
            collector_type: "test",
            metadata: None,
            rack_id: None,
            labels: Default::default(),
        }
    }

    fn build_export_request(
        batch: &[(EventContext, CollectorEvent)],
        observed_nanos: u64,
        include_alert_details: bool,
    ) -> ExportLogsServiceRequest {
        super::build_export_request(batch, observed_nanos, include_alert_details, usize::MAX)
    }

    fn test_switch_id(label: &str) -> SwitchId {
        let mut hash = [0u8; 32];
        let bytes = label.as_bytes();
        hash[..bytes.len().min(32)].copy_from_slice(&bytes[..bytes.len().min(32)]);
        SwitchId::new(SwitchIdSource::Tpm, hash, SwitchType::NvLink)
    }

    /// Resource attributes as an export carries them, so assertions read the
    /// same wire form the collector receives.
    fn otlp_resource_attributes(context: &EventContext) -> Vec<OtlpKeyValue> {
        otlp_attributes(resource_attributes(context))
    }

    fn attr_value<'a>(attrs: &'a [OtlpKeyValue], key: &str) -> Option<&'a str> {
        attrs
            .iter()
            .find(|attr| attr.key == key)
            .and_then(|attr| attr.value.as_ref())
            .and_then(|value| match value.value.as_ref()? {
                any_value::Value::StringValue(value) => Some(value.as_str()),
                _ => None,
            })
    }

    fn attr_int_value(attrs: &[OtlpKeyValue], key: &str) -> Option<i64> {
        attrs
            .iter()
            .find(|attr| attr.key == key)
            .and_then(|attr| attr.value.as_ref())
            .and_then(|value| match value.value.as_ref()? {
                any_value::Value::IntValue(value) => Some(*value),
                _ => None,
            })
    }

    fn attr_bool_value(attrs: &[OtlpKeyValue], key: &str) -> Option<bool> {
        attrs
            .iter()
            .find(|attr| attr.key == key)
            .and_then(|attr| attr.value.as_ref())
            .and_then(|value| match value.value.as_ref()? {
                any_value::Value::BoolValue(value) => Some(*value),
                _ => None,
            })
    }

    /// The record's body when it is a string, the only body shape the health
    /// crate emits.
    fn body_value(record: &OtlpLogRecord) -> Option<&str> {
        match record.body.as_ref()?.value.as_ref()? {
            any_value::Value::StringValue(value) => Some(value.as_str()),
            _ => None,
        }
    }

    fn any_array_value(value: &OtlpAnyValue) -> Option<&[OtlpAnyValue]> {
        match value.value.as_ref()? {
            any_value::Value::ArrayValue(value) => Some(value.values.as_slice()),
            _ => None,
        }
    }

    fn any_kvlist_value(value: &OtlpAnyValue) -> Option<&[OtlpKeyValue]> {
        match value.value.as_ref()? {
            any_value::Value::KvlistValue(value) => Some(value.values.as_slice()),
            _ => None,
        }
    }

    fn attr_array_value<'a>(attrs: &'a [OtlpKeyValue], key: &str) -> Option<&'a [OtlpAnyValue]> {
        attrs
            .iter()
            .find(|attr| attr.key == key)
            .and_then(|attr| attr.value.as_ref())
            .and_then(any_array_value)
    }

    #[test]
    fn resource_attributes_include_machine_metadata_when_present() {
        let domain_uuid = NvLinkDomainId::nil();
        let context = EventContext {
            endpoint_key: "42:9e:b1:bd:9d:dd".to_string(),
            addr: BmcAddr {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                port: Some(443),
                mac: Some(MacAddress::from_str("42:9e:b1:bd:9d:dd").expect("valid mac")),
            },
            collector_type: "test",
            labels: std::collections::BTreeMap::from([(
                "site".to_string(),
                "rno-dev7".to_string(),
            )]),
            metadata: Some(EndpointMetadata::Machine(MachineData {
                machine_id: Some(
                    "fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0"
                        .parse()
                        .expect("valid machine id"),
                ),
                machine_serial: Some("MN-001".to_string()),
                system_uuid: Some(uuid::uuid!("4c4c4544-0044-4710-8052-cac04f4b4632")).into(),
                slot_number: Some(15),
                tray_index: Some(5),
                nvlink_domain_uuid: Some(domain_uuid),
                driver_version: Some("570.82".to_string()),
            })),
            rack_id: Some(RackId::new("RACK_1")),
        };

        let attrs = otlp_resource_attributes(&context);

        assert_eq!(attr_value(&attrs, "rack_id"), Some("RACK_1"));
        assert_eq!(attr_value(&attrs, "site"), Some("rno-dev7"));
        assert_eq!(
            attr_value(&attrs, "system_uuid"),
            Some("4c4c4544-0044-4710-8052-cac04f4b4632")
        );
        assert_eq!(attr_value(&attrs, "machine_serial"), Some("MN-001"));
        assert_eq!(attr_value(&attrs, "driver_version"), Some("570.82"));
        assert_eq!(attr_value(&attrs, "component_type"), Some("compute_node"));
        assert_eq!(attr_int_value(&attrs, "machine_slot_number"), Some(15));
        assert_eq!(attr_int_value(&attrs, "machine_tray_index"), Some(5));
        assert_eq!(
            attr_value(&attrs, "nvlink_domain_uuid"),
            Some("00000000-0000-0000-0000-000000000000")
        );
    }

    /// Verifies that absent optional machine metadata does not emit empty resource attributes.
    #[test]
    fn resource_attributes_omit_absent_optional_machine_metadata() {
        let context = EventContext {
            endpoint_key: "42:9e:b1:bd:9d:dd".to_string(),
            addr: BmcAddr {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                port: Some(443),
                mac: Some(MacAddress::from_str("42:9e:b1:bd:9d:dd").expect("valid mac")),
            },
            collector_type: "test",
            labels: Default::default(),
            metadata: Some(EndpointMetadata::Machine(MachineData {
                machine_id: None,
                machine_serial: None,
                system_uuid: SharedSystemUuid::default(),
                slot_number: None,
                tray_index: None,
                nvlink_domain_uuid: None,
                driver_version: None,
            })),
            rack_id: None,
        };

        let attrs = otlp_resource_attributes(&context);

        assert_eq!(attr_value(&attrs, "machine_id"), None);
        assert_eq!(attr_value(&attrs, "component_type"), Some("compute_node"));
        assert_eq!(attr_value(&attrs, "machine_serial"), None);
        assert_eq!(attr_value(&attrs, "system_uuid"), None);
        assert_eq!(attr_value(&attrs, "driver_version"), None);
        assert_eq!(attr_value(&attrs, "nvlink_domain_uuid"), None);
    }

    #[test]
    fn resource_attributes_include_switch_placement_metadata_when_present() {
        let switch_id = test_switch_id("switch-a");
        let switch_id_attr = switch_id.to_string();
        let nvlink_domain_uuid = NvLinkDomainId::new();
        let nvlink_domain_uuid_attr = nvlink_domain_uuid.to_string();

        let context = EventContext {
            endpoint_key: "11:22:33:44:55:66".to_string(),
            addr: BmcAddr {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 1, 1)),
                port: Some(443),
                mac: Some(MacAddress::from_str("11:22:33:44:55:66").expect("valid mac")),
            },
            collector_type: "test",
            labels: Default::default(),
            metadata: Some(EndpointMetadata::Switch(SwitchData {
                log_checkpoint_identity: None,
                id: Some(switch_id),
                serial: Some("SN-SWITCH-001".to_string()),
                slot_number: Some(7),
                tray_index: Some(3),
                nvlink_domain_uuid: Some(nvlink_domain_uuid),
                endpoint_role: SwitchEndpointRole::Host,
                is_primary: false,
                nmxc_enabled: false,
                nmxt_enabled: false,
            })),
            rack_id: Some(RackId::new("RACK_2")),
        };

        let attrs = otlp_resource_attributes(&context);

        assert_eq!(
            attr_value(&attrs, "switch_id"),
            Some(switch_id_attr.as_str())
        );
        assert_eq!(attr_value(&attrs, "rack_id"), Some("RACK_2"));
        assert_eq!(attr_value(&attrs, "component_type"), Some("nvlink_switch"));
        assert_eq!(attr_int_value(&attrs, "switch_slot_number"), Some(7));
        assert_eq!(attr_int_value(&attrs, "switch_tray_index"), Some(3));

        assert_eq!(
            attr_value(&attrs, "nvlink_domain_uuid"),
            Some(nvlink_domain_uuid_attr.as_str())
        );
    }

    #[test]
    fn switch_host_resource_uses_switch_endpoint_identity() {
        let switch_id = test_switch_id("switch-host");
        let switch_id_attr = switch_id.to_string();
        let context = EventContext {
            endpoint_key: "11:22:33:44:55:66".to_string(),
            addr: BmcAddr {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 1, 1)),
                port: Some(443),
                mac: Some(MacAddress::from_str("11:22:33:44:55:66").expect("valid mac")),
            },
            collector_type: "nvue_gnmi",
            labels: Default::default(),
            metadata: Some(EndpointMetadata::Switch(SwitchData {
                log_checkpoint_identity: None,
                id: Some(switch_id),
                serial: Some("SN-SWITCH-001".to_string()),
                slot_number: Some(7),
                tray_index: Some(3),
                nvlink_domain_uuid: None,
                endpoint_role: SwitchEndpointRole::Host,
                is_primary: true,
                nmxc_enabled: true,
                nmxt_enabled: true,
            })),
            rack_id: Some(RackId::new("RACK_2")),
        };

        let attrs = otlp_resource_attributes(&context);

        assert_eq!(attr_value(&attrs, "bmc_endpoint"), None);
        assert_eq!(attr_value(&attrs, "bmc_ip"), None);
        assert_eq!(
            attr_value(&attrs, "switch_endpoint"),
            Some("11:22:33:44:55:66")
        );
        assert_eq!(attr_value(&attrs, "switch_ip"), Some("10.0.1.1"));
        assert_eq!(
            attr_value(&attrs, "switch_id"),
            Some(switch_id_attr.as_str())
        );
        assert_eq!(
            attr_value(&attrs, "switch_serial_number"),
            Some("SN-SWITCH-001")
        );
        assert_eq!(attr_value(&attrs, "switch_endpoint_role"), Some("host"));
        assert_eq!(attr_bool_value(&attrs, "switch_is_primary"), Some(true));
        assert_eq!(attr_int_value(&attrs, "switch_slot_number"), Some(7));
        assert_eq!(attr_int_value(&attrs, "switch_tray_index"), Some(3));
        assert_eq!(attr_value(&attrs, "nvlink_domain_uuid"), None);
        assert_eq!(attr_value(&attrs, "rack_id"), Some("RACK_2"));
        assert_eq!(attr_value(&attrs, "collector_type"), Some("nvue_gnmi"));
        assert_eq!(attr_value(&attrs, "component_type"), Some("nvlink_switch"));
    }

    #[test]
    fn switch_bmc_log_resource_keeps_endpoint_identity_and_switch_metadata() {
        let switch_id = test_switch_id("switch-bmc");
        let switch_id_attr = switch_id.to_string();
        let nvlink_domain_uuid = NvLinkDomainId::new();
        let nvlink_domain_uuid_attr = nvlink_domain_uuid.to_string();
        let context = EventContext {
            endpoint_key: "22:33:44:55:66:77".to_string(),
            addr: BmcAddr {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 1)),
                port: Some(443),
                mac: Some(MacAddress::from_str("22:33:44:55:66:77").expect("valid mac")),
            },
            collector_type: "logs_collector",
            labels: Default::default(),
            metadata: Some(EndpointMetadata::Switch(SwitchData {
                log_checkpoint_identity: None,
                id: Some(switch_id),
                serial: Some("SN-SWITCH-BMC-001".to_string()),
                slot_number: Some(8),
                tray_index: Some(4),
                nvlink_domain_uuid: Some(nvlink_domain_uuid),
                endpoint_role: SwitchEndpointRole::Bmc,
                is_primary: false,
                nmxc_enabled: false,
                nmxt_enabled: false,
            })),
            rack_id: Some(RackId::new("RACK_3")),
        };
        let event = CollectorEvent::Log(Box::new(LogRecord {
            body: "switch BMC event".to_string(),
            severity: LogSeverity::Info,
            attributes: Vec::new(),
            diagnostic_record: None,
        }));

        let request = build_export_request(&[(context, event)], EXPORT_NANOS, false);
        let attrs = &request.resource_logs[0]
            .resource
            .as_ref()
            .expect("log resource metadata")
            .attributes;

        assert_eq!(attr_value(attrs, "bmc_endpoint"), Some("22:33:44:55:66:77"));
        assert_eq!(attr_value(attrs, "bmc_ip"), Some("10.0.2.1"));
        assert_eq!(attr_value(attrs, "switch_endpoint"), None);
        assert_eq!(attr_value(attrs, "switch_ip"), None);
        assert_eq!(
            attr_value(attrs, "switch_id"),
            Some(switch_id_attr.as_str())
        );
        assert_eq!(
            attr_value(attrs, "switch_serial_number"),
            Some("SN-SWITCH-BMC-001")
        );
        assert_eq!(attr_value(attrs, "switch_endpoint_role"), Some("bmc"));
        assert_eq!(attr_bool_value(attrs, "switch_is_primary"), Some(false));
        assert_eq!(attr_int_value(attrs, "switch_slot_number"), Some(8));
        assert_eq!(attr_int_value(attrs, "switch_tray_index"), Some(4));
        assert_eq!(attr_value(attrs, "rack_id"), Some("RACK_3"));
        assert_eq!(attr_value(attrs, "collector_type"), Some("logs_collector"));
        assert_eq!(
            attr_value(attrs, "nvlink_domain_uuid"),
            Some(nvlink_domain_uuid_attr.as_str())
        );
        assert_eq!(attr_value(attrs, "component_type"), Some("nvlink_switch"));
    }

    #[test]
    fn switch_bmc_log_resource_omits_unavailable_optional_metadata() {
        let context = EventContext {
            endpoint_key: "33:44:55:66:77:88".to_string(),
            addr: BmcAddr {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2)),
                port: Some(443),
                mac: Some(MacAddress::from_str("33:44:55:66:77:88").expect("valid mac")),
            },
            collector_type: "logs_collector",
            labels: Default::default(),
            metadata: Some(EndpointMetadata::Switch(SwitchData {
                log_checkpoint_identity: None,
                id: None,
                serial: Some("SN-SWITCH-BMC-002".to_string()),
                slot_number: None,
                tray_index: None,
                nvlink_domain_uuid: None,
                endpoint_role: SwitchEndpointRole::Bmc,
                is_primary: true,
                nmxc_enabled: false,
                nmxt_enabled: false,
            })),
            rack_id: None,
        };
        let event = CollectorEvent::Log(Box::new(LogRecord {
            body: "switch BMC event".to_string(),
            severity: LogSeverity::Info,
            attributes: Vec::new(),
            diagnostic_record: None,
        }));

        let request = build_export_request(&[(context, event)], EXPORT_NANOS, false);
        let attrs = &request.resource_logs[0]
            .resource
            .as_ref()
            .expect("log resource metadata")
            .attributes;

        assert_eq!(attr_value(attrs, "bmc_endpoint"), Some("33:44:55:66:77:88"));
        assert_eq!(attr_value(attrs, "bmc_ip"), Some("10.0.2.2"));
        assert_eq!(
            attr_value(attrs, "switch_serial_number"),
            Some("SN-SWITCH-BMC-002")
        );
        assert_eq!(attr_value(attrs, "switch_endpoint_role"), Some("bmc"));
        assert_eq!(attr_bool_value(attrs, "switch_is_primary"), Some(true));
        assert_eq!(attr_value(attrs, "component_type"), Some("nvlink_switch"));
        assert_eq!(attr_value(attrs, "switch_id"), None);
        assert_eq!(attr_int_value(attrs, "switch_slot_number"), None);
        assert_eq!(attr_int_value(attrs, "switch_tray_index"), None);
        assert_eq!(attr_value(attrs, "nvlink_domain_uuid"), None);
        assert_eq!(attr_value(attrs, "rack_id"), None);
    }

    #[test]
    fn resource_attributes_include_power_shelf_identity() {
        let power_shelf_id =
            PowerShelfId::from_str("ps100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg")
                .expect("valid power shelf id");
        let power_shelf_id_string = power_shelf_id.to_string();
        let nvlink_domain_uuid = NvLinkDomainId::new();
        let nvlink_domain_uuid_attr = nvlink_domain_uuid.to_string();
        let context = EventContext {
            endpoint_key: "33:44:55:66:77:88".to_string(),
            addr: BmcAddr {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 3, 1)),
                port: Some(443),
                mac: Some(MacAddress::from_str("33:44:55:66:77:88").expect("valid mac")),
            },
            collector_type: "sensor_collector",
            labels: Default::default(),
            metadata: Some(EndpointMetadata::PowerShelf(PowerShelfData {
                id: Some(power_shelf_id),
                serial: Some("SN-PS-001".to_string()),
                nvlink_domain_uuid: Some(nvlink_domain_uuid),
            })),
            rack_id: Some(RackId::new("RACK_4")),
        };

        let attrs = otlp_resource_attributes(&context);

        assert_eq!(attr_value(&attrs, "component_type"), Some("power_shelf"));
        assert_eq!(
            attr_value(&attrs, "power_shelf_id"),
            Some(power_shelf_id_string.as_str())
        );
        assert_eq!(
            attr_value(&attrs, "power_shelf_serial_number"),
            Some("SN-PS-001")
        );
        assert_eq!(attr_value(&attrs, "rack_id"), Some("RACK_4"));
        assert_eq!(
            attr_value(&attrs, "nvlink_domain_uuid"),
            Some(nvlink_domain_uuid_attr.as_str())
        );
    }

    #[test]
    fn resource_attributes_omit_missing_power_shelf_serial() {
        let context = EventContext {
            endpoint_key: "33:44:55:66:77:88".to_string(),
            addr: BmcAddr {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 3, 1)),
                port: Some(443),
                mac: Some(MacAddress::from_str("33:44:55:66:77:88").expect("valid mac")),
            },
            collector_type: "sensor_collector",
            labels: Default::default(),
            metadata: Some(EndpointMetadata::PowerShelf(PowerShelfData {
                id: Some(
                    PowerShelfId::from_str(
                        "ps100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg",
                    )
                    .expect("valid power shelf id"),
                ),
                serial: None,
                nvlink_domain_uuid: None,
            })),
            rack_id: Some(RackId::new("RACK_4")),
        };

        let attrs = otlp_resource_attributes(&context);

        assert_eq!(attr_value(&attrs, "power_shelf_serial_number"), None);
        assert_eq!(attr_value(&attrs, "nvlink_domain_uuid"), None);
    }

    #[test]
    fn log_event_converts_to_otlp_record() {
        let ctx = test_context();
        let log = CollectorEvent::Log(Box::new(LogRecord {
            body: "something happened".to_string(),
            severity: LogSeverity::Warn,
            attributes: vec![(Cow::Borrowed("entry_id"), "42".to_string())],
            diagnostic_record: None,
        }));

        let request = build_export_request(&[(ctx, log)], EXPORT_NANOS, false);
        assert_eq!(request.resource_logs.len(), 1);

        let records = &request.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].severity_text, "WARN");
        assert_eq!(records[0].severity_number, SeverityNumber::Warn as i32);
    }

    #[test]
    fn resource_status_report_exports_one_structured_otlp_record() {
        let conditions = (0..=MAX_SERIALIZED_RESOURCE_CONDITIONS)
            .map(|index| RedfishCondition {
                timestamp: Some("2026-10-30T10:00:00Z".to_string()),
                message_id: format!("ResourceEvent.1.0.Condition{index}"),
                severity: (index == 0).then(|| "Critical".to_string()),
                condition_type: Some("Alert".to_string()),
            })
            .collect::<Vec<_>>();
        let status = RedfishStatus {
            state: Some("Enabled".to_string()),
            health: Some("Warning".to_string()),
            health_rollup: None,
            conditions: Some(conditions),
        };

        let resource_type = RedfishResourceType::Firmware;
        let event = CollectorEvent::ResourceStatus(Box::new(ResourceStatusReport {
            resource_type,
            resources: vec![
                ResourceStatusInfo {
                    id: "resource-1".to_string(),
                    name: "Resource One".to_string(),
                    status: Some(status),
                },
                ResourceStatusInfo {
                    id: "resource-2".to_string(),
                    name: "Resource Two".to_string(),
                    status: None,
                },
            ],
        }));

        let request = build_export_request(&[(test_context(), event)], EXPORT_NANOS, false);
        let records = &request.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(records.len(), 1);
        let record = &records[0];

        assert_eq!(record.severity_text, "ERROR");
        assert_eq!(record.severity_number, SeverityNumber::Error as i32);
        let body: serde_json::Value =
            serde_json::from_str(body_value(record).expect("JSON body")).expect("valid JSON");
        assert_eq!(body["resources"].as_array().map(Vec::len), Some(2));
        assert_eq!(body["resourcesDropped"], 0);
        assert_eq!(body["resources"][0]["id"], "resource-1");
        assert_eq!(body["resources"][0]["status"]["state"], "Enabled");
        assert_eq!(body["resources"][0]["status"]["health"], "Warning");
        assert!(body["resources"][0]["status"]["healthRollup"].is_null());
        assert_eq!(
            body["resources"][0]["status"]["conditions"]
                .as_array()
                .map(Vec::len),
            Some(MAX_SERIALIZED_RESOURCE_CONDITIONS)
        );
        assert_eq!(
            body["resources"][0]["status"]["conditions"][0]["messageId"],
            "ResourceEvent.1.0.Condition0"
        );
        assert_eq!(
            body["resources"][0]["status"]["conditions"][0]["conditionType"],
            "Alert"
        );
        assert_eq!(
            body["resources"][0]["status"]["conditionsDropped"],
            serde_json::Value::from(1)
        );
        assert!(body["resources"][1]["status"].is_null());
        assert_eq!(
            attr_value(&record.attributes, "event.type"),
            Some("redfish.resource_status")
        );
        assert_eq!(
            attr_value(&record.attributes, RESOURCE_STATUS_SCHEMA_VERSION_KEY),
            Some("v2")
        );
        assert_eq!(
            attr_value(&record.attributes, RESOURCE_TYPE_KEY),
            Some(resource_type.as_str())
        );
        assert_eq!(
            attr_int_value(&record.attributes, RESOURCE_COUNT_KEY),
            Some(2)
        );
        assert_eq!(
            attr_value(&record.attributes, RESOURCE_STATUS_AGGREGATE_HEALTH_KEY),
            Some("Critical")
        );
    }

    #[test]
    fn resource_status_report_uses_the_worst_resource_severity() {
        let event = CollectorEvent::ResourceStatus(Box::new(ResourceStatusReport {
            resource_type: RedfishResourceType::Firmware,
            resources: vec![
                ResourceStatusInfo {
                    id: "BMC".to_string(),
                    name: "Baseboard Management Controller".to_string(),
                    status: None,
                },
                ResourceStatusInfo {
                    id: "CPLDMB_0".to_string(),
                    name: "CPLD MB".to_string(),
                    status: Some(RedfishStatus {
                        state: None,
                        health: Some("Warning".to_string()),
                        health_rollup: Some("OK".to_string()),
                        conditions: Some(Vec::new()),
                    }),
                },
            ],
        }));

        let request = build_export_request(&[(test_context(), event)], EXPORT_NANOS, false);
        let record = &request.resource_logs[0].scope_logs[0].log_records[0];

        assert_eq!(record.severity_text, "WARN");
        assert_eq!(
            attr_value(&record.attributes, RESOURCE_STATUS_AGGREGATE_HEALTH_KEY),
            Some("Warning")
        );
        let body: serde_json::Value =
            serde_json::from_str(body_value(record).expect("JSON body")).expect("valid JSON");
        assert!(body["resources"][0]["status"].is_null());
        assert!(body["resources"][1]["status"]["state"].is_null());
        assert_eq!(body["resources"][1]["status"]["health"], "Warning");
    }

    #[test]
    fn resource_status_report_health_uses_documented_precedence() {
        fn report_health(health: Vec<Option<Option<&str>>>) -> ResourceStatusHealth {
            let resources = health
                .into_iter()
                .map(|health| ResourceStatusInfo {
                    id: "BMC".to_string(),
                    name: "Baseboard Management Controller".to_string(),
                    status: health.map(|health| RedfishStatus {
                        state: Some("Enabled".to_string()),
                        health: health.map(str::to_string),
                        health_rollup: None,
                        conditions: None,
                    }),
                })
                .collect();
            ResourceStatusReport {
                resource_type: RedfishResourceType::Firmware,
                resources,
            }
            .aggregate_health()
        }

        value_scenarios!(
            run = report_health;
            "all health signals OK" {
                vec![Some(Some("OK"))] => ResourceStatusHealth::Ok,
            }

            "missing health outranks OK" {
                vec![Some(Some("OK")), Some(None)] => ResourceStatusHealth::Unknown,
            }

            "missing status outranks OK" {
                vec![Some(Some("OK")), None] => ResourceStatusHealth::Unknown,
            }

            "Critical outranks Warning" {
                vec![Some(Some("Warning")), Some(Some("Critical"))]
                    => ResourceStatusHealth::Critical,
            }
        );
    }

    #[test]
    fn resource_status_report_bounds_the_complete_body() {
        let resource_type = RedfishResourceType::Firmware;
        let event = CollectorEvent::ResourceStatus(Box::new(ResourceStatusReport {
            resource_type,
            resources: vec![
                ResourceStatusInfo {
                    id: "oversized".to_string(),
                    name: "x".repeat(MAX_SERIALIZED_RESOURCE_STATUS_BODY_BYTES),
                    status: Some(RedfishStatus {
                        state: Some("Enabled".to_string()),
                        health: Some("Critical".to_string()),
                        health_rollup: None,
                        conditions: Some(
                            (0..MAX_SERIALIZED_RESOURCE_CONDITIONS)
                                .map(|index| RedfishCondition {
                                    timestamp: None,
                                    message_id: format!("omitted-critical-{index}"),
                                    severity: Some("Critical".to_string()),
                                    condition_type: None,
                                })
                                .collect(),
                        ),
                    }),
                },
                ResourceStatusInfo {
                    id: "included".to_string(),
                    name: "Included Resource".to_string(),
                    status: Some(RedfishStatus {
                        state: Some("Enabled".to_string()),
                        health: Some("OK".to_string()),
                        health_rollup: None,
                        conditions: Some(vec![RedfishCondition {
                            timestamp: None,
                            message_id: "included-warning".to_string(),
                            severity: Some("Warning".to_string()),
                            condition_type: None,
                        }]),
                    }),
                },
            ],
        }));

        let request = build_export_request(&[(test_context(), event)], EXPORT_NANOS, false);
        let record = &request.resource_logs[0].scope_logs[0].log_records[0];
        let body_text = body_value(record).expect("JSON body");
        assert!(body_text.len() <= MAX_SERIALIZED_RESOURCE_STATUS_BODY_BYTES);
        let body: serde_json::Value = serde_json::from_str(body_text).expect("valid JSON");
        assert_eq!(body["resources"].as_array().map(Vec::len), Some(1));
        assert_eq!(body["resources"][0]["id"], "included");
        assert_eq!(
            body["resources"][0]["status"]["conditions"][0]["messageId"],
            "included-warning"
        );
        assert_eq!(body["resourcesDropped"], 1);
        assert_eq!(
            attr_int_value(&record.attributes, RESOURCE_COUNT_KEY),
            Some(2)
        );
        assert_eq!(
            attr_value(&record.attributes, RESOURCE_STATUS_AGGREGATE_HEALTH_KEY),
            Some("Critical"),
            "aggregate health covers omitted resource detail"
        );
    }

    #[test]
    fn resource_status_report_respects_a_small_target_request_limit() {
        const TARGET_LIMIT: usize = 256 * 1024;
        let resources = (0..300)
            .map(|index| ResourceStatusInfo {
                id: format!("resource-{index}"),
                name: "x".repeat(2048),
                status: Some(RedfishStatus {
                    state: Some("Enabled".to_string()),
                    health: Some("OK".to_string()),
                    health_rollup: None,
                    conditions: None,
                }),
            })
            .collect();
        let event = CollectorEvent::ResourceStatus(Box::new(ResourceStatusReport {
            resource_type: RedfishResourceType::Firmware,
            resources,
        }));

        let request = super::build_export_request(
            &[(test_context(), event)],
            EXPORT_NANOS,
            false,
            TARGET_LIMIT,
        );

        assert!(request.encoded_len() <= TARGET_LIMIT);
        let record = &request.resource_logs[0].scope_logs[0].log_records[0];
        let body: serde_json::Value =
            serde_json::from_str(body_value(record).expect("JSON body")).expect("valid JSON");
        assert!(
            body["resourcesDropped"]
                .as_u64()
                .is_some_and(|dropped| dropped > 0)
        );
    }

    #[test]
    fn resource_status_report_limits_conditions_across_all_resources() {
        let resource_type = RedfishResourceType::Firmware;
        let resources = ["first", "second"]
            .into_iter()
            .map(|id| ResourceStatusInfo {
                id: id.to_string(),
                name: id.to_string(),
                status: Some(RedfishStatus {
                    state: Some("Enabled".to_string()),
                    health: Some("OK".to_string()),
                    health_rollup: None,
                    conditions: Some(
                        (0..MAX_SERIALIZED_RESOURCE_CONDITIONS)
                            .map(|index| RedfishCondition {
                                timestamp: None,
                                message_id: format!("{id}-{index}"),
                                severity: Some("OK".to_string()),
                                condition_type: None,
                            })
                            .collect(),
                    ),
                }),
            })
            .collect();
        let body = resource_status_body(
            &ResourceStatusReport {
                resource_type,
                resources,
            },
            MAX_SERIALIZED_RESOURCE_STATUS_BODY_BYTES,
        );
        let body: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");

        assert_eq!(
            body["resources"][0]["status"]["conditions"]
                .as_array()
                .map(Vec::len),
            Some(MAX_SERIALIZED_RESOURCE_CONDITIONS)
        );
        assert_eq!(
            body["resources"][1]["status"]["conditions"]
                .as_array()
                .map(Vec::len),
            Some(0)
        );
        assert_eq!(
            body["resources"][1]["status"]["conditionsDropped"],
            MAX_SERIALIZED_RESOURCE_CONDITIONS
        );
        assert_eq!(body["resourcesDropped"], 0);
    }

    #[test]
    fn resource_status_report_prioritizes_critical_conditions_across_resources() {
        let conditions = (0..MAX_SERIALIZED_RESOURCE_CONDITIONS)
            .map(|index| RedfishCondition {
                timestamp: None,
                message_id: format!("warning-{index}"),
                severity: Some("Warning".to_string()),
                condition_type: None,
            })
            .collect();
        let resources = vec![
            ResourceStatusInfo {
                id: "first".to_string(),
                name: "First".to_string(),
                status: Some(RedfishStatus {
                    state: None,
                    health: None,
                    health_rollup: None,
                    conditions: Some(conditions),
                }),
            },
            ResourceStatusInfo {
                id: "later".to_string(),
                name: "Later".to_string(),
                status: Some(RedfishStatus {
                    state: None,
                    health: None,
                    health_rollup: None,
                    conditions: Some(vec![RedfishCondition {
                        timestamp: None,
                        message_id: "critical-later".to_string(),
                        severity: Some("Critical".to_string()),
                        condition_type: None,
                    }]),
                }),
            },
        ];

        let body = resource_status_body(
            &ResourceStatusReport {
                resource_type: RedfishResourceType::Firmware,
                resources,
            },
            MAX_SERIALIZED_RESOURCE_STATUS_BODY_BYTES,
        );
        let body: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");

        assert_eq!(
            body["resources"][0]["status"]["conditions"]
                .as_array()
                .map(Vec::len),
            Some(MAX_SERIALIZED_RESOURCE_CONDITIONS - 1)
        );
        assert_eq!(
            body["resources"][1]["status"]["conditions"][0]["messageId"],
            "critical-later"
        );
    }

    #[test]
    fn resource_status_report_keeps_a_partial_condition_set_when_that_is_all_that_fits() {
        let resource = ResourceStatusInfo {
            id: "resource".to_string(),
            name: "Resource".to_string(),
            status: Some(RedfishStatus {
                state: Some("Enabled".to_string()),
                health: Some("OK".to_string()),
                health_rollup: None,
                conditions: Some(
                    (0..10)
                        .map(|index| RedfishCondition {
                            timestamp: None,
                            message_id: format!("condition-{index}-{}", "x".repeat(100)),
                            severity: Some("OK".to_string()),
                            condition_type: None,
                        })
                        .collect(),
                ),
            }),
        };
        let report = ResourceStatusReport {
            resource_type: RedfishResourceType::Firmware,
            resources: vec![resource],
        };
        let (base_detail, _) = resource_status_body_resource(&report.resources[0], &[], 0);
        let base_size = serde_json::to_string(&base_detail)
            .expect("serializable base detail")
            .len()
            + RESOURCE_STATUS_BODY_FIXED_OVERHEAD;
        let full_size =
            resource_status_body(&report, MAX_SERIALIZED_RESOURCE_STATUS_BODY_BYTES).len();
        let budget = base_size + (full_size - base_size) / 2;

        let body = resource_status_body(&report, budget);
        let body_json: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
        let included = body_json["resources"][0]["status"]["conditions"]
            .as_array()
            .map(Vec::len)
            .expect("conditions array");

        assert!(body.len() <= budget);
        assert!(included > 0);
        assert!(included < 10);
    }

    #[test]
    fn unspecified_log_severity_remains_unspecified_in_otlp() {
        let log = CollectorEvent::Log(Box::new(LogRecord {
            body: "severity unavailable".to_string(),
            severity: LogSeverity::Unspecified,
            attributes: Vec::new(),
            diagnostic_record: None,
        }));

        let request = build_export_request(&[(test_context(), log)], EXPORT_NANOS, false);
        let record = &request.resource_logs[0].scope_logs[0].log_records[0];

        assert_eq!(record.severity_text, "UNSPECIFIED");
        assert_eq!(record.severity_number, SeverityNumber::Unspecified as i32);
    }

    #[test]
    fn empty_log_body_is_exported_as_empty_string() {
        let log = CollectorEvent::Log(Box::new(LogRecord {
            body: String::new(),
            severity: LogSeverity::Fatal,
            attributes: Vec::new(),
            diagnostic_record: None,
        }));

        let request = build_export_request(&[(test_context(), log)], EXPORT_NANOS, false);
        let record = &request.resource_logs[0].scope_logs[0].log_records[0];

        assert_eq!(record.severity_text, "FATAL");
        assert_eq!(record.severity_number, SeverityNumber::Fatal as i32);
        assert_eq!(
            record.body.as_ref().and_then(|body| body.value.as_ref()),
            Some(&any_value::Value::StringValue(String::new()))
        );
    }

    /// Verifies OTLP conversion preserves an already-emitted diagnostic log.
    #[test]
    fn diagnostic_log_event_preserves_diagnostic_body_and_attributes() {
        let ctx = test_context();
        let body = concat!(
            r#"{"message":"parent message","#,
            r#""diagnostic_data":"opaque-base64-payload","#,
            r#""diagnostic_attributes":["#,
            r#"{"key":"redfish.diagnostic_data.type","value":"cper"},"#,
            r#"{"key":"redfish.parent.log_entry_id","value":"42"}]}"#
        );

        let log = CollectorEvent::Log(Box::new(LogRecord {
            body: body.to_string(),
            severity: LogSeverity::Warn,
            attributes: vec![
                (
                    Cow::Borrowed("redfish.diagnostic_data.type"),
                    "cper".to_string(),
                ),
                (
                    Cow::Borrowed("redfish.parent.log_entry_id"),
                    "42".to_string(),
                ),
            ],
            diagnostic_record: None,
        }));

        let request = build_export_request(&[(ctx, log)], EXPORT_NANOS, false);

        let records = &request.resource_logs[0].scope_logs[0].log_records;
        let record = &records[0];

        assert_eq!(body_value(record), Some(body));
        assert_eq!(
            attr_value(&record.attributes, "redfish.diagnostic_data.type"),
            Some("cper")
        );
        assert_eq!(
            attr_value(&record.attributes, "redfish.parent.log_entry_id"),
            Some("42")
        );
    }

    #[test]
    fn metric_events_are_filtered_out() {
        let ctx = test_context();
        let batch = vec![
            (ctx.clone(), CollectorEvent::MetricCollectionStart),
            (ctx, CollectorEvent::MetricCollectionEnd),
        ];
        let request = build_export_request(&batch, EXPORT_NANOS, false);
        assert!(request.resource_logs.is_empty());
    }

    #[test]
    fn health_report_attribute_keys_are_stable() {
        assert_eq!(
            [
                HEALTH_REPORT_SCHEMA_VERSION_KEY,
                HEALTH_REPORT_SOURCE_KEY,
                HEALTH_REPORT_TARGET_KEY,
                HEALTH_REPORT_OBSERVED_AT_KEY,
                HEALTH_REPORT_SUCCESS_COUNT_KEY,
                HEALTH_REPORT_ALERT_COUNT_KEY,
                HEALTH_REPORT_SUCCESSES_KEY,
                HEALTH_REPORT_SUCCESS_PROBE_ID_KEY,
                HEALTH_REPORT_SUCCESS_TARGET_KEY,
            ],
            [
                "health_report.schema_version",
                "health_report.source",
                "health_report.target",
                "health_report.observed_at",
                "health_report.success_count",
                "health_report.alert_count",
                "health_report.successes",
                "probe_id",
                "target",
            ]
        );
    }

    fn sensor_alert() -> HealthReportAlert {
        HealthReportAlert {
            attribution: None,
            probe_id: Probe::Sensor,
            target: Some("Temp1".to_string()),
            message: "critical".to_string(),
            classifications: vec![Classification::SensorCritical],
        }
    }

    fn health_report_record(
        alerts: Vec<HealthReportAlert>,
        include_alert_details: bool,
    ) -> OtlpLogRecord {
        let report = CollectorEvent::HealthReport(
            HealthReport {
                source: ReportSource::BmcSensors,
                target: None,
                observed_at: None,
                successes: vec![],
                alerts,
            }
            .into(),
        );

        let request = build_export_request(
            &[(test_context(), report)],
            EXPORT_NANOS,
            include_alert_details,
        );

        request.resource_logs[0].scope_logs[0].log_records[0].clone()
    }

    fn alert_details(record: &OtlpLogRecord) -> Vec<serde_json::Value> {
        let json = attr_value(&record.attributes, "health_report.alerts")
            .expect("alert details attribute");

        serde_json::from_str::<serde_json::Value>(json)
            .expect("alert details parse as JSON")
            .as_array()
            .expect("alert details are a JSON array")
            .clone()
    }

    #[test]
    fn health_report_converts_with_alert_severity() {
        let record = health_report_record(vec![sensor_alert()], false);

        assert_eq!(record.severity_text, "WARN");
    }

    /// Sensor placement rides on both the success kvlist and the alert JSON,
    /// and only the fields the sensor carried appear.
    #[test]
    fn sensor_attribution_is_carried_on_successes_and_alerts() {
        let attribution = Some(SensorAttribution {
            powersupply_id: Some("PSU0".to_string()),
            physical_context: None,
        });
        let report = CollectorEvent::HealthReport(
            HealthReport {
                source: ReportSource::BmcSensors,
                target: Some(HealthReportTarget::PowerShelf),
                observed_at: None,
                successes: vec![HealthReportSuccess {
                    attribution: attribution.clone(),
                    probe_id: Probe::Sensor,
                    target: Some("PSU0_Temp".to_string()),
                }],
                alerts: vec![HealthReportAlert {
                    attribution,
                    probe_id: Probe::Sensor,
                    target: Some("PSU0_Power".to_string()),
                    message: "critical".to_string(),
                    classifications: vec![Classification::SensorCritical],
                }],
            }
            .into(),
        );

        let request = build_export_request(&[(test_context(), report)], EXPORT_NANOS, true);
        let record = &request.resource_logs[0].scope_logs[0].log_records[0];
        let attrs = record.attributes.as_slice();

        let successes =
            attr_array_value(attrs, HEALTH_REPORT_SUCCESSES_KEY).expect("success array");
        let success = any_kvlist_value(&successes[0]).expect("structured success");
        assert_eq!(
            attr_value(success, HEALTH_REPORT_POWERSUPPLY_ID_KEY),
            Some("PSU0")
        );
        assert_eq!(
            attr_value(success, HEALTH_REPORT_PHYSICAL_CONTEXT_KEY),
            None
        );

        let alert = &alert_details(record)[0];
        assert_eq!(alert["powersupply_id"], "PSU0");
        assert!(alert.get("physical_context").is_none());
    }

    /// Guards the per-target policy: scalar evidence remains available while
    /// free-form alert detail stays absent when the flag is disabled.
    #[test]
    fn health_report_omits_alert_details_when_disabled() {
        let record = health_report_record(vec![sensor_alert()], false);

        assert_eq!(
            attr_value(&record.attributes, "event.type"),
            Some("health_report")
        );
        assert_eq!(
            attr_value(&record.attributes, HEALTH_REPORT_SCHEMA_VERSION_KEY),
            Some("v1")
        );
        assert_eq!(
            attr_int_value(&record.attributes, HEALTH_REPORT_ALERT_COUNT_KEY),
            Some(1)
        );
        assert_eq!(attr_value(&record.attributes, "health_report.alerts"), None);
        assert_eq!(
            attr_int_value(&record.attributes, "health_report.alerts.dropped"),
            None
        );
    }

    #[test]
    fn health_report_serializes_alert_details_when_enabled() {
        let alerts = vec![
            HealthReportAlert {
                attribution: None,
                probe_id: Probe::LeakDetection,
                target: Some(
                    "/redfish/v1/Chassis/BMC_0/ThermalSubsystem/LeakDetection/LeakDetectors/1"
                        .to_string(),
                ),
                message: "Leak detected: 2 detector alerts reached threshold 1".to_string(),
                classifications: vec![
                    Classification::TrayLeak,
                    Classification::SensorCritical,
                    Classification::PreventAllocations,
                ],
            },
            sensor_alert(),
        ];

        let record = health_report_record(alerts, true);

        // The body, severity, and event.type stay as they are without the flag.
        assert_eq!(record.severity_text, "WARN");
        assert_eq!(record.severity_number, SeverityNumber::Warn as i32);
        assert_eq!(
            body_value(&record),
            Some("health report: 2 alerts, 0 ok (source: BmcSensors)")
        );
        assert_eq!(
            attr_value(&record.attributes, "event.type"),
            Some("health_report")
        );

        let details = alert_details(&record);

        assert_eq!(details.len(), 2);
        assert_eq!(details[0]["probe_id"], "BmcLeakDetection");
        assert_eq!(
            details[0]["target"],
            "/redfish/v1/Chassis/BMC_0/ThermalSubsystem/LeakDetection/LeakDetectors/1"
        );
        assert_eq!(
            details[0]["message"],
            "Leak detected: 2 detector alerts reached threshold 1"
        );
        assert_eq!(
            details[0]["classifications"],
            serde_json::json!(["TrayLeak", "SensorCritical", "PreventAllocations"])
        );

        assert_eq!(details[1]["probe_id"], "BmcSensor");
        assert_eq!(details[1]["target"], "Temp1");
        assert_eq!(details[1]["message"], "critical");
        assert_eq!(
            details[1]["classifications"],
            serde_json::json!(["SensorCritical"])
        );

        assert_eq!(
            attr_int_value(&record.attributes, "health_report.alerts.dropped"),
            None
        );
    }

    #[test]
    fn health_report_without_alerts_omits_alert_details() {
        let record = health_report_record(vec![], true);

        assert_eq!(attr_value(&record.attributes, "health_report.alerts"), None);
        assert_eq!(
            attr_int_value(&record.attributes, HEALTH_REPORT_ALERT_COUNT_KEY),
            Some(0)
        );
    }

    #[test]
    fn health_report_alert_details_omit_absent_target() {
        let alert = HealthReportAlert {
            attribution: None,
            target: None,
            ..sensor_alert()
        };

        let record = health_report_record(vec![alert], true);
        let details = alert_details(&record);

        assert_eq!(details.len(), 1);
        assert!(details[0].get("target").is_none());
        assert_eq!(details[0]["probe_id"], "BmcSensor");
    }

    /// A fully degraded endpoint reports an alert per sensor; the attribute is
    /// capped so one endpoint cannot push the export past the receive limit.
    #[test]
    fn health_report_alert_details_are_capped() {
        let alerts = (0..MAX_SERIALIZED_ALERTS + 3)
            .map(|index| HealthReportAlert {
                attribution: None,
                target: Some(format!("Temp{index}")),
                ..sensor_alert()
            })
            .collect();

        let record = health_report_record(alerts, true);
        let details = alert_details(&record);

        assert_eq!(details.len(), MAX_SERIALIZED_ALERTS);
        assert_eq!(details[0]["target"], "Temp0");
        assert_eq!(
            attr_int_value(&record.attributes, "health_report.alerts.dropped"),
            Some(3)
        );
    }

    #[test]
    fn health_report_converts_with_structured_evidence() {
        let ctx = test_context();
        let observed_at = Utc
            .with_ymd_and_hms(2026, 7, 31, 12, 34, 56)
            .single()
            .expect("valid timestamp");
        let report = CollectorEvent::HealthReport(
            HealthReport {
                source: ReportSource::NvueLeakage,
                target: Some(HealthReportTarget::Switch),
                observed_at: Some(observed_at),
                successes: vec![HealthReportSuccess {
                    attribution: None,
                    probe_id: Probe::NvueLeakage,
                    target: Some("LEAK1".to_string()),
                }],
                alerts: vec![HealthReportAlert {
                    attribution: None,
                    probe_id: Probe::NvueLeakage,
                    target: Some("LEAK2".to_string()),
                    message: "NVUE leakage sensor LEAK2 reports leak".to_string(),
                    classifications: vec![Classification::Leak, Classification::SensorFailure],
                }],
            }
            .into(),
        );

        let request = build_export_request(&[(ctx, report)], EXPORT_NANOS, true);
        let records = &request.resource_logs[0].scope_logs[0].log_records;
        let record = &records[0];
        let attrs = record.attributes.as_slice();

        assert_eq!(record.severity_text, "WARN");
        assert_eq!(
            body_value(record),
            Some("health report: 1 alerts, 1 ok (source: NvueLeakage)")
        );
        assert_eq!(attr_value(attrs, "event.type"), Some("health_report"));
        assert_eq!(
            record.time_unix_nano,
            u64::try_from(
                observed_at
                    .timestamp_nanos_opt()
                    .expect("timestamp has nanoseconds")
            )
            .expect("timestamp is after the Unix epoch")
        );
        assert_eq!(
            attr_value(attrs, HEALTH_REPORT_SCHEMA_VERSION_KEY),
            Some("v1")
        );
        assert_eq!(
            attr_value(attrs, HEALTH_REPORT_SOURCE_KEY),
            Some("nvue-leakage")
        );
        assert_eq!(attr_value(attrs, HEALTH_REPORT_TARGET_KEY), Some("switch"));
        assert_eq!(
            attr_value(attrs, HEALTH_REPORT_OBSERVED_AT_KEY),
            Some("2026-07-31T12:34:56.000000000Z")
        );
        assert_eq!(
            attr_int_value(attrs, HEALTH_REPORT_SUCCESS_COUNT_KEY),
            Some(1)
        );
        assert_eq!(
            attr_int_value(attrs, HEALTH_REPORT_ALERT_COUNT_KEY),
            Some(1)
        );

        let successes =
            attr_array_value(attrs, HEALTH_REPORT_SUCCESSES_KEY).expect("success array");
        let success = any_kvlist_value(&successes[0]).expect("structured success");
        assert_eq!(
            attr_value(success, HEALTH_REPORT_SUCCESS_PROBE_ID_KEY),
            Some("NvueLeakage")
        );
        assert_eq!(
            attr_value(success, HEALTH_REPORT_SUCCESS_TARGET_KEY),
            Some("LEAK1")
        );

        let alerts = alert_details(record);
        let alert = &alerts[0];
        assert_eq!(alert["probe_id"], "NvueLeakage");
        assert_eq!(alert["target"], "LEAK2");
        assert_eq!(alert["message"], "NVUE leakage sensor LEAK2 reports leak");
        assert_eq!(
            alert["classifications"],
            serde_json::json!(["Leak", "SensorFailure"])
        );
        assert!(alert.get("powersupply_id").is_none());
        assert_eq!(attr_value(success, HEALTH_REPORT_POWERSUPPLY_ID_KEY), None);
        assert_eq!(attr_int_value(attrs, "health_report.alerts.dropped"), None);
    }

    /// Export timestamp handed to `convert_event` so timestamp expectations stay
    /// independent of the wall clock.
    const EXPORT_NANOS: u64 = 1_784_500_000_000_000_000;

    #[derive(Debug, PartialEq)]
    struct RecordTimestamps {
        time_unix_nano: u64,
        observed_time_unix_nano: u64,
    }

    fn health_report_timestamps(observed_at: Option<chrono::DateTime<Utc>>) -> RecordTimestamps {
        let event = CollectorEvent::HealthReport(
            HealthReport {
                source: ReportSource::BmcSensors,
                target: Some(HealthReportTarget::Machine),
                observed_at,
                successes: vec![HealthReportSuccess {
                    attribution: None,
                    probe_id: Probe::Sensor,
                    target: Some("Temp1".to_string()),
                }],
                alerts: vec![],
            }
            .into(),
        );
        let record = convert_event(
            &event,
            EXPORT_NANOS,
            false,
            MAX_SERIALIZED_RESOURCE_STATUS_BODY_BYTES,
        )
        .expect("health report converts");

        RecordTimestamps {
            time_unix_nano: record.time_unix_nano,
            observed_time_unix_nano: record.observed_time_unix_nano,
        }
    }

    #[test]
    fn health_report_event_time_prefers_the_observation_time() {
        let observed_at = Utc
            .with_ymd_and_hms(2026, 7, 31, 12, 34, 56)
            .single()
            .expect("valid timestamp");
        let observed_nanos = u64::try_from(
            observed_at
                .timestamp_nanos_opt()
                .expect("timestamp has nanoseconds"),
        )
        .expect("timestamp is after the Unix epoch");

        value_scenarios!(health_report_timestamps:
            "observation time present" {
                Some(observed_at) => RecordTimestamps {
                    time_unix_nano: observed_nanos,
                    observed_time_unix_nano: EXPORT_NANOS,
                },
            }

            "observation time absent" {
                None => RecordTimestamps {
                    time_unix_nano: EXPORT_NANOS,
                    observed_time_unix_nano: EXPORT_NANOS,
                },
            }

            "observation time before the Unix epoch" {
                Utc.with_ymd_and_hms(1969, 12, 31, 23, 59, 59).single() => RecordTimestamps {
                    time_unix_nano: EXPORT_NANOS,
                    observed_time_unix_nano: EXPORT_NANOS,
                },
            }
        );
    }

    #[test]
    fn events_grouped_by_endpoint() {
        let ctx1 = EventContext {
            endpoint_key: "endpoint-a".to_string(),
            addr: BmcAddr {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                port: Some(443),
                mac: Some(MacAddress::from_str("42:9e:b1:bd:9d:dd").expect("valid mac")),
            },
            collector_type: "test",
            metadata: None,
            rack_id: None,
            labels: Default::default(),
        };
        let ctx2 = EventContext {
            endpoint_key: "endpoint-b".to_string(),
            ..ctx1.clone()
        };

        let log = |ctx| {
            (
                ctx,
                CollectorEvent::Log(Box::new(LogRecord {
                    body: "x".to_string(),
                    severity: LogSeverity::Info,
                    attributes: vec![],
                    diagnostic_record: None,
                })),
            )
        };

        let batch = vec![log(ctx1.clone()), log(ctx2), log(ctx1)];
        let request = build_export_request(&batch, EXPORT_NANOS, false);

        assert_eq!(request.resource_logs.len(), 2);
        let total_records: usize = request
            .resource_logs
            .iter()
            .flat_map(|rl| &rl.scope_logs)
            .map(|sl| sl.log_records.len())
            .sum();
        assert_eq!(total_records, 3);
    }

    #[test]
    fn metric_resources_are_grouped_by_endpoint_and_collector() {
        let base_ctx = test_context();
        let rest_ctx = EventContext {
            collector_type: "nvue_rest",
            ..base_ctx.clone()
        };
        let gnmi_ctx = EventContext {
            collector_type: "nvue_gnmi",
            ..base_ctx
        };
        let sample = |name: &str| MetricSample {
            semantics: crate::sink::MetricSemantics::Gauge,
            key: "status:swp1".to_string(),
            name: name.to_string(),
            metric_type: "interface_oper_status".to_string(),
            unit: "state".to_string(),
            value: 1.0,
            labels: vec![(Cow::Borrowed("interface_name"), "swp1".to_string())],
            context: None,
        };

        let request = build_metrics_export_request(
            &[
                (rest_ctx, sample("nvue_rest")),
                (gnmi_ctx, sample("nvue_gnmi")),
            ],
            EXPORT_NANOS,
            "carbide_hardware_health",
        );

        let collector_types: std::collections::HashSet<_> = request
            .resource_metrics
            .iter()
            .filter_map(|resource_metrics| resource_metrics.resource.as_ref())
            .filter_map(|resource| attr_value(&resource.attributes, "collector_type"))
            .collect();

        assert_eq!(request.resource_metrics.len(), 2);
        assert!(collector_types.contains("nvue_rest"));
        assert!(collector_types.contains("nvue_gnmi"));
    }

    #[test]
    fn metric_points_share_descriptors_only_within_their_resource() {
        let first = test_context();

        let second = EventContext {
            endpoint_key: "other-endpoint".to_string(),
            ..first.clone()
        };

        let sample = |metric_type: &str, unit: &str, interface: &str, value: f64| MetricSample {
            semantics: crate::sink::MetricSemantics::Gauge,
            key: interface.to_string(),
            name: "nvue_gnmi".to_string(),
            metric_type: metric_type.to_string(),
            unit: unit.to_string(),
            value,
            labels: vec![(Cow::Borrowed("interface_name"), interface.to_string())],
            context: None,
        };
        let counter = |interface, value, start_time| MetricSample {
            semantics: MetricSemantics::CumulativeCounter {
                description: "Number of packets reported by the interface",
                start_time,
            },
            ..sample("packets", "count", interface, value)
        };

        let batch = [
            (first.clone(), sample("status", "state", "swp1", 1.0)),
            (first.clone(), sample("power", "watts", "swp1", 10.0)),
            (
                first.clone(),
                MetricSample {
                    name: "other_source".to_string(),
                    ..sample("power", "watts", "swp1", 20.0)
                },
            ),
            (first.clone(), sample("power", "kilowatts", "swp1", 0.01)),
            (first.clone(), sample("status", "state", "swp2", 0.0)),
            (second, sample("status", "state", "swp3", 3.0)),
            (
                first.clone(),
                counter(
                    "swp1",
                    10.0,
                    Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(100)),
                ),
            ),
            (first.clone(), counter("swp3", -1.0, None)),
            (first.clone(), counter("swp2", 0.0, None)),
            (
                first.clone(),
                MetricSample {
                    semantics: MetricSemantics::CumulativeCounter {
                        description: "Number of errors reported by the interface",
                        start_time: None,
                    },
                    ..sample("errors", "count", "swp1", 2.0)
                },
            ),
            (first, sample("status", "state", "swp4", -0.0)),
        ];

        let request = build_metrics_export_request(&batch, EXPORT_NANOS, "health");

        assert_eq!(request.resource_metrics.len(), 2);

        let first_resource = request
            .resource_metrics
            .iter()
            .find(|resource| {
                resource.resource.as_ref().is_some_and(|resource| {
                    attr_value(&resource.attributes, "bmc_endpoint") == Some("42:9e:b1:bd:9d:dd")
                })
            })
            .expect("first endpoint resource");

        let metrics = &first_resource.scope_metrics[0].metrics;

        assert_eq!(metrics.len(), 8);

        let power_descriptor = |name: &str| {
            let metric = metrics
                .iter()
                .find(|metric| metric.name == name)
                .unwrap_or_else(|| panic!("missing power descriptor {name}"));
            let Some(metric::Data::Gauge(gauge)) = &metric.data else {
                panic!("power metric must be a gauge");
            };
            let values: Vec<_> = gauge.data_points.iter().map(|point| point.value).collect();

            (metric.unit.as_str(), metric.description.as_str(), values)
        };

        value_scenarios!(run = power_descriptor;
            "original descriptor" {
                "health_nvue_gnmi_power_watts" => (
                    "watts", "", vec![Some(number_data_point::Value::AsDouble(10.0))]
                )
            }
            "only the descriptor name differs" {
                "health_other_source_power_watts" => (
                    "watts", "", vec![Some(number_data_point::Value::AsDouble(20.0))]
                )
            }
            "only the descriptor unit differs" {
                "health_nvue_gnmi_power_kilowatts" => (
                    "kilowatts", "", vec![Some(number_data_point::Value::AsDouble(0.01))]
                )
            }
        );

        for (name, description) in [
            ("health_nvue_gnmi_errors_count", ""),
            (
                "health_nvue_gnmi_errors_count_total",
                "Number of errors reported by the interface",
            ),
        ] {
            let metric = metrics
                .iter()
                .find(|metric| metric.name == name)
                .expect("errors metric");
            assert_eq!(metric.description, description);
        }

        let status = metrics
            .iter()
            .find(|metric| metric.name == "health_nvue_gnmi_status_state")
            .expect("status metric");

        let metric::Data::Gauge(gauge) = status.data.as_ref().expect("gauge data") else {
            panic!("status metric must be a gauge");
        };

        let points: Vec<_> = gauge
            .data_points
            .iter()
            .map(|point| {
                let value = match point.value.as_ref().expect("point value") {
                    number_data_point::Value::AsDouble(value) => value.to_bits(),
                    _ => panic!("point must contain a double"),
                };

                (
                    attr_value(&point.attributes, "interface_name"),
                    value,
                    point.time_unix_nano,
                )
            })
            .collect();

        assert_eq!(
            points,
            [
                (Some("swp1"), 1.0f64.to_bits(), EXPORT_NANOS),
                (Some("swp2"), 0.0f64.to_bits(), EXPORT_NANOS),
                (Some("swp4"), (-0.0f64).to_bits(), EXPORT_NANOS),
            ]
        );

        let counter = metrics
            .iter()
            .find(|metric| metric.name == "health_nvue_gnmi_packets_count_total")
            .expect("counter metric");
        let Some(metric::Data::Sum(sum)) = &counter.data else {
            panic!("counter metric must be a Sum");
        };

        assert_eq!(counter.unit, "count");
        assert_eq!(
            counter.description,
            "Number of packets reported by the interface"
        );
        assert_eq!(
            sum.aggregation_temporality,
            AggregationTemporality::Cumulative as i32
        );
        assert!(sum.is_monotonic);

        let points: Vec<_> = sum
            .data_points
            .iter()
            .map(|point| {
                (
                    attr_value(&point.attributes, "interface_name"),
                    point.value,
                    point.start_time_unix_nano,
                    point.time_unix_nano,
                )
            })
            .collect();

        assert_eq!(
            points,
            [
                (
                    Some("swp1"),
                    Some(number_data_point::Value::AsDouble(10.0)),
                    100,
                    EXPORT_NANOS
                ),
                (
                    Some("swp2"),
                    Some(number_data_point::Value::AsDouble(0.0)),
                    0,
                    EXPORT_NANOS
                ),
            ]
        );

        let legacy = metrics
            .iter()
            .find(|metric| metric.name == "health_nvue_gnmi_packets_count")
            .expect("legacy counter gauge");
        let Some(metric::Data::Gauge(gauge)) = &legacy.data else {
            panic!("legacy metric must remain a Gauge");
        };

        assert_eq!(legacy.description, "");
        assert_eq!(gauge.data_points.len(), 3);
        for (point, (interface, value)) in
            gauge
                .data_points
                .iter()
                .zip([("swp1", 10.0), ("swp3", -1.0), ("swp2", 0.0)])
        {
            assert_eq!(
                attr_value(&point.attributes, "interface_name"),
                Some(interface)
            );
            assert_eq!(point.value, Some(number_data_point::Value::AsDouble(value)));
            assert_eq!(point.time_unix_nano, EXPORT_NANOS);
            assert_eq!(point.start_time_unix_nano, 0);
        }
        for (gauge_point, sum_point) in [&gauge.data_points[0], &gauge.data_points[2]]
            .into_iter()
            .zip(&sum.data_points)
        {
            assert_eq!(gauge_point.attributes, sum_point.attributes);
        }

        let second_resource = request
            .resource_metrics
            .iter()
            .find(|resource| {
                resource.resource.as_ref().is_some_and(|resource| {
                    attr_value(&resource.attributes, "bmc_endpoint") == Some("other-endpoint")
                })
            })
            .expect("second endpoint resource");

        let second_metrics = &second_resource.scope_metrics[0].metrics;

        assert_eq!(second_metrics.len(), 1);

        let metric::Data::Gauge(gauge) = second_metrics[0].data.as_ref().expect("gauge data")
        else {
            panic!("second resource metric must be a gauge");
        };

        assert_eq!(gauge.data_points.len(), 1);

        assert_eq!(
            attr_value(&gauge.data_points[0].attributes, "interface_name"),
            Some("swp3")
        );
    }

    #[test]
    fn metric_export_name_uses_full_prometheus_series_name() {
        let ctx = test_context();
        let sample = MetricSample {
            semantics: crate::sink::MetricSemantics::Gauge,
            key: "asic0/oper_status".to_string(),
            name: "nvue_gnmi".to_string(),
            metric_type: "interface_oper_status".to_string(),
            unit: "state".to_string(),
            value: 1.0,
            labels: vec![(Cow::Borrowed("path"), "/system/state".to_string())],
            context: None,
        };

        let request =
            build_metrics_export_request(&[(ctx, sample)], EXPORT_NANOS, "carbide_hardware_health");
        let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;

        assert_eq!(metrics.len(), 1);
        assert_eq!(
            metrics[0].name,
            "carbide_hardware_health_nvue_gnmi_interface_oper_status_state"
        );
        assert_eq!(metrics[0].unit, "state");
    }

    #[test]
    fn invalid_counter_values_keep_only_the_legacy_gauge() {
        let exported_value = |value| {
            let sample = MetricSample {
                semantics: MetricSemantics::CumulativeCounter {
                    description: "Number of packets reported by the interface",
                    start_time: None,
                },
                key: "swp1/packets".to_string(),
                name: "nvue_gnmi".to_string(),
                metric_type: "packets".to_string(),
                unit: "count".to_string(),
                value,
                labels: vec![],
                context: None,
            };
            let request =
                build_metrics_export_request(&[(test_context(), sample)], EXPORT_NANOS, "health");
            let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;

            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics[0].name, "health_nvue_gnmi_packets_count");
            let Some(metric::Data::Gauge(gauge)) = &metrics[0].data else {
                panic!("legacy metric must remain a Gauge");
            };
            let Some(number_data_point::Value::AsDouble(actual)) = gauge.data_points[0].value
            else {
                panic!("gauge must retain its floating-point value");
            };

            actual.to_bits()
        };

        value_scenarios!(run = exported_value;
            "negative total" { -1.0 => (-1.0_f64).to_bits() }
            "non-finite total" { f64::NAN => f64::NAN.to_bits() }
            "infinite total" { f64::INFINITY => f64::INFINITY.to_bits() }
        );
    }

    #[test]
    fn counter_start_times_must_fit_the_observation_interval() {
        let exported_start = |start_time| {
            let sample = MetricSample {
                semantics: MetricSemantics::CumulativeCounter {
                    description: "Number of correctable ECC errors over the memory lifetime",
                    start_time: Some(start_time),
                },
                key: "memory1/errors".to_string(),
                name: "hw_metric".to_string(),
                metric_type: "lifetime_correctable_ecc_errors".to_string(),
                unit: "count".to_string(),
                value: 10.0,
                labels: vec![],
                context: None,
            };
            let request =
                build_metrics_export_request(&[(test_context(), sample)], EXPORT_NANOS, "health");
            let counter = request.resource_metrics[0].scope_metrics[0]
                .metrics
                .iter()
                .find(|metric| metric.name.ends_with("_total"))
                .expect("counter alias");
            let Some(metric::Data::Sum(sum)) = &counter.data else {
                panic!("counter must be a Sum");
            };

            assert_eq!(
                sum.data_points[0].value,
                Some(number_data_point::Value::AsDouble(10.0)),
            );
            sum.data_points[0].start_time_unix_nano
        };

        value_scenarios!(run = exported_start;
            "before Unix epoch" {
                SystemTime::UNIX_EPOCH - Duration::from_secs(1) => 0
            }
            "overflows Unix nanoseconds" {
                SystemTime::UNIX_EPOCH + Duration::from_nanos(u64::MAX)
                    + Duration::from_nanos(2) => 0
            }
            "starts at observation" {
                SystemTime::UNIX_EPOCH + Duration::from_nanos(EXPORT_NANOS) => EXPORT_NANOS
            }
            "starts after observation" {
                SystemTime::UNIX_EPOCH + Duration::from_nanos(EXPORT_NANOS)
                    + Duration::from_nanos(1) => 0
            }
        );
    }

    /// Points grouped under one endpoint key each carry the labels of their
    /// own context, not those of the first point in the group.
    #[test]
    fn each_point_carries_its_own_contexts_labels() {
        let context = |team: &str| EventContext {
            endpoint_key: "11:22:33:44:55:66".to_string(),
            addr: BmcAddr {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 1, 1)),
                port: Some(443),
                mac: Some(MacAddress::from_str("11:22:33:44:55:66").expect("valid mac")),
            },
            collector_type: "nvue_gnmi",
            labels: std::collections::BTreeMap::from([("team".to_string(), team.to_string())]),
            metadata: None,
            rack_id: None,
        };
        let sample = |key: &str| MetricSample {
            semantics: crate::sink::MetricSemantics::Gauge,
            key: key.to_string(),
            name: "switch_nmxt".to_string(),
            metric_type: "effective_ber".to_string(),
            unit: "ratio".to_string(),
            value: 0.5,
            labels: vec![],
            context: None,
        };

        let request = build_metrics_export_request(
            &[
                (context("a"), sample("first")),
                (context("b"), sample("second")),
            ],
            EXPORT_NANOS,
            "carbide_hardware_health",
        );
        let metric::Data::Gauge(gauge) = request.resource_metrics[0].scope_metrics[0].metrics[0]
            .data
            .as_ref()
            .expect("metric data")
        else {
            panic!("expected gauge data");
        };
        let teams: Vec<_> = gauge
            .data_points
            .iter()
            .map(|point| attr_value(&point.attributes, "team"))
            .collect();
        assert_eq!(teams, [Some("a"), Some("b")]);
    }

    #[test]
    fn metric_point_preserves_label_order_duplicates_and_empty_values() {
        let mut context = test_context();

        context.labels = std::collections::BTreeMap::from([
            ("sensor".to_string(), "context".to_string()),
            ("team".to_string(), "operations".to_string()),
        ]);

        let sample = MetricSample {
            key: "temperature".to_string(),
            name: "hw".to_string(),
            metric_type: "temperature".to_string(),
            unit: "celsius".to_string(),
            value: 20.0,
            semantics: crate::sink::MetricSemantics::Gauge,
            labels: vec![
                (Cow::Borrowed("sensor"), "first".to_string()),
                (Cow::Owned("sensor".to_string()), "second".to_string()),
                (Cow::Owned("empty.owned".to_string()), String::new()),
            ],
            context: None,
        };

        let request = build_metrics_export_request(&[(context, sample)], EXPORT_NANOS, "health");

        let Some(metric::Data::Gauge(gauge)) =
            &request.resource_metrics[0].scope_metrics[0].metrics[0].data
        else {
            panic!("expected gauge data");
        };

        let attributes = gauge.data_points[0]
            .attributes
            .iter()
            .map(|attribute| {
                let value = attribute
                    .value
                    .as_ref()
                    .and_then(|value| value.value.as_ref());

                let Some(any_value::Value::StringValue(value)) = value else {
                    panic!("expected string attribute");
                };

                (attribute.key.as_str(), value.as_str())
            })
            .collect::<Vec<_>>();

        assert_eq!(
            attributes,
            [
                ("sensor", "first"),
                ("sensor", "second"),
                ("empty.owned", ""),
                ("endpoint_key", "42:9e:b1:bd:9d:dd"),
                ("endpoint_mac", "42:9E:B1:BD:9D:DD"),
                ("endpoint_ip", "10.0.0.1"),
                ("collector_type", "test"),
                ("team", "operations"),
            ]
        );
    }

    /// Switch identity and placement, and custom endpoint labels, ride on
    /// each point under the Prometheus sink's label names, as well as on the
    /// resource, so a backend that keeps resource attributes off the series
    /// still tells switches apart. A label the sample sets itself keeps the
    /// sample's value, also against a name it normalizes to.
    #[test]
    fn switch_identity_is_on_each_point_and_the_resource() {
        let switch_id = test_switch_id("switch-nmxt");
        let switch_id_attr = switch_id.to_string();
        let context = EventContext {
            endpoint_key: "11:22:33:44:55:66".to_string(),
            addr: BmcAddr {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 1, 1)),
                port: Some(443),
                mac: Some(MacAddress::from_str("11:22:33:44:55:66").expect("valid mac")),
            },
            collector_type: "nvue_gnmi",
            labels: std::collections::BTreeMap::from([
                ("site".to_string(), "rno-dev7".to_string()),
                ("team".to_string(), "health".to_string()),
            ]),
            metadata: Some(EndpointMetadata::Switch(SwitchData {
                log_checkpoint_identity: None,
                id: Some(switch_id),
                serial: Some("SN-SWITCH-001".to_string()),
                slot_number: Some(7),
                tray_index: Some(3),
                nvlink_domain_uuid: None,
                endpoint_role: SwitchEndpointRole::Host,
                is_primary: true,
                nmxc_enabled: true,
                nmxt_enabled: true,
            })),
            rack_id: Some(RackId::new("RACK_2")),
        };
        let sample = MetricSample {
            semantics: crate::sink::MetricSemantics::Gauge,
            key: "effective_ber".to_string(),
            name: "switch_nmxt".to_string(),
            metric_type: "effective_ber".to_string(),
            unit: "ratio".to_string(),
            value: 0.5,
            labels: vec![
                (Cow::Borrowed("rack-id"), "from-sample".to_string()),
                (Cow::Borrowed("site"), "from-sample".to_string()),
            ],
            context: None,
        };

        let request = build_metrics_export_request(
            &[(context, sample)],
            EXPORT_NANOS,
            "carbide_hardware_health",
        );
        let resource_metrics = &request.resource_metrics[0];
        let metrics = &resource_metrics.scope_metrics[0].metrics;

        assert_eq!(metrics.len(), 1);
        assert_eq!(
            metrics[0].name,
            "carbide_hardware_health_switch_nmxt_effective_ber_ratio"
        );

        let metric::Data::Gauge(gauge) = metrics[0].data.as_ref().expect("metric data") else {
            panic!("expected gauge data");
        };
        let attrs = &gauge.data_points[0].attributes;
        assert_eq!(
            attr_value(attrs, "switch_id"),
            Some(switch_id_attr.as_str())
        );
        assert_eq!(attr_value(attrs, "serial_number"), Some("SN-SWITCH-001"));
        assert_eq!(attr_value(attrs, "switch_slot_number"), Some("7"));
        assert_eq!(attr_value(attrs, "switch_tray_index"), Some("3"));
        assert_eq!(attr_value(attrs, "endpoint_key"), Some("11:22:33:44:55:66"));
        assert_eq!(attr_value(attrs, "team"), Some("health"), "a custom label");
        let named = |key: &str| attrs.iter().filter(|attr| attr.key == key).count();
        assert_eq!(
            (named("site"), attr_value(attrs, "site")),
            (1, Some("from-sample")),
            "the sample's label wins over a custom label of its name"
        );
        assert_eq!(
            (named("rack_id"), attr_value(attrs, "rack-id")),
            (0, Some("from-sample")),
            "the sample's label wins over an identity label it normalizes to"
        );

        let resource_attrs = &resource_metrics
            .resource
            .as_ref()
            .expect("resource")
            .attributes;
        assert_eq!(
            attr_value(resource_attrs, "switch_serial_number"),
            Some("SN-SWITCH-001")
        );
        assert_eq!(
            attr_value(resource_attrs, "switch_id"),
            Some(switch_id_attr.as_str())
        );
    }
}
