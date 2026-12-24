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

use std::sync::Arc;

use nv_redfish::core::Bmc;
use nv_redfish::resource::State;
use nv_redfish::schema::drive::{Drive as DriveSchema, StatusIndicator};
use nv_redfish::schema::protocol::Protocol;

use crate::HealthError;
use crate::collectors::inventory::{DiscoveredEntity, SharedInventory};
use crate::collectors::runtime::{IterationResult, PeriodicCollector};
use crate::endpoint::BmcEndpoint;
use crate::sink::{
    CollectorEvent, DataSink, EventContext, HealthReport, HealthReportAlert, HealthReportSuccess,
    HealthReportTarget, Probe, ReportSource,
};

pub(crate) struct DriveHealthCollectorConfig<B: Bmc> {
    pub(crate) data_sink: Option<Arc<dyn DataSink>>,
    pub(crate) shared: SharedInventory<B>,
}

pub(crate) struct DriveHealthCollector<B: Bmc> {
    endpoint: Arc<BmcEndpoint>,
    event_context: EventContext,
    shared: SharedInventory<B>,
    data_sink: Option<Arc<dyn DataSink>>,
}

impl<B: Bmc + 'static> DriveHealthCollector<B> {
    fn emit(&self, report: HealthReport) {
        if let Some(sink) = &self.data_sink {
            sink.handle_event(
                &self.event_context,
                &CollectorEvent::HealthReport(Arc::new(report)),
            );
        }
    }
}

impl<B: Bmc + 'static> PeriodicCollector<B> for DriveHealthCollector<B> {
    type Config = DriveHealthCollectorConfig<B>;

    fn new_runner(
        _bmc: Arc<B>,
        endpoint: Arc<BmcEndpoint>,
        config: Self::Config,
    ) -> Result<Self, HealthError> {
        let event_context =
            EventContext::from_endpoint(endpoint.as_ref(), "drive_health_collector");
        Ok(Self {
            endpoint,
            event_context,
            shared: config.shared,
            data_sink: config.data_sink,
        })
    }

    async fn run_iteration(&mut self) -> Result<IterationResult, HealthError> {
        let Some(inventory) = self.shared.load_full() else {
            tracing::debug!(
                bmc_mac_address = self.endpoint.addr.mac.as_ref().map(tracing::field::display),
                bmc_ip_address = %self.endpoint.addr.ip,
                rack_id = self.event_context.rack_id().map(tracing::field::display),
                "Entity inventory not ready yet; skipping drive health iteration"
            );
            return Ok(IterationResult {
                refresh_triggered: false,
                entity_count: None,
                fetch_failures: 0,
            });
        };

        let drives: Vec<Arc<DriveSchema>> = inventory
            .entities
            .iter()
            .filter_map(|entity| match entity {
                DiscoveredEntity::Drive { entity, .. } => Some(entity.raw()),
                _ => None,
            })
            .collect();
        let drive_count = drives.len();

        if let Some(report) = drive_health_report(&drives) {
            if !report.alerts.is_empty() {
                tracing::warn!(
                    bmc_mac_address = self.endpoint.addr.mac.as_ref().map(tracing::field::display),
                    bmc_ip_address = %self.endpoint.addr.ip,
                    failed_drive_count = report.alerts.len(),
                    total_drive_count = drive_count,
                    rack_id = self.event_context.rack_id().map(tracing::field::display),
                    "Failed Redfish drives detected"
                );
            }
            self.emit(report);
        }

        Ok(IterationResult {
            refresh_triggered: false,
            entity_count: Some(drive_count),
            fetch_failures: 0,
        })
    }

    fn collector_type(&self) -> &'static str {
        "drive_health_collector"
    }

    async fn stop(&mut self) {
        if let Some(sink) = &self.data_sink {
            sink.handle_event(&self.event_context, &CollectorEvent::CollectorRemoved);
        }
    }
}

