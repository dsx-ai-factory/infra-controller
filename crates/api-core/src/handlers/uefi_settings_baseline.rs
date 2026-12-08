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
use ::rpc::forge as rpc;
use bmc_drivers::{Drivers, SelectError, SelectedDrivers, SelectionError};
use bmc_platform::{BiosAttributePattern, Capability, FixedBiosSettings};
use carbide_instrument::{Event, Instrumentation, LabelValue};
use carbide_redfish::nv_redfish::RedfishBmc;
use carbide_uuid::machine::HostMachineId;
use config_version::ConfigVersion;
use model::uefi_settings::{
    DeleteUefiSettingsBaseline, NewUefiSettingsBaseline, UefiSettingsBaseline,
    UefiSettingsDocument, UpdateUefiSettingsBaseline, unresolved_drivers_reason,
    validate_baseline_hardware_class,
};
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_request_data};
use crate::auth::AuthContext;
use crate::cfg::file::BmcBackend;
use crate::handlers::bmc_endpoint_explorer::{
    boot_interface_reconciliation_eligible, reverify_host_boot_configuration,
};
use crate::handlers::utils::{enqueue_boot_interface_reconciliation, updated_by};

const KIND: &str = "UEFI settings baseline";

pub(crate) const REVERIFY_BATCH: usize = 5;

#[derive(Clone, Copy, Debug, Eq, LabelValue, PartialEq)]
enum UefiSettingsBaselineOperation {
    Created,
    Updated,
    Deleted,
}

#[derive(Event)]
#[event(
    event_name = "uefi_settings_baseline_changed",
    metric_name = "carbide_uefi_settings_baseline_changes_total",
    component = "nico-api",
    log = info,
    metric = counter,
    message = "UEFI settings baseline changed",
    describe = "Number of accepted UEFI settings baseline create, update, and delete operations, by operation."
)]
struct UefiSettingsBaselineChanged {
    #[label]
    operation: UefiSettingsBaselineOperation,
    #[context]
    hardware_class: String,
    #[context]
    from_version: Option<String>,
    #[context]
    to_version: Option<String>,
    #[context]
    updated_by: String,
    #[context]
    settings: Option<String>,
}

fn emit_change(
    instrumentation: &Instrumentation,
    operation: UefiSettingsBaselineOperation,
    hardware_class: &str,
    from_version: Option<ConfigVersion>,
    to_version: Option<ConfigVersion>,
    updated_by: &str,
    settings: Option<&UefiSettingsDocument>,
) {
    instrumentation.emit(UefiSettingsBaselineChanged {
        operation,
        hardware_class: hardware_class.to_string(),
        from_version: from_version.map(|version| version.to_string()),
        to_version: to_version.map(|version| version.to_string()),
        updated_by: updated_by.to_string(),
        settings: settings.and_then(|settings| serde_json::to_string(settings).ok()),
    })
}

pub(crate) async fn create(
    api: &Api,
    request: Request<rpc::CreateUefiSettingsBaselineRequest>,
) -> Result<Response<rpc::UefiSettingsBaseline>, Status> {
    log_request_data(&request);
    require_drivers_backend(api)?;

    let updated_by = updated_by(request.extensions().get::<AuthContext>());
    let new_baseline = NewUefiSettingsBaseline::try_from(request.into_inner())?;

    let mut txn = api.txn_begin().await?;
    require_recorded_class(&mut txn, &new_baseline.hardware_class).await?;
    refuse_fixed_settings(
        api,
        &mut txn,
        &new_baseline.hardware_class,
        &new_baseline.settings,
    )
    .await?;
    let baseline = db::uefi_settings_baseline::create(
        &mut txn,
        &new_baseline.hardware_class,
        &new_baseline.settings,
        &updated_by,
    )
    .await
    .map_err(|error| match error {
        db::DatabaseError::AlreadyFoundError { kind, id } => {
            CarbideError::AlreadyFoundError { kind, id }
        }
        error => CarbideError::from(error),
    })?;
    let reverified = reverify_free_hosts(&mut txn, &baseline.hardware_class).await?;
    txn.commit().await?;
    wake(api, reverified).await;

    emit_change(
        &api.instrumentation,
        UefiSettingsBaselineOperation::Created,
        &baseline.hardware_class,
        None,
        Some(baseline.version),
        &baseline.updated_by,
        Some(&baseline.settings),
    );

    Ok(Response::new(baseline.into()))
}

