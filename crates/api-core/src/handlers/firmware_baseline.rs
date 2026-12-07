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

use std::collections::{BTreeMap, BTreeSet};

use ::rpc::forge as rpc;
use carbide_firmware::firmware_baseline::FirmwareBaseline;
use carbide_uuid::device::DeviceId;
use carbide_uuid::firmware_baseline::FirmwareBaselineId;
use carbide_uuid::rack::{RackId, RackProfileId};
use db::firmware_baseline::{FirmwareBaselineAssignment, NewFirmwareBaseline};
use model::firmware_baseline::FirmwareBaselineScope;
use model::machine::machine_search_config::MachineSearchConfig;
use model::rack_type::RackCapabilityType;
use sqlx::PgConnection;
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_machine_id, log_request_data_redacted};
use crate::handlers::firmware::{parse_model, parse_vendor};

type Change = rpc::FirmwareBaselineAssignmentChange;

pub(crate) async fn set_firmware_baseline(
    api: &Api,
    request: Request<rpc::SetFirmwareBaselineRequest>,
) -> Result<Response<rpc::SetFirmwareBaselineResponse>, Status> {
    let request = request.into_inner();
    log_request_data_redacted(format!(
        "SetFirmwareBaselineRequest {{ scope: {:?}, manifest: {} bytes }}",
        request.scope,
        request.manifest.len()
    ));

    let scope = scope_from_request(request.scope)?;
    if let FirmwareBaselineScope::Device(DeviceId::Machine(machine_id)) = &scope
        && machine_id.machine_type().is_host()
    {
        log_machine_id(machine_id);
    }
    let baseline = FirmwareBaseline::parse(&request.manifest)
        .map_err(|e| CarbideError::InvalidArgument(e.to_string()))?;
    let device_types = device_types_to_assign(&scope, &baseline)?;

    let mut txn = api.txn_begin().await.map_err(CarbideError::from)?;
    check_scope_exists(api, &mut txn, &scope).await?;
    db::firmware_baseline::lock_scope(&mut txn, &scope)
        .await
        .map_err(CarbideError::from)?;
    let previous = db::firmware_baseline::assignments(&mut txn, &scope)
        .await
        .map_err(CarbideError::from)?;
    let stored = db::firmware_baseline::insert(
        &mut txn,
        NewFirmwareBaseline {
            content_sha256: &baseline.content_sha256,
            product: &baseline.product,
            milestone: &baseline.milestone,
            manifest: &request.manifest,
        },
    )
    .await
    .map_err(CarbideError::from)?;
    let changes = DeviceTypeChange::plan(&stored.id, &device_types, previous);
    for change in changes.iter().filter(|change| change.writes()) {
        db::firmware_baseline::assign(&mut txn, &scope, &change.device_type, &stored.id)
            .await
            .map_err(CarbideError::from)?;
    }
    let overriding = db::firmware_baseline::overriding_assignments(&mut txn, &scope, &device_types)
        .await
        .map_err(CarbideError::from)?;
    txn.commit().await.map_err(CarbideError::from)?;

    Ok(Response::new(rpc::SetFirmwareBaselineResponse {
        assignments: changes.into_iter().map(Into::into).collect(),
        overriding_assignments: overriding.into_iter().map(assignment_to_rpc).collect(),
        warnings: baseline.warnings.iter().map(ToString::to_string).collect(),
        baseline_id: Some(stored.id),
    }))
}

fn scope_from_request(
    scope: Option<rpc::FirmwareBaselineScope>,
) -> Result<FirmwareBaselineScope, CarbideError> {
    use rpc::firmware_baseline_scope::Scope;

    fn required<'a>(id: &'a str, name: &'static str) -> Result<&'a str, CarbideError> {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            Err(CarbideError::MissingArgument(name))
        } else {
            Ok(trimmed)
        }
    }

    match scope
        .and_then(|scope| scope.scope)
        .ok_or(CarbideError::MissingArgument("scope"))?
    {
        Scope::RackProfileId(id) => Ok(FirmwareBaselineScope::RackProfile(RackProfileId::new(
            required(id.as_str(), "scope.rack_profile_id")?,
        ))),
        Scope::VendorModel(vendor_model) => Ok(FirmwareBaselineScope::VendorModel {
            vendor: parse_vendor(&vendor_model.vendor)?,
            model: parse_model(&vendor_model.model)?,
        }),
        Scope::RackId(id) => Ok(FirmwareBaselineScope::Rack(RackId::new(required(
            id.as_str(),
            "scope.rack_id",
        )?))),
        Scope::DeviceId(id) if id.is_placeholder() => {
            Err(CarbideError::MissingArgument("scope.device_id"))
        }
        Scope::DeviceId(id) => Ok(FirmwareBaselineScope::Device(id)),
    }
}