/// Evaluates discovered drives and builds a machine health report.
///
/// Returns `None` when no drives are discovered (e.g. DPUs or diskless hosts)
/// so no empty `drive-health` report source is attached to those machines.
fn drive_health_report(drives: &[Arc<DriveSchema>]) -> Option<HealthReport> {
    if drives.is_empty() {
        return None;
    }

    let alerts: Vec<HealthReportAlert> = drives
        .iter()
        .filter(|drive| !should_skip(drive))
        .filter_map(|drive| {
            let reasons = failure_reasons(drive);
            if reasons.is_empty() {
                return None;
            }
            Some(HealthReportAlert {
                attribution: None,
                probe_id: Probe::DriveHealth,
                // Drive.Id collides across backplane enclosures; @odata.id is unique.
                target: Some(drive.odata_id.to_string()),
                message: format_alert_message(drive, &reasons),
                // Informational only: TryFrom<&HealthReportAlert> appends Hardware.
                classifications: Vec::new(),
            })
        })
        .collect();

    let successes = if alerts.is_empty() {
        vec![HealthReportSuccess {
            attribution: None,
            probe_id: Probe::DriveHealth,
            target: None,
        }]
    } else {
        Vec::new()
    };

    Some(HealthReport {
        source: ReportSource::DriveHealth,
        target: Some(HealthReportTarget::Machine),
        observed_at: Some(chrono::Utc::now()),
        successes,
        alerts,
    })
}

/// Excludes unpopulated bays and non-disk USB entries before evaluating
/// failure signals. Empty slots on some platforms (e.g. GB200) report
/// `State::Absent` alongside non-OK indicators, so `Absent` must gate first.
fn should_skip(drive: &DriveSchema) -> bool {
    let state = drive
        .status
        .as_ref()
        .and_then(|status| status.state.flatten());
    if state == Some(State::Absent) {
        return true;
    }
    drive.protocol.flatten() == Some(Protocol::Usb)
}

fn failure_reasons(drive: &DriveSchema) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if drive.status_indicator.flatten() == Some(StatusIndicator::Fail) {
        reasons.push("StatusIndicator=Fail");
    }
    if drive
        .status
        .as_ref()
        .and_then(|status| status.state.flatten())
        == Some(State::Disabled)
    {
        reasons.push("Status.State=Disabled");
    }
    reasons
}

fn format_alert_message(drive: &DriveSchema, reasons: &[&str]) -> String {
    let mut details = Vec::new();
    if let Some(manufacturer) = non_empty(&drive.manufacturer) {
        details.push(format!("manufacturer={manufacturer}"));
    }
    if let Some(model) = non_empty(&drive.model) {
        details.push(format!("model={model}"));
    }
    if let Some(serial) = non_empty(&drive.serial_number) {
        details.push(format!("serial={serial}"));
    }
    if let Some(part) = drive
        .physical_location
        .as_ref()
        .and_then(|loc| loc.part_location.as_ref())
    {
        if let Some(ordinal) = part.location_ordinal_value.flatten() {
            details.push(format!("bay={ordinal}"));
        } else if let Some(label) = non_empty(&part.service_label) {
            details.push(format!("location={label}"));
        }
    }

    let summary = reasons.join(", ");
    if details.is_empty() {
        format!("Drive {} failed ({summary})", drive.id)
    } else {
        format!(
            "Drive {} failed ({summary}; {})",
            drive.id,
            details.join(", ")
        )
    }
}

