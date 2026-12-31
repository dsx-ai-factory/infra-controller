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

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use carbide_firmware::{FirmwareConfig, FirmwareConfigSnapshot};
use carbide_network::ip::IpAddressFamily;
use carbide_redfish::boot_interface::BootInterfaceTarget;
use carbide_secrets::credentials::{CredentialReader, Credentials};
use db::explored_endpoints::EndpointReportNotCurrent;
use db::{ConditionalWrite, TransactionVending as _};
use mac_address::MacAddress;
use model::errors::OperatorError;
use model::expected_entity::ExpectedEntity;
use model::machine::MachineInterfaceSnapshot;
use model::site_explorer::{
    EndpointExplorationError, EndpointExplorationReport, EndpointType, ExploredEndpoint,
};
use sqlx::PgPool;

use crate::credentials::read_bmc_root_credentials;
use crate::dpf_bmc_credential_recovery::check_exploration_allowed;
use crate::endpoint_lock::{EndpointExplorationGuard, EndpointExplorationLocks};
use crate::{
    Endpoint, EndpointExplorer, attester_inventory, enrich_endpoint_exploration_report,
    get_machine_state_by_bmc_ip,
};

#[derive(Debug, thiserror::Error)]
pub enum EndpointExplorationServiceError {
    #[error(transparent)]
    Database(#[from] db::DatabaseError),

    #[error("{kind} not found: {id}")]
    NotFound { kind: &'static str, id: String },

    /// Manual exploration requires a stored root credential for this MAC.
    #[error(
        "use credential add-bmc to supply the missing root credential for BMC {0} before manual exploration"
    )]
    CredentialsNotInitialized(MacAddress),

    /// A failed manual probe can be recorded in an existing endpoint report.
    #[error(transparent)]
    Probe(#[from] EndpointExplorationError),

    #[error("endpoint exploration already in progress for {0}")]
    AlreadyInProgress(IpAddr),

    #[error("endpoint exploration is suppressed for BMC {bmc_mac_address} at {bmc_ip}")]
    Suppressed {
        bmc_ip: IpAddr,
        bmc_mac_address: MacAddress,
    },

    #[error(
        "exploration of BMC {bmc_mac_address} at {bmc_ip} is paused during DPU provisioning; resumes automatically when all site explorer suppressions are cleared"
    )]
    DpfProvisioning {
        bmc_ip: IpAddr,
        bmc_mac_address: MacAddress,
    },

    #[error(
        "an object of type {kind} was intended to be modified but did not have the expected version {version}"
    )]
    ConcurrentModification { kind: &'static str, version: String },

    #[error("endpoint refresh background task failed for {bmc_ip}: {message}")]
    BackgroundTaskFailed { bmc_ip: IpAddr, message: String },
}

fn count_consecutive_timeouts(
    error: &mut EndpointExplorationError,
    previous: Option<&EndpointExplorationError>,
) {
    if let EndpointExplorationError::ConnectionTimeout {
        consecutive_count,
        firmware_inventory_only,
        ..
    } = error
    {
        *consecutive_count = match previous {
            Some(EndpointExplorationError::ConnectionTimeout {
                consecutive_count: previous_count,
                firmware_inventory_only: previous_firmware_inventory_only,
                ..
            }) if previous_firmware_inventory_only == firmware_inventory_only => {
                previous_count.saturating_add(1)
            }
            _ => 1,
        };
    }
}

/// Turns a report whose only failure is the firmware list into an error.
/// The returned report keeps the last firmware list, if an earlier report has one.
fn split_firmware_inventory_failure(
    result: Result<EndpointExplorationReport, EndpointExplorationError>,
    last_report: Option<&EndpointExplorationReport>,
) -> (
    Result<EndpointExplorationReport, EndpointExplorationError>,
    Option<EndpointExplorationReport>,
) {
    let mut report_with_last_firmware = None;
    let result = result.and_then(|mut report| {
        let Some(error) = report
            .last_exploration_error
            .take_if(|error| error.is_firmware_inventory_only())
        else {
            return Ok(report);
        };
        report_with_last_firmware = last_report
            .filter(|last| last.endpoint_type != EndpointType::Unknown)
            .map(|last| EndpointExplorationReport {
                service: last.service.clone(),
                ..report
            });
        Err(error)
    });
    (result, report_with_last_firmware)
}