/// The device types `scope` gets an assignment for: every type the manifest
/// has a versioned board for, or the one type a device or vendor-model scope
/// covers.
fn device_types_to_assign(
    scope: &FirmwareBaselineScope,
    baseline: &FirmwareBaseline,
) -> Result<Vec<RackCapabilityType>, CarbideError> {
    let in_manifest: BTreeSet<RackCapabilityType> = baseline
        .boards
        .iter()
        .map(|board| board.device_type.clone())
        .collect();
    let covered = match scope {
        FirmwareBaselineScope::RackProfile(_) | FirmwareBaselineScope::Rack(_) => {
            return Ok(in_manifest.into_iter().collect());
        }
        FirmwareBaselineScope::VendorModel { .. } => RackCapabilityType::Compute,
        FirmwareBaselineScope::Device(id) => device_type(id)?,
    };
    if !in_manifest.contains(&covered) {
        return Err(CarbideError::InvalidArgument(format!(
            "the manifest has no {covered} board with a version"
        )));
    }
    Ok(vec![covered])
}

fn device_type(id: &DeviceId) -> Result<RackCapabilityType, CarbideError> {
    match id {
        DeviceId::Machine(machine_id) if machine_id.machine_type().is_host() => {
            Ok(RackCapabilityType::Compute)
        }
        DeviceId::Machine(machine_id) => Err(CarbideError::InvalidArgument(format!(
            "machine {machine_id} is not a host"
        ))),
        DeviceId::Switch(_) => Ok(RackCapabilityType::Switch),
        DeviceId::PowerShelf(_) => Ok(RackCapabilityType::PowerShelf),
    }
}

/// Fails unless the rack profile, rack or device that `scope` names exists,
/// locking the rack or device row for update until the transaction ends.
async fn check_scope_exists(
    api: &Api,
    txn: &mut PgConnection,
    scope: &FirmwareBaselineScope,
) -> Result<(), CarbideError> {
    let (exists, kind, id) = match scope {
        FirmwareBaselineScope::RackProfile(id) => (
            api.runtime_config.rack_profiles.get(id.as_str()).is_some(),
            "rack profile",
            id.to_string(),
        ),
        FirmwareBaselineScope::VendorModel { .. } => return Ok(()),
        FirmwareBaselineScope::Rack(id) => (
            db::rack::lock_for_update(txn, id).await?,
            "rack",
            id.to_string(),
        ),
        FirmwareBaselineScope::Device(DeviceId::Machine(id)) => (
            db::machine::find_one(
                &mut *txn,
                id,
                MachineSearchConfig {
                    for_update: true,
                    ..Default::default()
                },
            )
            .await?
            .is_some(),
            "machine",
            id.to_string(),
        ),
        FirmwareBaselineScope::Device(DeviceId::Switch(id)) => (
            db::switch::lock_for_update(txn, id).await?,
            "switch",
            id.to_string(),
        ),
        FirmwareBaselineScope::Device(DeviceId::PowerShelf(id)) => (
            db::power_shelf::lock_for_update(txn, id).await?,
            "power shelf",
            id.to_string(),
        ),
    };
    if exists {
        Ok(())
    } else {
        Err(CarbideError::NotFoundError { kind, id })
    }
}

/// What a call does for one device type of the scope.
struct DeviceTypeChange {
    device_type: RackCapabilityType,
    change: Change,
    baseline_id: FirmwareBaselineId,
    previous_baseline_id: Option<FirmwareBaselineId>,
}

impl DeviceTypeChange {
    /// The change for each type in `written` and each type in `previous` that
    /// is not, ordered by device type.
    fn plan(
        baseline_id: &FirmwareBaselineId,
        written: &[RackCapabilityType],
        previous: Vec<FirmwareBaselineAssignment>,
    ) -> Vec<Self> {
        let previous: BTreeMap<RackCapabilityType, FirmwareBaselineId> = previous
            .into_iter()
            .map(|assignment| (assignment.device_type, assignment.baseline_id))
            .collect();
        let written_changes = written.iter().map(|device_type| {
            let (change, previous_baseline_id) = match previous.get(device_type) {
                None => (Change::Set, None),
                Some(id) if id == baseline_id => (Change::Unchanged, None),
                Some(id) => (Change::Replaced, Some(id.clone())),
            };
            Self {
                device_type: device_type.clone(),
                change,
                baseline_id: baseline_id.clone(),
                previous_baseline_id,
            }
        });
        let kept = previous
            .iter()
            .filter(|(device_type, _)| !written.contains(device_type))
            .map(|(device_type, id)| Self {
                device_type: device_type.clone(),
                change: Change::Kept,
                baseline_id: id.clone(),
                previous_baseline_id: None,
            });
        let mut changes: Vec<Self> = written_changes.chain(kept).collect();
        changes.sort_by(|a, b| a.device_type.cmp(&b.device_type));
        changes
    }

    /// Whether the change needs the assignment written.
    fn writes(&self) -> bool {
        matches!(self.change, Change::Set | Change::Replaced)
    }
}

impl From<DeviceTypeChange> for rpc::FirmwareBaselineAssignmentResult {
    fn from(change: DeviceTypeChange) -> Self {
        Self {
            device_type: rpc::RackCapabilityType::from(change.device_type).into(),
            change: change.change.into(),
            baseline_id: Some(change.baseline_id),
            previous_baseline_id: change.previous_baseline_id,
        }
    }
}

fn assignment_to_rpc(assignment: FirmwareBaselineAssignment) -> rpc::FirmwareBaselineAssignment {
    rpc::FirmwareBaselineAssignment {
        scope: Some(assignment.scope.into()),
        device_type: rpc::RackCapabilityType::from(assignment.device_type).into(),
        baseline_id: Some(assignment.baseline_id),
    }
}