pub(crate) async fn update(
    api: &Api,
    request: Request<rpc::UpdateUefiSettingsBaselineRequest>,
) -> Result<Response<rpc::UefiSettingsBaseline>, Status> {
    log_request_data(&request);
    require_drivers_backend(api)?;

    let updated_by = updated_by(request.extensions().get::<AuthContext>());
    let update = UpdateUefiSettingsBaseline::try_from(request.into_inner())?;

    let mut txn = api.txn_begin().await?;
    let current = find_for_update(&mut txn, &update.hardware_class).await?;
    refuse_fixed_settings(api, &mut txn, &update.hardware_class, &update.settings).await?;
    let expected_version = update.if_version_match.unwrap_or(current.version);

    let baseline = db::uefi_settings_baseline::update(
        &mut txn,
        &update.hardware_class,
        &update.settings,
        &updated_by,
        expected_version,
    )
    .await?;
    let reverified = reverify_free_hosts(&mut txn, &baseline.hardware_class).await?;
    txn.commit().await?;
    wake(api, reverified).await;

    emit_change(
        &api.instrumentation,
        UefiSettingsBaselineOperation::Updated,
        &baseline.hardware_class,
        Some(current.version),
        Some(baseline.version),
        &baseline.updated_by,
        Some(&baseline.settings),
    );

    Ok(Response::new(baseline.into()))
}

pub(crate) async fn delete(
    api: &Api,
    request: Request<rpc::DeleteUefiSettingsBaselineRequest>,
) -> Result<Response<rpc::DeleteUefiSettingsBaselineResponse>, Status> {
    log_request_data(&request);
    require_drivers_backend(api)?;

    let updated_by = updated_by(request.extensions().get::<AuthContext>());
    let delete = DeleteUefiSettingsBaseline::try_from(request.into_inner())?;

    let mut txn = api.txn_begin().await?;
    let current = find_for_update(&mut txn, &delete.hardware_class).await?;
    let expected_version = delete.if_version_match.unwrap_or(current.version);
    if db::uefi_settings_baseline::hardware_class_has_instances(&mut *txn, &delete.hardware_class)
        .await?
    {
        return Err(CarbideError::FailedPrecondition(format!(
            "hardware class '{}' has allocated instances, and their release restores this \
             baseline; delete it once they are released",
            delete.hardware_class
        ))
        .into());
    }

    db::uefi_settings_baseline::delete(&mut txn, &delete.hardware_class, expected_version).await?;
    let reverified = reverify_free_hosts(&mut txn, &delete.hardware_class).await?;
    txn.commit().await?;
    wake(api, reverified).await;

    emit_change(
        &api.instrumentation,
        UefiSettingsBaselineOperation::Deleted,
        &delete.hardware_class,
        Some(current.version),
        None,
        &updated_by,
        None,
    );

    Ok(Response::new(rpc::DeleteUefiSettingsBaselineResponse {}))
}

pub(crate) async fn get(
    api: &Api,
    request: Request<rpc::GetUefiSettingsBaselineRequest>,
) -> Result<Response<rpc::UefiSettingsBaseline>, Status> {
    log_request_data(&request);

    let hardware_class = request.into_inner().hardware_class;
    let baseline = db::uefi_settings_baseline::find(&api.database_connection, &hardware_class)
        .await?
        .ok_or_else(|| not_found(&hardware_class))?;

    Ok(Response::new(baseline.into()))
}

pub(crate) async fn list(
    api: &Api,
) -> Result<Response<rpc::ListUefiSettingsBaselinesResponse>, Status> {
    let baselines = db::uefi_settings_baseline::list(&api.database_connection).await?;

    Ok(Response::new(rpc::ListUefiSettingsBaselinesResponse {
        baselines: baselines.into_iter().map(Into::into).collect(),
    }))
}

pub(crate) async fn fixed_settings(
    api: &Api,
    request: Request<rpc::GetUefiSettingsFixedSettingsRequest>,
) -> Result<Response<rpc::UefiSettingsFixedSettings>, Status> {
    log_request_data(&request);
    require_drivers_backend(api)?;

    let hardware_class = request.into_inner().hardware_class;
    validate_baseline_hardware_class(&hardware_class)
        .map_err(|error| CarbideError::InvalidArgument(error.to_string()))?;

    let mut txn = api.txn_begin().await?;
    if !db::explored_endpoints::hardware_class_recorded(&mut *txn, &hardware_class).await? {
        return Err(Status::not_found(format!(
            "no explored endpoint reports hardware class '{hardware_class}'"
        )));
    }
    let fixed = class_fixed_settings(api, &mut txn, &hardware_class).await?;
    txn.commit().await?;

    let mut settings: Vec<rpc::UefiSettingPattern> =
        fixed.patterns.iter().map(setting_pattern).collect();
    settings.sort_by(|a, b| a.value.cmp(&b.value).then(a.kind.cmp(&b.kind)));

    Ok(Response::new(rpc::UefiSettingsFixedSettings {
        hardware_class,
        settings,
    }))
}

fn setting_pattern(pattern: &BiosAttributePattern) -> rpc::UefiSettingPattern {
    let (kind, value) = match pattern {
        BiosAttributePattern::Exact(value) => (rpc::UefiSettingPatternKind::Exact, value),
        BiosAttributePattern::Prefix(value) => (rpc::UefiSettingPatternKind::Prefix, value),
        BiosAttributePattern::Contains(value) => (rpc::UefiSettingPatternKind::Contains, value),
    };
    rpc::UefiSettingPattern {
        kind: kind.into(),
        value: value.to_string(),
    }
}