#[derive(Debug)]
pub(super) struct EndpointProbeFailure {
    pub(super) error: EndpointExplorationError,
    pub(super) latency: Duration,
    pub(super) report_with_last_firmware: Option<EndpointExplorationReport>,
}

impl From<&EndpointProbeFailure> for EndpointExplorationReport {
    fn from(failure: &EndpointProbeFailure) -> Self {
        Self {
            last_exploration_latency: Some(failure.latency),
            ..Self::new_with_error(failure.error.clone())
        }
    }
}

pub(super) struct EndpointExplorationTaskResult<'a> {
    pub(super) endpoint: Endpoint<'a>,
    /// A failed first probe creates a report. Later failures preserve the last known inventory,
    /// or only its firmware list if that is all the BMC couldn't return.
    pub(super) result: Result<EndpointExplorationReport, EndpointProbeFailure>,
    pub(super) redfish_explore: Duration,
    pub(super) failure_context_load: Option<Duration>,
}

impl EndpointExplorationTaskResult<'_> {
    pub(super) fn fresh_report(&self) -> Option<&EndpointExplorationReport> {
        match &self.result {
            Ok(report) => Some(report),
            Err(failure) => failure.report_with_last_firmware.as_ref(),
        }
    }

    pub(super) fn fresh_report_mut(&mut self) -> Option<&mut EndpointExplorationReport> {
        match &mut self.result {
            Ok(report) => Some(report),
            Err(failure) => failure.report_with_last_firmware.as_mut(),
        }
    }
}

/// Coordinates endpoint report generation across periodic and explicit refresh callers.
///
/// The low-level [`EndpointExplorer`] remains responsible only for talking to the BMC. This
/// service owns persistence for explicit refreshes and the in-process lock that prevents multiple
/// callers from probing the same endpoint concurrently.
#[derive(Clone)]
pub struct EndpointExplorationService {
    database_connection: PgPool,
    endpoint_explorer: Arc<dyn EndpointExplorer>,
    credential_reader: Arc<dyn CredentialReader>,
    firmware_config: Arc<FirmwareConfig>,
    locks: EndpointExplorationLocks,
}

impl EndpointExplorationService {
    /// Use the same credential reader for periodic planning and manual probes.
    pub fn new(
        database_connection: PgPool,
        endpoint_explorer: Arc<dyn EndpointExplorer>,
        credential_reader: Arc<dyn CredentialReader>,
        firmware_config: Arc<FirmwareConfig>,
    ) -> Self {
        Self {
            database_connection,
            endpoint_explorer,
            credential_reader,
            firmware_config,
            locks: EndpointExplorationLocks::default(),
        }
    }

    pub(super) async fn load_bmc_root_credentials(
        &self,
        mac: MacAddress,
    ) -> Result<Credentials, EndpointExplorationError> {
        read_bmc_root_credentials(self.credential_reader.as_ref(), mac).await
    }

    pub(crate) async fn firmware_config_snapshot(
        &self,
    ) -> Result<FirmwareConfigSnapshot, db::DatabaseError> {
        let host_firmware_configs =
            db::host_firmware_config::list_configs(&self.database_connection).await?;

        Ok(self
            .firmware_config
            .create_snapshot_with_overrides(host_firmware_configs))
    }

