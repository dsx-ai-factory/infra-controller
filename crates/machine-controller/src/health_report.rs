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

use model::health::HealthReportSources;
use model::machine::ManagedHostStateSnapshot;
use model::machine_update_module::{
    AutomaticFirmwareUpdateReference, DPU_FIRMWARE_UPDATE_TARGET, DpuReprovisionInitiator,
    HOST_FW_UPDATE_HEALTH_REPORT_SOURCE, HOST_UPDATE_HEALTH_PROBE_ID,
    HOST_UPDATE_HEALTH_REPORT_SOURCE, ManualDpuReprovisionReference,
};

/// Creates a Health override report that indicates that a host update is in progress
pub fn create_host_update_health_report(
    target: Option<String>,
    message: String,
    for_host_fw: bool,
) -> health_report::HealthReport {
    let source = match for_host_fw {
        false => HOST_UPDATE_HEALTH_REPORT_SOURCE,
        true => HOST_FW_UPDATE_HEALTH_REPORT_SOURCE,
    }
    .to_string();

    health_report::HealthReport {
        source,
        triggered_by: None,
        observed_at: Some(chrono::Utc::now()),
        successes: vec![],
        alerts: vec![health_report::HealthProbeAlert {
            id: HOST_UPDATE_HEALTH_PROBE_ID.clone(),
            target,
            in_alert_since: Some(chrono::Utc::now()),
            message,
            tenant_message: None,
            // While the Machine is in process of being updated, no tenant should be
            // able to acquire the Machine.
            // If the Machine becomes unhealthy during updates (which might happen
            // e.g. due to powering the host down and up), no pages should be triggered
            classifications: vec![
                health_report::HealthAlertClassification::prevent_allocations(),
                health_report::HealthAlertClassification::suppress_external_alerting(),
            ],
        }],
    }
}

pub fn create_host_update_health_report_hostfw() -> health_report::HealthReport {
    create_host_update_health_report(
        Some("HostFirmware".to_string()),
        "Host firmware update".to_string(),
        true,
    )
}

pub fn create_host_update_health_report_dpufw() -> health_report::HealthReport {
    let initiator_host = DpuReprovisionInitiator::Automatic(AutomaticFirmwareUpdateReference {
        // In case of multidpu, DPUs can have different versions.
        from: "".to_string(),
        to: "".to_string(),
    });

    create_host_update_health_report(
        Some(DPU_FIRMWARE_UPDATE_TARGET.to_string()),
        initiator_host.to_string(),
        false,
    )
}

/// Creates the report for the DPU requests that are about to start on a host.
///
/// If an operator made any of them, the alert names that request's initiator and keeps the
/// message of the host-update hold that this report replaces.
///
/// # Arguments
/// * `state` - The host's stored reports and its DPUs' reprovision requests.
pub fn create_host_update_health_report_for_dpu_requests(
    state: &ManagedHostStateSnapshot,
) -> health_report::HealthReport {
    let manual_request = state
        .dpu_snapshots
        .iter()
        .filter_map(|dpu| dpu.reprovision_requested.as_ref())
        .find(|request| !AutomaticFirmwareUpdateReference::is_initiator(&request.initiator));
    match manual_request {
        Some(request) => create_manual_dpu_health_report(
            &state.host_snapshot.health_reports,
            request.initiator.clone(),
        ),
        None => create_host_update_health_report_dpufw(),
    }
}

fn create_manual_dpu_health_report(
    reports: &HealthReportSources,
    initiator: String,
) -> health_report::HealthReport {
    let stored = reports
        .merges
        .get(HOST_UPDATE_HEALTH_REPORT_SOURCE)
        .and_then(|report| {
            report
                .alerts
                .iter()
                .find(|alert| alert.id == *HOST_UPDATE_HEALTH_PROBE_ID)
        })
        .map(|alert| alert.message.as_str())
        .unwrap_or_default();
    // The stored report can also be the controller's own, from an earlier update or a
    // start that is being retried. Only an operator's text carries over.
    let message = if has_dpu_firmware_update_marker(reports) {
        ManualDpuReprovisionReference::parse(stored)
            .map(|previous| previous.message)
            .unwrap_or_default()
    } else {
        stored.to_string()
    };

    create_host_update_health_report(
        Some(DPU_FIRMWARE_UPDATE_TARGET.to_string()),
        DpuReprovisionInitiator::Manual(ManualDpuReprovisionReference { initiator, message })
            .to_string(),
        false,
    )
}