async fn reverify_free_hosts(
    txn: &mut sqlx::PgConnection,
    hardware_class: &str,
) -> Result<Vec<HostMachineId>, CarbideError> {
    let mut reverified = Vec::new();
    for machine_id in
        db::uefi_settings_baseline::find_host_machine_ids(&mut *txn, hardware_class).await?
    {
        if reverified.len() == REVERIFY_BATCH {
            break;
        }
        let Ok(machine_id) = HostMachineId::try_from(machine_id) else {
            continue;
        };
        if !boot_interface_reconciliation_eligible(txn, Some(machine_id)).await? {
            continue;
        }
        if reverify_host_boot_configuration(txn, machine_id)
            .await?
            .is_some()
        {
            reverified.push(machine_id);
        }
    }
    Ok(reverified)
}

async fn wake(api: &Api, reverified: Vec<HostMachineId>) {
    for machine_id in reverified {
        tracing::info!(
            %machine_id,
            "UEFI settings baseline changed; re-verifying the free host's BIOS settings"
        );
        enqueue_boot_interface_reconciliation(api, machine_id, true).await;
    }
}

fn require_drivers_backend(api: &Api) -> Result<(), Status> {
    match api.runtime_config.bmc_backend {
        BmcBackend::Drivers => Ok(()),
        BmcBackend::Libredfish => Err(Status::unimplemented(
            "UEFI settings baselines are not supported on this site: it uses the libredfish \
             BMC backend; set bmc_backend = \"drivers\"",
        )),
    }
}

async fn require_recorded_class(
    txn: &mut sqlx::PgConnection,
    hardware_class: &str,
) -> Result<(), CarbideError> {
    if db::explored_endpoints::hardware_class_recorded(txn, hardware_class).await? {
        return Ok(());
    }
    Err(CarbideError::InvalidArgument(format!(
        "no explored endpoint reports hardware class '{hardware_class}'"
    )))
}

async fn refuse_fixed_settings(
    api: &Api,
    txn: &mut sqlx::PgConnection,
    hardware_class: &str,
    settings: &UefiSettingsDocument,
) -> Result<(), CarbideError> {
    let fixed = class_fixed_settings(api, txn, hardware_class).await?;
    let refused = fixed.covered_keys(&settings.attributes);
    if refused.is_empty() {
        return Ok(());
    }
    Err(CarbideError::InvalidArgument(format!(
        "NICo's drivers own {} on hardware class '{hardware_class}', so a baseline cannot set them",
        refused.join(", ")
    )))
}

async fn class_fixed_settings(
    api: &Api,
    txn: &mut sqlx::PgConnection,
    hardware_class: &str,
) -> Result<FixedBiosSettings, CarbideError> {
    let rules = api
        .runtime_config
        .driver_rules()
        .map_err(|error| CarbideError::internal(error.to_string()))?;
    let mut fixed = FixedBiosSettings::default();
    for endpoint in
        db::explored_endpoints::find_by_hardware_class(&mut *txn, hardware_class).await?
    {
        let Some(service_root) = &endpoint.report.service_root else {
            continue;
        };
        let identity = bmc_runtime::platform_identity(&endpoint.report);
        let endpoint_fixed = Drivers::select(&rules, &identity)
            .map_err(|error| (vec![selection_capability(&error)], error.to_string()))
            .and_then(|selection| {
                SelectedDrivers::<RedfishBmc>::resolve(&selection.drivers)
                    .reserved_bios_attributes()
                    .map_err(|unresolved| {
                        (unresolved.capabilities().collect(), unresolved.to_string())
                    })
            })
            .map_err(|(capabilities, cause)| {
                let capabilities: Vec<&str> =
                    capabilities.into_iter().map(Capability::as_str).collect();
                CarbideError::FailedPrecondition(format!(
                    "cannot tell which UEFI settings NICo's drivers own on hardware class \
                     '{hardware_class}': {}",
                    unresolved_drivers_reason(
                        endpoint.address,
                        service_root.vendor.as_deref(),
                        service_root.product.as_deref(),
                        &capabilities,
                        &cause,
                    )
                ))
            })?;
        fixed.extend(endpoint_fixed);
    }
    Ok(fixed)
}

fn selection_capability(error: &SelectError) -> Capability {
    match error {
        SelectError::Rules(SelectionError::Ambiguous { capability, .. }) => *capability,
        SelectError::Catalog(error) => error.capability(),
    }
}

async fn find_for_update(
    txn: &mut sqlx::PgConnection,
    hardware_class: &str,
) -> Result<UefiSettingsBaseline, CarbideError> {
    db::uefi_settings_baseline::find_for_update(txn, hardware_class)
        .await?
        .ok_or_else(|| not_found(hardware_class))
}

fn not_found(hardware_class: &str) -> CarbideError {
    CarbideError::NotFoundError {
        kind: KIND,
        id: hardware_class.to_string(),
    }
}