    /// Run one periodic inventory probe under the endpoint guard.
    /// The report latency includes time spent waiting for a concurrency permit.
    pub(super) async fn probe_endpoint<'a>(
        &self,
        endpoint: Endpoint<'a>,
        concurrency_limiter: &tokio::sync::Semaphore,
        credentials: &Result<Credentials, EndpointExplorationError>,
    ) -> Option<EndpointExplorationTaskResult<'a>> {
        let start = Instant::now();

        let _permit = concurrency_limiter
            .acquire()
            .await
            .expect("Semaphore can't be closed");

        let _guard = self.try_claim_planned_endpoint(endpoint)?;
        let probe_start = Instant::now();
        let previous = endpoint
            .last_explored
            .and_then(|e| e.report.last_exploration_error.as_ref());
        let mac = endpoint.iface.mac_address;
        // A rotation can start after planning. A DPF error must not replace
        // the explorer's AvoidLockout response to a previous authentication failure.
        let result = if !previous.is_some_and(EndpointExplorationError::is_unauthorized)
            && let Err(error) = check_exploration_allowed(&self.database_connection, mac).await
        {
            Err(error)
        } else {
            self.endpoint_explorer
                .explore_endpoint(
                    endpoint.target,
                    endpoint.iface,
                    endpoint.expected,
                    previous,
                    endpoint
                        .last_explored
                        .and_then(ExploredEndpoint::boot_interface_target)
                        .map(Into::into)
                        .as_ref(),
                    IpAddressFamily::Ipv4,
                    credentials.as_ref().map_err(Clone::clone),
                )
                .await
        };
        Some(
            self.finish_periodic_attempt(endpoint, result, start, probe_start.elapsed())
                .await,
        )
    }

    pub(super) async fn finish_periodic_attempt<'a>(
        &self,
        endpoint: Endpoint<'a>,
        result: Result<EndpointExplorationReport, EndpointExplorationError>,
        start: Instant,
        redfish_explore: Duration,
    ) -> EndpointExplorationTaskResult<'a> {
        let last_report = endpoint.last_explored.map(|e| &e.report);
        let previous = last_report.and_then(|report| report.last_exploration_error.as_ref());
        let (mut result, report_with_last_firmware) =
            split_firmware_inventory_failure(result, last_report);
        if let Err(error) = &mut result {
            count_consecutive_timeouts(error, previous);
        }
        let mut failure_context_load = None;
        let result = match result {
            Ok(mut report) => {
                report.last_exploration_latency = Some(start.elapsed());
                Ok(report)
            }
            Err(error) => {
                // For logging purposes
                let failure_context_load_start = Instant::now();
                let machine_state = match get_machine_state_by_bmc_ip(
                    &self.database_connection,
                    endpoint.target.ip(),
                )
                .await
                {
                    Ok(state) if !state.is_empty() => Some(state),
                    _ => None,
                };
                failure_context_load = Some(failure_context_load_start.elapsed());
                let schema = error.operator_error_schema();
                if let Some(machine_state) = machine_state.as_deref() {
                    tracing::info!(
                        endpoint = %endpoint.target,
                        error = %error,
                        error_code = %schema.error_code,
                        mitigation = %schema.mitigation_for_log(),
                        machine_state,
                        "Failed to explore endpoint"
                    );
                } else {
                    tracing::info!(
                        endpoint = %endpoint.target,
                        error = %error,
                        error_code = %schema.error_code,
                        mitigation = %schema.mitigation_for_log(),
                        "Failed to explore endpoint"
                    );
                }
                let latency = start.elapsed();
                let report_with_last_firmware = report_with_last_firmware.map(|mut report| {
                    report.last_exploration_error = Some(error.clone());
                    report.last_exploration_latency = Some(latency);
                    report
                });
                Err(EndpointProbeFailure {
                    error,
                    latency,
                    report_with_last_firmware,
                })
            }
        };

        EndpointExplorationTaskResult {
            endpoint,
            result,
            redfish_explore,
            failure_context_load,
        }
    }

    pub(super) fn try_claim_planned_endpoint(
        &self,
        endpoint: Endpoint<'_>,
    ) -> Option<EndpointExplorationGuard> {
        let Some(guard) = self.try_claim_endpoint(endpoint.target.ip()) else {
            tracing::info!(
                bmc_ip_address = %endpoint.target.ip(),
                "Skipping periodic endpoint exploration; endpoint already in progress"
            );
            return None;
        };
        // An address with no explored BMC yet may have served another BMC
        // before DHCP leased it, and drivers are chosen from this report.
        if endpoint
            .last_explored
            .is_none_or(|explored| explored.report.endpoint_type == EndpointType::Unknown)
        {
            self.endpoint_explorer.forget_cached_bmc(endpoint.target);
        }
        Some(guard)
    }

    pub(crate) fn try_claim_endpoint(&self, bmc_ip: IpAddr) -> Option<EndpointExplorationGuard> {
        self.locks.try_claim(bmc_ip)
    }

    /// Probe a BMC using its existing credential, without updating the stored report.
    /// A missing credential rejects the request before contacting the BMC.
    pub async fn explore_manual_endpoint(
        &self,
        address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        expected: Option<&ExpectedEntity>,
        last_exploration_error: Option<&EndpointExplorationError>,
        boot_interface: Option<&BootInterfaceTarget>,
    ) -> Result<EndpointExplorationReport, EndpointExplorationServiceError> {
        let mac = interface.mac_address;
        let lookup = self.load_bmc_root_credentials(mac).await;
        if matches!(
            lookup,
            Err(EndpointExplorationError::MissingCredentials { .. })
        ) {
            return Err(EndpointExplorationServiceError::CredentialsNotInitialized(
                mac,
            ));
        }
        // Recording a DPF or credential lookup error would clear the authentication lockout.
        if last_exploration_error.is_some_and(EndpointExplorationError::is_unauthorized) {
            return Err(EndpointExplorationError::AvoidLockout.into());
        }
        check_exploration_allowed(&self.database_connection, mac).await?;
        self.endpoint_explorer
            .explore_endpoint(
                address,
                interface,
                expected,
                last_exploration_error,
                boot_interface,
                IpAddressFamily::Ipv4,
                lookup.as_ref().map_err(Clone::clone),
            )
            .await
            .map_err(EndpointExplorationServiceError::Probe)
    }

    /// Refreshes an endpoint immediately, or queues it during DPF provisioning.
    /// Deferred-request Events use the supplied instrumentation.
    /// Queued refreshes return the cached report with `exploration_requested` set.
    /// A missing per-BMC credential leaves the stored report unchanged.
    pub async fn refresh_endpoint_report(
        &self,
        bmc_ip: IpAddr,
        instrumentation: &carbide_instrument::Instrumentation,
    ) -> Result<ExploredEndpoint, EndpointExplorationServiceError> {
        let mut txn = self.database_connection.txn_begin().await?;

        let existing_endpoint = db::explored_endpoints::find_all_by_ip(bmc_ip, &mut txn)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| EndpointExplorationServiceError::NotFound {
                kind: "explored_endpoint",
                id: bmc_ip.to_string(),
            })?;

        let bmc_interface = db::machine_interface::find_by_ip(&mut txn, bmc_ip)
            .await?
            .ok_or_else(|| EndpointExplorationServiceError::NotFound {
                kind: "machine_interface",
                id: bmc_ip.to_string(),
            })?;

        match crate::suppression::check_exploration_allowed(
            txn.as_pgconn(),
            bmc_ip,
            bmc_interface.mac_address,
            crate::suppression::ExplorationRequest::Refresh,
            instrumentation,
        )
        .await
        {
            Ok(()) => {}
            Err(EndpointExplorationServiceError::DpfProvisioning { .. }) => {
                db::explored_endpoints::request_exploration_for_addresses(
                    &[bmc_ip],
                    txn.as_pgconn(),
                )
                .await?;
                let queued = db::explored_endpoints::find_all_by_ip(bmc_ip, &mut txn)
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| EndpointExplorationServiceError::NotFound {
                        kind: "explored_endpoint",
                        id: bmc_ip.to_string(),
                    })?;
                txn.commit().await?;
                return Ok(queued);
            }
            Err(error) => return Err(error),
        }

        let expected_machine =
            db::expected_machine::find_by_bmc_mac_address(&mut txn, bmc_interface.mac_address)
                .await?;
        let expected = if let Some(expected_machine) = expected_machine {
            Some(ExpectedEntity::Machine(expected_machine))
        } else if let Some(expected_switch) =
            db::expected_switch::find_by_bmc_mac_address(txn.as_pgconn(), bmc_interface.mac_address)
                .await?
        {
            Some(ExpectedEntity::Switch(expected_switch))
        } else {
            db::expected_power_shelf::find_by_bmc_mac_address(
                txn.as_pgconn(),
                bmc_interface.mac_address,
            )
            .await?
            .map(ExpectedEntity::PowerShelf)
        };

        txn.commit().await?;

        let service = self.clone();
        let bmc_address = SocketAddr::new(bmc_ip, 443);
        // The generated report is based on this row. Use its version for the eventual CAS so a
        // concurrent report update during the probe cannot be overwritten.
        let baseline_version = existing_endpoint.report_version;
        let boot_interface = existing_endpoint.boot_interface_target().map(Into::into);
        let existing_report = existing_endpoint.report;

        let instrumentation = instrumentation.clone();
        let join_handle = tokio::spawn(async move {
            let _guard = service
                .try_claim_endpoint(bmc_ip)
                .ok_or(EndpointExplorationServiceError::AlreadyInProgress(bmc_ip))?;
            if existing_report.endpoint_type == EndpointType::Unknown {
                service.endpoint_explorer.forget_cached_bmc(bmc_address);
            }
            let probe_start = Instant::now();
            let previous = existing_report.last_exploration_error.as_ref();
            let result = service
                .explore_manual_endpoint(
                    bmc_address,
                    &bmc_interface,
                    expected.as_ref(),
                    previous,
                    boot_interface.as_ref(),
                )
                .await;
            let latency = probe_start.elapsed();

            let result = match result {
                Ok(report) => Ok(report),
                Err(EndpointExplorationServiceError::Probe(error)) => Err(error),
                Err(error) => return Err(error),
            };
            let (result, report_with_last_firmware) =
                split_firmware_inventory_failure(result, Some(&existing_report));
            let (fresh_report, error) = match result {
                Ok(report) => (Some(report), None),
                Err(mut error) => {
                    count_consecutive_timeouts(&mut error, previous);
                    (report_with_last_firmware, Some(error))
                }
            };
            let mut report = match fresh_report {
                Some(mut report) => {
                    let firmware_config = service.firmware_config_snapshot().await?;
                    enrich_endpoint_exploration_report(&mut report, &firmware_config);
                    report
                }
                None => existing_report,
            };
            report.last_exploration_error = error;
            report.last_exploration_latency = Some(latency);

            let mut txn = service.database_connection.txn_begin().await?;
            match db::explored_endpoints::try_update(
                bmc_ip,
                baseline_version,
                &report,
                false,
                &mut txn,
            )
            .await?
            {
                ConditionalWrite::Applied(()) => {
                    attester_inventory::record(&report, &mut txn, &instrumentation).await?;
                }
                ConditionalWrite::NotApplied(EndpointReportNotCurrent) => {
                    return Err(EndpointExplorationServiceError::ConcurrentModification {
                        kind: "explored_endpoint",
                        version: baseline_version.to_string(),
                    });
                }
            }

            let endpoint = db::explored_endpoints::find_all_by_ip(bmc_ip, &mut txn)
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| EndpointExplorationServiceError::NotFound {
                    kind: "explored_endpoint",
                    id: bmc_ip.to_string(),
                })?;

            txn.commit().await?;
            Ok(endpoint)
        });

        match join_handle.await {
            Ok(result) => result,
            Err(error) => Err(EndpointExplorationServiceError::BackgroundTaskFailed {
                bmc_ip,
                message: error.to_string(),
            }),
        }
    }
}