fn non_empty(value: &Option<Option<String>>) -> Option<&str> {
    value
        .as_ref()
        .and_then(|inner| inner.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::{Arc, Mutex};

    use arc_swap::ArcSwapOption;
    use bmc_mock::injection::{Action, Rule, Selector};
    use bmc_mock::test_support::generic_supermicro_bmc;
    use carbide_test_support::value_scenarios;
    use health_report::{
        HealthAlertClassification, HealthProbeId, HealthReport as CarbideHealthReport,
    };
    use mac_address::MacAddress;
    use nv_redfish::schema::drive::Drive as DriveSchema;
    use serde_json::{Value, json};

    use super::{
        DriveHealthCollector, DriveHealthCollectorConfig, drive_health_report, format_alert_message,
    };
    use crate::collectors::runtime::PeriodicCollector;
    use crate::collectors::{EntityDiscoveryCollector, EntityDiscoveryCollectorConfig};
    use crate::endpoint::test_support::test_endpoint;
    use crate::sink::{CollectorEvent, DataSink, EventContext, HealthReport, Probe, ReportSource};

    fn parse_drive(value: Value) -> Arc<DriveSchema> {
        Arc::new(serde_json::from_value(value).expect("valid Drive JSON"))
    }

    fn base_drive(odata_id: &str, id: &str) -> Value {
        json!({
            "@odata.id": odata_id,
            "Id": id,
            "Name": id,
        })
    }

    #[test]
    fn no_drives_emits_no_report() {
        assert!(drive_health_report(&[]).is_none());
    }

    #[test]
    fn single_drive_detection_matrix() {
        value_scenarios!(
            run = |drive_json: Value| -> usize {
                let drive = parse_drive(drive_json);
                let report = drive_health_report(&[drive]).expect("single drive produces report");
                assert_eq!(report.source, ReportSource::DriveHealth);
                if report.alerts.is_empty() {
                    assert_eq!(report.successes.len(), 1);
                    assert_eq!(report.successes[0].probe_id, Probe::DriveHealth);
                } else {
                    assert!(report.successes.is_empty());
                }
                report.alerts.len()
            };

            "healthy Supermicro drive (Enabled + OK + StatusIndicator OK)" {
                json!({
                    "@odata.id": "/redfish/v1/Chassis/BP0/Drives/Disk.Bay.0",
                    "Id": "Disk.Bay.0",
                    "Name": "Disk.Bay.0",
                    "Protocol": "NVMe",
                    "MediaType": null,
                    "StatusIndicator": "OK",
                    "FailurePredicted": false,
                    "PredictedMediaLifeLeftPercent": 98,
                    "Status": { "State": "Enabled", "Health": "OK" },
                }) => 0,
            }

            "healthy GB200 drive (State Enabled, Health omitted)" {
                json!({
                    "@odata.id": "/redfish/v1/Systems/System_0/Storage/1/Drives/NVMe_SSD_200",
                    "Id": "NVMe_SSD_200",
                    "Name": "NVMe_SSD_200",
                    "Protocol": "NVMe",
                    "StatusIndicator": "OK",
                    "Status": { "State": "Enabled" },
                }) => 0,
            }

            "StatusIndicator Fail alone" {
                json!({
                    "@odata.id": "/redfish/v1/Chassis/BP0/Drives/Disk.Bay.1",
                    "Id": "Disk.Bay.1",
                    "Name": "Disk.Bay.1",
                    "StatusIndicator": "Fail",
                    "Status": { "State": "Enabled" },
                }) => 1,
            }

            "Status.State Disabled alone" {
                json!({
                    "@odata.id": "/redfish/v1/Chassis/BP0/Drives/Disk.Bay.2",
                    "Id": "Disk.Bay.2",
                    "Name": "Disk.Bay.2",
                    "Status": { "State": "Disabled" },
                }) => 1,
            }

            "Status.Health Critical with State Enabled does not alert (observed on healthy Lenovo XCC2 drives)" {
                json!({
                    "@odata.id": "/redfish/v1/Systems/1/Storage/Direct_Attached_NVMe/Drives/Drive.Bay_0",
                    "Id": "Drive.Bay_0",
                    "Name": "3.84TB NVMe SSD",
                    "Status": { "State": "Enabled", "Health": "Critical" },
                }) => 0,
            }

            "FailurePredicted alone is out of scope" {
                json!({
                    "@odata.id": "/redfish/v1/Chassis/BP0/Drives/Disk.Bay.4",
                    "Id": "Disk.Bay.4",
                    "Name": "Disk.Bay.4",
                    "FailurePredicted": true,
                    "Status": { "State": "Enabled", "Health": "OK" },
                }) => 0,
            }

            "Status absent entirely" {
                base_drive("/redfish/v1/Chassis/BP0/Drives/Disk.Bay.5", "Disk.Bay.5") => 0,
            }

            "unknown StatusIndicator string deserializes as UnsupportedValue" {
                json!({
                    "@odata.id": "/redfish/v1/Chassis/BP0/Drives/Disk.Bay.7",
                    "Id": "Disk.Bay.7",
                    "Name": "Disk.Bay.7",
                    "StatusIndicator": "VendorCustomStatus",
                    "Status": { "State": "Enabled", "Health": "OK" },
                }) => 0,
            }

            "empty bay with failure indicators is skipped (Absent gates first)" {
                json!({
                    "@odata.id": "/redfish/v1/Systems/System_0/Storage/1/Drives/NVMe_SSD_202",
                    "Id": "NVMe_SSD_202",
                    "Name": "NVMe_SSD_202",
                    "FailurePredicted": true,
                    "StatusIndicator": "Fail",
                    "Status": { "State": "Absent", "Health": "Critical" },
                }) => 0,
            }

            "USB non-disk drive is skipped" {
                json!({
                    "@odata.id": "/redfish/v1/Systems/1/Storage/1/Drives/USB_Device2_PortA",
                    "Id": "USB_Device2_PortA",
                    "Name": "USB_Device2_PortA",
                    "Protocol": "USB",
                    "Status": { "State": "Disabled" },
                }) => 0,
            }
        );
    }

    #[test]
    fn colliding_bay_ids_across_backplanes_have_distinct_targets_and_recover() {
        let bp0_path = "/redfish/v1/Chassis/NVMeSSD.0.Group.0.StorageBackplane/Drives/Disk.Bay.0";
        let bp1_path = "/redfish/v1/Chassis/NVMeSSD.0.Group.1.StorageBackplane/Drives/Disk.Bay.0";

        let healthy = |path: &str| {
            parse_drive(json!({
                "@odata.id": path,
                "Id": "Disk.Bay.0",
                "Name": "Disk.Bay.0",
                "StatusIndicator": "OK",
                "Status": { "State": "Enabled", "Health": "OK" },
            }))
        };
        let failed = |path: &str| {
            parse_drive(json!({
                "@odata.id": path,
                "Id": "Disk.Bay.0",
                "Name": "Disk.Bay.0",
                "StatusIndicator": "Fail",
                "Status": { "State": "Disabled" },
            }))
        };

        let one_failed = drive_health_report(&[failed(bp0_path), healthy(bp1_path)]).unwrap();
        assert_eq!(one_failed.alerts.len(), 1);
        assert_eq!(one_failed.alerts[0].target.as_deref(), Some(bp0_path));

        let both_failed = drive_health_report(&[failed(bp0_path), failed(bp1_path)]).unwrap();
        let targets: Vec<_> = both_failed
            .alerts
            .iter()
            .filter_map(|a| a.target.as_deref())
            .collect();
        assert_eq!(targets, [bp0_path, bp1_path]);

        let recovered = drive_health_report(&[healthy(bp0_path), healthy(bp1_path)]).unwrap();
        assert!(recovered.alerts.is_empty());
        assert_eq!(recovered.successes.len(), 1);
    }

    #[test]
    fn alert_preserves_trailing_slash_target_and_informational_hardware_classification() {
        let hpe_path = "/redfish/v1/Systems/1/Storage/DA000000/Drives/DA000000/";
        let drive = parse_drive(json!({
            "@odata.id": hpe_path,
            "Id": "DA000000",
            "Name": "DA000000",
            "Manufacturer": "Solidigm",
            "Model": "SOLIDIGM SSDPF2KX153T1",
            "SerialNumber": "PHAX450100GK15PFGN",
            "PhysicalLocation": {
                "PartLocation": {
                    "LocationType": "Bay",
                    "LocationOrdinalValue": 6,
                }
            },
            "StatusIndicator": "Fail",
            "Status": { "State": "Disabled" },
        }));

        let report = drive_health_report(&[drive]).unwrap();
        let converted = CarbideHealthReport::try_from(&report).expect("convert health report");
        assert_eq!(converted.source, "hardware-health.drive-health");
        assert_eq!(converted.alerts.len(), 1);

        let alert = &converted.alerts[0];
        assert_eq!(alert.id, "DriveHealth".parse::<HealthProbeId>().unwrap());
        assert_eq!(alert.target.as_deref(), Some(hpe_path));
        assert_eq!(
            alert.classifications,
            vec![HealthAlertClassification::hardware()]
        );
        for expected in [
            "StatusIndicator=Fail",
            "Status.State=Disabled",
            "manufacturer=Solidigm",
            "model=SOLIDIGM SSDPF2KX153T1",
            "serial=PHAX450100GK15PFGN",
            "bay=6",
        ] {
            assert!(
                alert.message.contains(expected),
                "missing {expected:?} in {:?}",
                alert.message
            );
        }
    }

    #[test]
    fn message_omits_absent_and_empty_metadata_fields() {
        let drive = parse_drive(json!({
            "@odata.id": "/redfish/v1/Chassis/BP0/Drives/Disk.Bay.0",
            "Id": "Disk.Bay.0",
            "Name": "Disk.Bay.0",
            "Manufacturer": "",
            "Model": null,
            "SerialNumber": "   ",
            "PhysicalLocation": {
                "PartLocation": { "ServiceLabel": "NVMe E1.S Slot 2" }
            },
        }));
        let msg = format_alert_message(&drive, &["Status.State=Disabled"]);
        assert_eq!(
            msg,
            "Drive Disk.Bay.0 failed (Status.State=Disabled; location=NVMe E1.S Slot 2)"
        );
    }

    #[derive(Default)]
    struct CapturingSink {
        reports: Mutex<Vec<Arc<HealthReport>>>,
        removed: Mutex<usize>,
    }

    impl DataSink for CapturingSink {
        fn sink_type(&self) -> &'static str {
            "capturing_sink"
        }

        fn try_handle_event(
            &self,
            _context: &EventContext,
            event: &CollectorEvent,
        ) -> Result<(), crate::HealthError> {
            match event {
                CollectorEvent::HealthReport(report) => {
                    self.reports.lock().unwrap().push(report.clone());
                }
                CollectorEvent::CollectorRemoved => {
                    *self.removed.lock().unwrap() += 1;
                }
                _ => {}
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn collector_lifecycle_with_entity_discovery_and_fault_injection() {
        let h = generic_supermicro_bmc().await;
        let endpoint = Arc::new(test_endpoint(MacAddress::new([
            0xaa, 0xbb, 0xcc, 0x00, 0x00, 0x42,
        ])));
        let shared = Arc::new(ArcSwapOption::empty());
        let sink = Arc::new(CapturingSink::default());

        let mut discovery = EntityDiscoveryCollector::new_runner(
            h.bmc.clone(),
            endpoint.clone(),
            EntityDiscoveryCollectorConfig {
                shared: shared.clone(),
                resource_status_sink: None,
                request_concurrency: NonZeroUsize::new(4).unwrap(),
                collect_shelf_power: false,
                gpu_identity: false,
            },
        )
        .expect("discovery runner");

        let mut collector = DriveHealthCollector::new_runner(
            h.bmc.clone(),
            endpoint,
            DriveHealthCollectorConfig {
                data_sink: Some(sink.clone()),
                shared,
            },
        )
        .expect("drive health runner");

        // Before discovery publishes a snapshot, run_iteration skips without emitting.
        let before = collector.run_iteration().await.expect("pre-discovery");
        assert_eq!(before.entity_count, None);
        assert!(sink.reports.lock().unwrap().is_empty());

        // First discovery populates 8 healthy drives -> success report.
        discovery.run_iteration().await.expect("discover healthy");
        let healthy = collector.run_iteration().await.expect("healthy iteration");
        assert_eq!(healthy.entity_count, Some(8));
        {
            let reports = sink.reports.lock().unwrap();
            assert_eq!(reports.len(), 1);
            assert!(reports[0].alerts.is_empty());
            assert_eq!(reports[0].successes.len(), 1);
        }

        // Inject failure on Group.0 Disk.Bay.0 -> 1 alert targeting only that bay.
        let failed_bay = "/redfish/v1/Chassis/NVMeSSD.0.Group.0.StorageBackplane/Drives/Disk.Bay.0";
        h.state.injection.upsert(Rule {
            id: "failed-drive".into(),
            selector: Selector::OdataId(failed_bay.to_owned()),
            action: Action::JsonMerge(json!({
                "StatusIndicator": "Fail",
                "Status": { "State": "Disabled", "Health": null },
            })),
            remaining: None,
        });

        discovery.run_iteration().await.expect("discover failed");
        let failed = collector.run_iteration().await.expect("failed iteration");
        assert_eq!(failed.entity_count, Some(8));
        {
            let reports = sink.reports.lock().unwrap();
            assert_eq!(reports.len(), 2);
            assert!(reports[1].successes.is_empty());
            assert_eq!(reports[1].alerts.len(), 1);
            assert_eq!(reports[1].alerts[0].target.as_deref(), Some(failed_bay));
        }

        collector.stop().await;
        assert_eq!(*sink.removed.lock().unwrap(), 1);
    }
}