/// Whether the stored host-update merge matches a report emitted for DPU firmware work,
/// automatic or manual.
/// An operator or service can publish its own hold under the same source and target.
///
/// # Arguments
/// * `reports` - The host's stored reports before aggregation.
pub fn has_dpu_firmware_update_marker(reports: &HealthReportSources) -> bool {
    let Some(report) = reports.merges.get(HOST_UPDATE_HEALTH_REPORT_SOURCE) else {
        return false;
    };
    let [alert] = report.alerts.as_slice() else {
        return false;
    };

    // Observation and onset times belong to the persisted occurrence. Compare
    // every other field, including the author, against the producer's report.
    let mut marker = create_host_update_health_report_dpufw();
    if ManualDpuReprovisionReference::parse(&alert.message).is_some() {
        marker.alerts[0].message = alert.message.clone();
    }
    marker.observed_at = report.observed_at;
    marker.alerts[0].in_alert_since = alert.in_alert_since;
    report == &marker
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;

    #[test]
    fn dpu_marker_preserves_custom_health_holds() {
        value_scenarios!(run = |(author, message): (Option<&str>, Option<&str>)| {
            let mut report = create_host_update_health_report_dpufw();
            report.triggered_by = author.map(str::to_owned);
            if let Some(message) = message {
                report.alerts[0].message = message.into();
            }
            let mut reports = HealthReportSources::default();
            reports.merges.insert(report.source.clone(), report);
            has_dpu_firmware_update_marker(&reports)
        };
            "the controller's stored occurrence" { (None, None) => true, }
            "a named operator supplied the same alert" { (Some("operator"), None) => false, }
            "a service supplied its maintenance reason" { (None, Some("replace cable")) => false, }
            "the controller's report for a manual request" {
                (None, Some("ManualDpuReprovision/AdminCli/replace cable")) => true,
            }
            "a named operator copied the manual report" {
                (Some("operator"), Some("ManualDpuReprovision/AdminCli/replace cable")) => false,
            }
        );
    }

    #[test]
    fn manual_dpu_report_keeps_only_the_operators_message() {
        const OPERATOR: &str = "admin-cli";
        value_scenarios!(run = |stored: Option<(&str, &str)>| {
            let mut reports = HealthReportSources::default();
            if let Some((target, message)) = stored {
                let report =
                    create_host_update_health_report(Some(target.into()), message.into(), false);
                reports.merges.insert(report.source.clone(), report);
            }
            let report = create_manual_dpu_health_report(&reports, "AdminCli".into());
            report.alerts[0].message.clone()
        };
            "the operator's hold" {
                Some((OPERATOR, "ticket 12/rack 3")) =>
                    "ManualDpuReprovision/AdminCli/ticket 12/rack 3".into(),
                Some((OPERATOR, "ManualDpuReprovision/change/12")) =>
                    "ManualDpuReprovision/AdminCli/ManualDpuReprovision/change/12".into(),
                Some((OPERATOR, "AutomaticDpuFirmwareUpdate/failed on rack 3")) =>
                    "ManualDpuReprovision/AdminCli/AutomaticDpuFirmwareUpdate/failed on rack 3".into(),
            }
            "no hold under this source" { None => "ManualDpuReprovision/AdminCli/".into(), }
            "a report left by an automatic update" {
                Some((DPU_FIRMWARE_UPDATE_TARGET, "AutomaticDpuFirmwareUpdate//")) =>
                    "ManualDpuReprovision/AdminCli/".into(),
            }
            "the controller's own report on a retry" {
                Some((DPU_FIRMWARE_UPDATE_TARGET, "ManualDpuReprovision/AdminCli/ticket 12/rack 3")) =>
                    "ManualDpuReprovision/AdminCli/ticket 12/rack 3".into(),
            }
        );
    }
}
