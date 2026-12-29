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

use carbide_uuid::machine::{HostMachineId, MachineId};
use db::{ConditionalWrite, TransactionVending as _};
use libmlx::device::report::MlxDeviceReport;
use model::machine::status::MlxDeviceObservation;
use model::machine::{InstanceState, MachineState, ManagedHostState};
use rpc::protos::mlx_device::MlxDeviceReport as MlxDeviceReportPb;
use sqlx::PgPool;

use super::nic_firmware_operation::initial;
use crate::api::Api;
use crate::{CarbideError, CarbideResult};

#[cfg(test)]
tokio::task_local! {
    /// Let lock-order fixtures inspect the blocked transaction before releasing it.
    pub(crate) static INVENTORY_LOCK_ORDER_TEST: ();
}

/// Publish authenticated whole-host inventory. Empty reports require a collection
/// strictly after the cutoff for an eligible execution phase or inventory action.
/// On Ready, idle updates must be enabled, the host must qualify for preflight,
/// and its saved preparation must need inventory. The report has no handout
/// token or capability field. SiteCache support gates polling and reservation.
/// Missing-target recovery infers eligibility from the current target and Scout
/// poll; reports are not correlated to an individual request.
pub(super) async fn publish(
    api: &Api,
    machine_id: MachineId,
    report: &MlxDeviceReportPb,
    is_partial: bool,
) -> CarbideResult<()> {
    let (host, observation) = observation(machine_id, report.clone())?;
    // Legacy S-VPC consumes individual rows independently. A partial collection
    // must still pass source validation, but cannot erase missing host devices.
    if is_partial {
        return Ok(());
    }
    let mut txn = api.database_connection.txn_begin().await?;
    if observation.devices.is_empty() {
        // Hold the phase stable until this observation commits.
        db::limit_scout_lock_wait(&mut txn).await?;
        #[cfg(test)]
        if INVENTORY_LOCK_ORDER_TEST.try_with(|()| ()).is_ok() {
            let query = "SET LOCAL lock_timeout = '10s'";
            sqlx::query(query)
                .execute(txn.as_mut())
                .await
                .map_err(|error| db::DatabaseError::query(query, error))?;
        }
        let state = db::machine::lock_managed_host_state(&mut txn, &host).await?;
        let idle_enabled = api
            .runtime_config
            .firmware_global
            .nic_firmware_updates_enabled;
        let not_before = match state {
            Some(ManagedHostState::NicFirmwareUpdating { operation }) => {
                match super::nic_firmware_operation::inventory_requested_after(&operation) {
                    Some(after) => Some(after),
                    None => initial::refresh_requested_after(&mut txn, host, &operation).await?,
                }
            }
            Some(ManagedHostState::Ready) if !idle_enabled => None,
            Some(state) => {
                // Both snapshots join machine_skus. A replacement can own that
                // table while waiting to record verification on this host.
                if let Some(preparation) = initial::preparation(&mut txn, host, &state).await? {
                    initial::lock_for_empty_inventory(&mut txn).await?;
                    // Maintenance can take priority after the handout while the
                    // host stays Ready. Recheck it before replacing the device list.
                    let current = if state == ManagedHostState::Ready {
                        initial::idle_preflight_host(api, &mut txn, host).await?
                    } else {
                        db::machine::find_one(&mut txn, &host, Default::default()).await?
                    };
                    current
                        .filter(|current| {
                            matches!(
                                initial::action(current, &preparation),
                                rpc::forge_agent_control_response::Action::MlxDeviceInfoReport(_)
                            )
                        })
                        .map(|current| preparation.inventory_not_before(&current.status))
                } else {
                    None
                }
            }
            None => None,
        };
        if not_before.is_none_or(|boundary| observation.observed_at <= boundary) {
            return Err(CarbideError::InvalidArgument(
                "empty MLX inventory requires eligible firmware preparation or execution and a collection after its inventory cutoff".into(),
            ));
        }
    }
    store(txn, host, &observation).await
}

/// Retain a live admin diagnostic, skipping busy hosts, firmware operations and
/// pending firmware preparation.
/// The stream caller forwards the reply even if this optional snapshot write fails.
pub(super) async fn retain_admin_snapshot(
    pool: &PgPool,
    machine_id: MachineId,
    report: &MlxDeviceReportPb,
) -> CarbideResult<()> {
    let (host, observation) = observation(machine_id, report.clone())?;
    if observation.devices.is_empty() {
        return Err(CarbideError::InvalidArgument(
            "empty administrative MLX inventory cannot replace the host observation".into(),
        ));
    }
    super::mlx_admin::dispatch::database_attempt(machine_id, "MLX inventory snapshot", async {
        let mut txn = super::mlx_admin::dispatch::database_transaction(pool).await?;
        if !db::machine::try_lock_by_id_for_no_key_update(txn.as_mut(), &machine_id).await? {
            return Ok(());
        }
        if matches!(
            db::machine::lookup_managed_host_state(txn.as_mut(), machine_id).await?,
            Some(ManagedHostState::NicFirmwareUpdating { .. }
                | ManagedHostState::HostInit {
                    machine_state: MachineState::CheckingNicFirmware { .. }
                }
                | ManagedHostState::Assigned {
                    instance_state: InstanceState::CheckingNicFirmware { .. }
                })
        ) || db::nic_firmware::baseline::find(&mut txn, host)
            .await?
            .is_some_and(|baseline| {
                baseline.initial_preparation.is_some() || baseline.idle_update.is_some()
            })
        {
            tracing::debug!(%machine_id, "Keeping Scout inventory during NIC firmware verification");
            return Ok(());
        }
        store(txn, host, &observation).await
    })
    .await
}

