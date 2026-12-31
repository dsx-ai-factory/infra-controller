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

mod discovery;
mod entity_metrics;
mod firmware;
mod gpu_inventory;
pub(crate) mod inventory;
mod leak_detector;
mod logs;
mod manager;
mod nmxc;
mod nmxc_schema_override;
mod nmxt;
mod nvue;
#[cfg(test)]
pub(in crate::collectors) mod projection_test_support;
mod reachability;
mod runtime;
mod sensors;
mod telemetry;

use std::borrow::Cow;

pub use discovery::{EntityDiscoveryCollector, EntityDiscoveryCollectorConfig};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use entity_metrics::catalogue_samples;
pub use entity_metrics::{MetricsCollector, MetricsCollectorConfig};
pub use firmware::{FirmwareCollector, FirmwareCollectorConfig};
pub use gpu_inventory::{GpuInventoryCollector, GpuInventoryCollectorConfig};
pub(crate) use inventory::SharedInventory;
pub use leak_detector::{LeakDetectorCollector, LeakDetectorCollectorConfig};
pub(crate) use logs::auto::{AutoFailureBudget, BudgetDecision, FailureKind, SseCursorSink};
pub use logs::{
    DowngradeEvent, DowngradeReason, LogDowngradeRegistry, LogsCollector, LogsCollectorConfig,
    SseLogCollector, SseLogCollectorConfig,
};
pub use manager::{ManagerCollector, ManagerCollectorConfig};
pub use nmxc::{NmxcCollector, NmxcCollectorConfig};
pub(crate) use nmxc_schema_override::{
    NmxcSchemaOverride, NmxcSchemaOverrideCollector, NmxcSchemaOverrideCollectorConfig,
};
pub(crate) use nmxt::NMXT_PORT;
pub use nmxt::{NmxtCollector, NmxtCollectorConfig};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use nvue::gnmi::emit_catalogue_samples;
pub(crate) use nvue::gnmi::subscriber::{GnmiRetainedCache, spawn_gnmi_collector};
pub use nvue::rest::collector::{NvueRestCollector, NvueRestCollectorConfig};
pub(crate) use reachability::{
    COLLECTOR_TYPE as REACHABILITY_COLLECTOR_TYPE, ReachabilityCollector,
    ReachabilityCollectorStartConfig, ReachabilityService, ReachabilityTarget,
};
pub(crate) use runtime::CANCELLED_CONNECT_GRACE;
pub use runtime::{
    BackoffConfig, CloseReason, Collector, CollectorStartContext, EventStream, ExponentialBackoff,
    IterationResult, PeriodicCollector, StreamMetrics, StreamingCollector,
    StreamingCollectorStartContext, StreamingConnectResult,
};
pub use sensors::{SensorCollector, SensorCollectorConfig};
pub use telemetry::{TelemetryCollector, TelemetryCollectorConfig};

use crate::sink::{CollectorEvent, LogRecord, LogSeverity};

/// Builds an operator warning after an endpoint rejects refreshed credentials.
pub(crate) fn endpoint_credential_rejected(service: ReachabilityService) -> CollectorEvent {
    let service = service.as_str();

    CollectorEvent::Log(Box::new(LogRecord {
        body: "Endpoint rejected refreshed credentials".to_string(),
        severity: LogSeverity::Warn,
        attributes: vec![
            (
                Cow::Borrowed("message_id"),
                "CarbideHealth.1.0.EndpointCredentialRejected".to_string(),
            ),
            (Cow::Borrowed("message_args"), format!("[\"{service}\"]")),
            (Cow::Borrowed("authentication.service"), service.to_string()),
            (
                Cow::Borrowed("authentication.state"),
                "rejected".to_string(),
            ),
        ],
        diagnostic_record: None,
    }))
}