/// Commit eligible inventory without replacing a newer collection.
async fn store(
    mut txn: db::Transaction<'_>,
    host: HostMachineId,
    observation: &MlxDeviceObservation,
) -> CarbideResult<()> {
    let write = db::machine::update_mlx_device_observation(&mut txn, &host, observation).await?;
    txn.commit().await?;
    match write {
        ConditionalWrite::Applied(()) => {}
        ConditionalWrite::NotApplied(_) => {
            tracing::debug!(
                machine_id = %host,
                observed_at = %observation.observed_at,
                "MLX observation not stored: machine is absent or a newer observation exists"
            );
        }
    }
    Ok(())
}

fn observation(
    machine_id: MachineId,
    report: MlxDeviceReportPb,
) -> CarbideResult<(HostMachineId, MlxDeviceObservation)> {
    let host_machine_id = HostMachineId::try_from(machine_id).map_err(|error| {
        CarbideError::InvalidArgument(format!("MLX observation requires a host identity: {error}"))
    })?;
    if report
        .machine_id
        .is_some_and(|reported| reported != machine_id)
    {
        return Err(CarbideError::PermissionDeniedError(
            "MLX report machine ID does not match the authenticated source".into(),
        ));
    }
    let report: MlxDeviceReport = report.try_into().map_err(CarbideError::InvalidArgument)?;
    if report
        .filters
        .as_ref()
        .is_some_and(|filters| filters.has_filters())
    {
        return Err(CarbideError::InvalidArgument(
            "filtered MLX report cannot replace a whole-host observation".into(),
        ));
    }
    Ok((
        host_machine_id,
        MlxDeviceObservation {
            observed_at: report.timestamp,
            received_at: None,
            devices: report.devices,
        },
    ))
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::scenarios;
    use rpc::protos::mlx_device::{
        DeviceField, DeviceFilter, DeviceFilterSet, MatchMode, MlxDeviceInfo,
    };
    use tonic::{Code, Status};

    use super::*;

    #[test]
    fn only_whole_host_reports_become_observations() {
        let host: MachineId = "fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30"
            .parse()
            .unwrap();
        let dpu: MachineId = "fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng"
            .parse()
            .unwrap();
        let report = || MlxDeviceReportPb {
            timestamp: Some(
                prost_types::Timestamp {
                    seconds: 1,
                    nanos: 0,
                }
                .into(),
            ),
            devices: vec![MlxDeviceInfo {
                pci_name: "01:00.0".into(),
                device_type: "ConnectX-8".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        scenarios!(
            run = |(source, report)| observation(source, report)
                .map(|(_, observation)| observation.devices.len())
                .map_err(|error| Status::from(error).code());
            "partial facts and an empty filter set describe the whole host" {
                (host, MlxDeviceReportPb {
                    filters: Some(DeviceFilterSet { filters: vec![] }),
                    ..report()
                }) => Yields(1),
            }
            "a DPU cannot replace a host observation" {
                (dpu, report()) => FailsWith(Code::InvalidArgument),
            }
            "embedded machine ID cannot redirect the write" {
                (host, MlxDeviceReportPb { machine_id: Some(dpu), ..report() })
                    => FailsWith(Code::PermissionDenied),
            }
            "filtered results cannot replace the device list" {
                (host, MlxDeviceReportPb {
                    filters: Some(DeviceFilterSet { filters: vec![DeviceFilter {
                        field: DeviceField::DeviceType.into(),
                        values: vec!["ConnectX-8".into()],
                        match_mode: MatchMode::Exact.into(),
                    }] }),
                    ..report()
                }) => FailsWith(Code::InvalidArgument),
            }
            "an empty report retains its device count for the pending request check" {
                (host, MlxDeviceReportPb { devices: vec![], ..report() }) => Yields(0),
            }
            "missing collection time cannot be ordered against the snapshot" {
                (host, MlxDeviceReportPb { timestamp: None, ..report() })
                    => FailsWith(Code::InvalidArgument),
            }
        );
    }
}
