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

//! Redfish firmware upload and inventory resources.
//!
//! Successful uploads return a 202 with both the task body and its Location.

use std::borrow::Cow;
use std::collections::HashMap;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::bmc_state::BmcState;
use crate::json::JsonExt;
use crate::redfish::ModelExt;
use crate::redfish::task_service::{task_json, task_uri};
use crate::state::bluefield::bfb::DpuOsImage;
use crate::state::update::firmware::FirmwareState;
use crate::state::update::tasks::FirmwareTask;
use crate::state::update::{BfbInstallRefused, UpdateModeConfig, UpdateServiceState};
use crate::{Callbacks, http, redfish};

pub(crate) fn resource<'a>() -> redfish::Resource<'a> {
    redfish::Resource {
        odata_id: Cow::Borrowed("/redfish/v1/UpdateService"),
        odata_type: Cow::Borrowed(redfish::schema::update_service::UpdateService::ODATA_TYPE),
        id: Cow::Borrowed("UpdateService"),
        name: Cow::Borrowed("Update Service"),
    }
}

pub(crate) fn builder(
    resource: &redfish::Resource,
) -> redfish::schema::update_service::UpdateService {
    redfish::schema::update_service::UpdateService::new(
        resource.odata_id.as_ref(),
        resource.id.as_ref(),
        resource.name.as_ref(),
    )
}

pub(crate) fn simple_update_target() -> String {
    format!("{}/Actions/UpdateService.SimpleUpdate", resource().odata_id)
}

/// AMI MegaRAC multipart upload endpoint (GenericAmi, DGX H100).
/// Also serves as the `MultipartHttpPushUri` advertised to GB200/GB300/Lenovo.
pub(crate) const MULTIPART_UPLOAD_PATH: &str = "/redfish/v1/UpdateService/upload";

pub(crate) fn add_routes<C: Callbacks>(r: Router<BmcState<C>>) -> Router<BmcState<C>> {
    const FW_INVENTORY_ID: &str = "{fw_inventory_id}";
    r.route(
        &resource().odata_id,
        get(get_update_service::<C>).post(update_firmware_multipart::<C>),
    )
    .route(
        &simple_update_target(),
        post(update_firmware_simple_update::<C>),
    )
    .route(MULTIPART_UPLOAD_PATH, post(update_firmware_multipart::<C>))
    .route(
        &redfish::software_inventory::firmware_inventory_collection().odata_id,
        get(get_firmware_inventory_collection::<C>),
    )
    .route(
        &redfish::software_inventory::firmware_inventory_resource(FW_INVENTORY_ID).odata_id,
        get(get_firmware_inventory_resource::<C>),
    )
}

/// Default delay before a simulated firmware task transitions to Completed.
pub(crate) const DEFAULT_TASK_COMPLETION_DELAY: Duration = Duration::from_secs(2);

/// Default random jitter added to the completion delay.
pub(crate) const DEFAULT_TASK_COMPLETION_JITTER: Duration = Duration::from_secs(1);

pub(crate) struct UpdateServiceConfig {
    pub(crate) firmware_inventory: Vec<redfish::software_inventory::SoftwareInventory>,
    /// Ordered map of `component_id → target_version` representing the expected
    /// upgrade sequence.  machine-a-tron populates this from
    /// `desired_firmware_versions`.  Uploads without explicit Targets peek the
    /// first entry (non-destructively).  The entry is removed only when
    /// `apply_staged_firmware` successfully stages the version on PowerOn.
    ///
    /// Using `IndexMap` (ordered, key-addressed) instead of `VecDeque` so that
    /// upload retries cannot lose the pending entry. Both peeking and looking up
    /// an explicit target leave the queue intact.
    pub(crate) pending_upgrades: IndexMap<String, String>,
    /// How long to wait before transitioning a task from `Running` to `Completed`.
    /// Add `task_completion_jitter` of random jitter to desynchronise resets
    /// across many simulated hosts in a load environment.
    pub(crate) task_completion_delay: Duration,
    pub(crate) task_completion_jitter: Duration,
    /// Which push URI to advertise in the UpdateService GET response.
    pub(crate) advertise_multipart_push_uri: bool,
    pub(crate) advertise_legacy_http_push_uri: bool,
    pub(crate) mode: UpdateModeConfig,
}

impl Default for UpdateServiceConfig {
    fn default() -> Self {
        Self {
            firmware_inventory: Vec::new(),
            pending_upgrades: IndexMap::new(),
            task_completion_delay: DEFAULT_TASK_COMPLETION_DELAY,
            task_completion_jitter: DEFAULT_TASK_COMPLETION_JITTER,
            advertise_multipart_push_uri: true,
            advertise_legacy_http_push_uri: false,
            mode: UpdateModeConfig::Generic,
        }
    }
}

impl UpdateServiceConfig {
    pub(crate) fn into_parts(self) -> (UpdateServiceState, UpdateServiceResources) {
        let mut inventory = HashMap::with_capacity(self.firmware_inventory.len());
        let mut active_versions = HashMap::with_capacity(self.firmware_inventory.len());
        for entry in self.firmware_inventory {
            let (id, version, metadata) = entry.into_parts();
            active_versions.insert(id.clone(), version);
            inventory.insert(id, metadata);
        }
        let updates = UpdateServiceState::new(
            FirmwareState::new(active_versions, self.pending_upgrades),
            self.mode,
            self.task_completion_delay,
            self.task_completion_jitter,
        );
        let resources = UpdateServiceResources {
            inventory,
            advertise_multipart_push_uri: self.advertise_multipart_push_uri,
            advertise_legacy_http_push_uri: self.advertise_legacy_http_push_uri,
        };
        (updates, resources)
    }

    pub(crate) fn apply_host_firmware_versions(
        &mut self,
        fw: &crate::machine_info::HostFirmwareVersions,
    ) {
        let UpdateModeConfig::HostFirmware(targets) = &self.mode else {
            return;
        };
        let mut upsert = |id: &str, version: &str| {
            if let Some(entry) = self.firmware_inventory.iter_mut().find(|e| e.id == id) {
                entry.set_version(version);
            } else {
                self.firmware_inventory.push(
                    redfish::software_inventory::builder(
                        &redfish::software_inventory::firmware_inventory_resource(id),
                    )
                    .version(version)
                    .build(),
                );
            }
        };
        if let Some(bmc) = &fw.bmc {
            upsert(&targets.bmc_inventory_id, bmc);
        }
        if let (Some(id), Some(uefi)) = (&targets.uefi_inventory_id, &fw.uefi) {
            upsert(id, uefi);
        }
    }
}

/// Inventory metadata and upload links served by the Redfish UpdateService.
pub(crate) struct UpdateServiceResources {
    inventory: HashMap<String, serde_json::Value>,
    advertise_multipart_push_uri: bool,
    advertise_legacy_http_push_uri: bool,
}

impl UpdateServiceResources {
    fn firmware_inventory(
        &self,
        id: &str,
        updates: &UpdateServiceState,
    ) -> Option<serde_json::Value> {
        let mut resource = self.inventory.get(id)?.clone();
        if let Some(version) = updates.firmware_version(id) {
            resource["Version"] = version.into();
        }
        Some(resource)
    }
}

/// Drain a request body frame-by-frame without buffering to avoid memory
/// pressure when handling large firmware images.  Errors are silently ignored
/// — the mock does not inspect the uploaded content.
async fn discard_body(body: Body) {
    use http_body_util::BodyExt as _;
    let mut body = body;
    while body.frame().await.is_some() {}
}

#[derive(Deserialize, Serialize, Default)]
struct SimpleUpdateRequest {
    #[serde(rename = "ImageURI")]
    image_uri: Option<String>,
    #[serde(rename = "Targets", default)]
    targets: Vec<String>,
    #[serde(rename = "TransferProtocol", skip_serializing_if = "Option::is_none")]
    transfer_protocol: Option<serde_json::Value>,
}

/// Advertise only the push URI(s) that this platform's BMC actually supports.
async fn get_update_service<C: Callbacks>(State(state): State<BmcState<C>>) -> Response {
    let resources = &state.update_service_resources;
    let mut b = builder(&resource()).firmware_inventory(
        redfish::software_inventory::firmware_inventory_collection()
            .odata_id
            .as_ref(),
    );
    if resources.advertise_multipart_push_uri {
        b = b.multipart_http_push_uri(MULTIPART_UPLOAD_PATH);
    }
    if resources.advertise_legacy_http_push_uri {
        b = b.http_push_uri(resource().odata_id.as_ref());
    }
    // Bound actions are not emitted by the server schema generator yet.
    b.into_json()
        .patch(json!({"Actions": {"#UpdateService.SimpleUpdate": {
            "target": simple_update_target(),
        }}}))
        .into_ok_response()
}

/// Redfish SimpleUpdate (Dell iDRAC, BFB/DPU path).
async fn update_firmware_simple_update<C: Callbacks>(
    State(state): State<BmcState<C>>,
    body: Option<axum::Json<SimpleUpdateRequest>>,
) -> Response {
    let request = body.map(|b| b.0).unwrap_or_default();

    // Infer component from the first Redfish target path.
    // e.g. `/redfish/v1/UpdateService/FirmwareInventory/HostBMC_0` → `HostBMC_0`
    let (component_id, target_version) = if let Some(id) = request
        .targets
        .first()
        .and_then(|t| t.rsplit('/').next())
        .map(str::to_owned)
    {
        if state.update_service_state.is_bfb_install_target(&id) {
            let Some(image_uri) = request.image_uri.as_deref() else {
                return http::bad_request("ImageURI is required to install a BFB");
            };
            let image = DpuOsImage::from_image_uri(image_uri);
            return match state.update_service_state.start_bfb_install(
                image,
                Some(json!(request).to_string()),
                state.callbacks.clone(),
                state.power_off_observer(),
            ) {
                Ok(task) => accepted_task_response(&task),
                Err(BfbInstallRefused::NoDpuOs) => http::not_found(),
                // bmcweb refuses an update while another is in progress this way.
                Err(BfbInstallRefused::RestartInProgress) => http::registry_error(
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "Base.1.13.0.ServiceTemporarilyUnavailable",
                    "The service is temporarily unavailable.  Retry in 30 seconds.",
                    &["30"],
                    "Wait for the indicated retry duration and retry the operation.",
                ),
            };
        }
        let Some(version) = state.update_service_state.explicit_target_version(&id) else {
            return http::not_found();
        };
        (id, version)
    } else {
        // No Targets: peek from the ordered map (same path as multipart).
        state
            .update_service_state
            .peek_pending()
            .unwrap_or_else(|| ("unknown".to_string(), String::new()))
    };

    upload_response(&state.update_service_state, &component_id, target_version)
}

/// Multipart upload (AMI `UpdateService/upload`, GB200/GB300 `MultipartHttpPushUri`).
async fn update_firmware_multipart<C: Callbacks>(
    State(state): State<BmcState<C>>,
    body: axum::extract::Request,
) -> Response {
    discard_body(body.into_body()).await;
    let (component_id, target_version) = state
        .update_service_state
        .peek_pending()
        .unwrap_or_else(|| ("unknown".to_string(), String::new()));
    upload_response(&state.update_service_state, &component_id, target_version)
}

/// Shared upload response helper.
///
/// Returns 202 Accepted with:
/// - `Location` header — consumed by Dell/DGX H100 to retrieve the task ID.
/// - Full Task JSON body in `Running` state — consumed by GB200/raw HttpPush paths.
fn upload_response(
    update_state: &std::sync::Arc<UpdateServiceState>,
    component_id: &str,
    target_version: String,
) -> Response {
    let task = update_state.record_upload(component_id, target_version);
    accepted_task_response(&task)
}

/// 202 Accepted with the task's `Location` and its JSON body.
fn accepted_task_response(task: &FirmwareTask) -> Response {
    // into_ok_response_with_location sets 200. Override it after insertion.
    let location = axum::http::HeaderValue::from_str(&task_uri(&task.id)).unwrap_or_else(|_| {
        axum::http::HeaderValue::from_static("/redfish/v1/TaskService/Tasks/0")
    });
    let mut response = task_json(task).into_ok_response_with_location(location);
    *response.status_mut() = axum::http::StatusCode::ACCEPTED;
    response
}

async fn get_firmware_inventory_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
) -> Response {
    let members = state
        .update_service_resources
        .inventory
        .keys()
        .map(|id| redfish::software_inventory::firmware_inventory_resource(id).entity_ref())
        .collect::<Vec<_>>();
    redfish::software_inventory::firmware_inventory_collection()
        .with_members(&members)
        .into_ok_response()
}

async fn get_firmware_inventory_resource<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(fw_inventory_id): Path<String>,
) -> Response {
    state
        .update_service_resources
        .firmware_inventory(&fw_inventory_id, &state.update_service_state)
        .map(|json| json.into_ok_response())
        .unwrap_or_else(http::not_found)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::redfish::software_inventory;
    use crate::state::bluefield::bfb::{DpuBootProgress, DpuOsStatus};
    use crate::state::update::HostFirmwareConfig;
    use crate::state::update::snapshot::PersistedDpuUpdate;
    use crate::state::update::tasks::BmcTaskState;

    #[test]
    fn firmware_inventory_preserves_absent_and_null_versions() {
        let absent = software_inventory::firmware_inventory_resource("NoVersion");
        let null = software_inventory::firmware_inventory_resource("NullVersion");
        let (updates, resources) = UpdateServiceConfig {
            firmware_inventory: vec![
                software_inventory::builder(&absent).build(),
                software_inventory::builder(&null).version_null().build(),
            ],
            ..Default::default()
        }
        .into_parts();

        let absent = resources.firmware_inventory("NoVersion", &updates).unwrap();
        let null = resources
            .firmware_inventory("NullVersion", &updates)
            .unwrap();
        assert!(absent.get("Version").is_none());
        assert_eq!(null.get("Version"), Some(&serde_json::Value::Null));
    }

    #[test]
    fn apply_host_firmware_versions_adds_and_overrides() {
        let mut config = UpdateServiceConfig {
            mode: UpdateModeConfig::HostFirmware(HostFirmwareConfig {
                bmc_inventory_id: "HostBMC_0".into(),
                uefi_inventory_id: Some("HostBIOS_0".into()),
            }),
            ..Default::default()
        };
        config.apply_host_firmware_versions(&crate::machine_info::HostFirmwareVersions {
            bmc: Some("24.09.17".into()),
            uefi: Some("01.05.03".into()),
        });
        assert_eq!(config.firmware_inventory.len(), 2);
        config.apply_host_firmware_versions(&crate::machine_info::HostFirmwareVersions {
            bmc: Some("24.10.00".into()),
            uefi: None,
        });
        assert_eq!(config.firmware_inventory.len(), 2);
        assert_eq!(
            config
                .firmware_inventory
                .iter()
                .find(|e| e.id == "HostBMC_0")
                .unwrap()
                .to_json()["Version"],
            "24.10.00"
        );
        assert_eq!(
            config
                .firmware_inventory
                .iter()
                .find(|e| e.id == "HostBIOS_0")
                .unwrap()
                .to_json()["Version"],
            "01.05.03"
        );
    }

    #[test]
    fn apply_host_firmware_versions_is_noop_in_generic_mode() {
        let mut config = UpdateServiceConfig::default();
        config.apply_host_firmware_versions(&crate::machine_info::HostFirmwareVersions {
            bmc: Some("24.09.17".into()),
            uefi: Some("01.05.03".into()),
        });
        assert!(
            config.firmware_inventory.is_empty(),
            "no IDs → no inventory entries added"
        );
    }

    use axum::body::to_bytes;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    use crate::machine_info::HostFirmwareVersions;
    use crate::test_support::{TestBmcConfig, create_test_bmc, host_info};
    use crate::{HardwareType, MachineRouterOptions};

    fn make_router(
        bmc_current: &str,
        bmc_desired: &str,
    ) -> (
        axum::Router,
        crate::bmc_state::BmcState<crate::test_support::TestCallbacks>,
    ) {
        make_router_with_uefi(bmc_current, bmc_desired, None, None)
    }

    fn make_router_with_uefi(
        bmc_current: &str,
        bmc_desired: &str,
        uefi_current: Option<&str>,
        uefi_desired: Option<&str>,
    ) -> (
        axum::Router,
        crate::bmc_state::BmcState<crate::test_support::TestCallbacks>,
    ) {
        make_platform_router(
            HardwareType::GenericAmi,
            bmc_current,
            bmc_desired,
            uefi_current,
            uefi_desired,
        )
    }

    fn make_platform_router(
        hw_type: HardwareType,
        bmc_current: &str,
        bmc_desired: &str,
        uefi_current: Option<&str>,
        uefi_desired: Option<&str>,
    ) -> (
        axum::Router,
        crate::bmc_state::BmcState<crate::test_support::TestCallbacks>,
    ) {
        let info = host_info(hw_type);
        let info = if let crate::MachineInfo::Host(mut h) = info {
            h.initial_host_firmware = Some(HostFirmwareVersions {
                bmc: Some(bmc_current.into()),
                uefi: uefi_current.map(Into::into),
            });
            h.desired_host_firmware = Some(HostFirmwareVersions {
                bmc: Some(bmc_desired.into()),
                uefi: uefi_desired.map(Into::into),
            });
            crate::MachineInfo::Host(h)
        } else {
            info
        };
        create_test_bmc(
            &info,
            TestBmcConfig::default(),
            "test".into(),
            false,
            MachineRouterOptions::default(),
        )
    }

    async fn get_json(r: &axum::Router, path: &str) -> serde_json::Value {
        let resp = r
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET {path}");
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    async fn post_empty(r: &axum::Router, path: &str) -> axum::response::Response {
        r.clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn update_service_advertises_multipart_push_uri_for_ami() {
        // GenericAmi only advertises MultipartHttpPushUri (not HttpPushUri).
        let (router, _) = make_router("24.09.17", "24.10.00");
        let svc = get_json(&router, "/redfish/v1/UpdateService").await;
        assert_eq!(svc["MultipartHttpPushUri"], MULTIPART_UPLOAD_PATH);
        assert!(
            svc["HttpPushUri"].is_null(),
            "GenericAmi must not advertise HttpPushUri"
        );
    }

    #[tokio::test]
    async fn upload_returns_202_with_location_and_running_task_body() {
        let (router, state) = make_router("24.09.17", "24.10.00");
        let resp = post_empty(&router, MULTIPART_UPLOAD_PATH).await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let location = resp.headers()["Location"].to_str().unwrap().to_owned();
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(body["@odata.id"], location);
        assert_eq!(body["@odata.type"], redfish::schema::task::Task::ODATA_TYPE);
        assert_eq!(body["TaskMonitor"], format!("{location}/Monitor"));
        assert!(body.get("Payload").is_none());
        assert!(body.get("HidePayload").is_none());
        assert_eq!(body["TaskState"], "Running");
        assert_eq!(body["PercentComplete"], 0);
        let snapshot = state.snapshot_source().effect_snapshot().unwrap();
        assert_eq!(
            snapshot.tasks[body["Id"].as_str().unwrap()],
            BmcTaskState::Running
        );
        assert_eq!(
            body["TaskStatus"], "OK",
            "Running task must not emit Warning"
        );
    }

    #[tokio::test]
    async fn full_upgrade_lifecycle_via_multipart() {
        let (router, bmc_state) = make_router("24.09.17", "24.10.00");

        let inv = get_json(
            &router,
            "/redfish/v1/UpdateService/FirmwareInventory/HostBMC_0",
        )
        .await;
        assert_eq!(inv["Version"], "24.09.17");

        let accepted = post_empty(&router, MULTIPART_UPLOAD_PATH).await;
        let task_uri = accepted.headers()["Location"].to_str().unwrap();

        // Still old — task is Running.
        let inv = get_json(
            &router,
            "/redfish/v1/UpdateService/FirmwareInventory/HostBMC_0",
        )
        .await;
        assert_eq!(
            inv["Version"], "24.09.17",
            "must stay old while task is Running"
        );

        // Force-complete the task. Update state tests cover the asynchronous transition.
        bmc_state.update_service_state.complete_all_tasks_for_test();
        let completed = get_json(&router, task_uri).await;
        assert_eq!(completed["TaskState"], "Completed");
        assert_eq!(completed["TaskStatus"], "OK");
        assert_eq!(completed["PercentComplete"], 100);

        bmc_state.on_event(&crate::bmc_state::BmcEvent::PowerOn);

        let inv = get_json(
            &router,
            "/redfish/v1/UpdateService/FirmwareInventory/HostBMC_0",
        )
        .await;
        assert_eq!(inv["Version"], "24.10.00");
    }

    #[tokio::test]
    async fn gb200_upgrades_bmc_and_uefi_independently() {
        let (hw_type, bmc_id, uefi_id) = (HardwareType::WiwynnGB200Nvl, "FW_BMC_0", "HGX_FW_CPU_0");
        for multipart in [false, true] {
            let (router, state) = make_platform_router(
                hw_type,
                "bmc-old",
                "bmc-new",
                Some("uefi-old"),
                Some("uefi-new"),
            );
            let bmc_path = format!("/redfish/v1/UpdateService/FirmwareInventory/{bmc_id}");
            let uefi_path = format!("/redfish/v1/UpdateService/FirmwareInventory/{uefi_id}");
            let service = get_json(&router, "/redfish/v1/UpdateService").await;
            assert_eq!(service["MultipartHttpPushUri"], MULTIPART_UPLOAD_PATH);
            state.on_event(&crate::bmc_state::BmcEvent::PowerOn);
            assert_eq!(get_json(&router, &bmc_path).await["Version"], "bmc-old");
            assert_eq!(get_json(&router, &uefi_path).await["Version"], "uefi-old");

            for (path, old, new) in [
                (&bmc_path, "bmc-old", "bmc-new"),
                (&uefi_path, "uefi-old", "uefi-new"),
            ] {
                let response = if multipart {
                    post_empty(&router, MULTIPART_UPLOAD_PATH).await
                } else {
                    router
                        .clone()
                        .oneshot(
                            Request::builder()
                                .method(Method::POST)
                                .uri(simple_update_target())
                                .header("Content-Type", "application/json")
                                .body(axum::body::Body::from(
                                    serde_json::json!({"Targets": [path]}).to_string(),
                                ))
                                .unwrap(),
                        )
                        .await
                        .unwrap()
                };
                assert_eq!(response.status(), StatusCode::ACCEPTED, "{hw_type:?}");
                let task_path = response.headers()["Location"].to_str().unwrap().to_owned();
                assert_eq!(get_json(&router, &task_path).await["TaskState"], "Running");
                let reset = "/redfish/v1/Managers/BMC_0/Actions/Manager.Reset";
                assert_eq!(post_empty(&router, reset).await.status(), StatusCode::OK);
                assert_eq!(get_json(&router, path).await["Version"], old);
                state.update_service_state.complete_all_tasks_for_test();
                assert_eq!(
                    get_json(&router, &task_path).await["TaskState"],
                    "Completed"
                );
                let event = if path == &bmc_path {
                    "BMC reset"
                } else {
                    "host power-on"
                };
                assert_eq!(
                    get_json(&router, &task_path).await["Messages"][0]["Message"],
                    format!("Firmware staged; version will be applied after the next {event}."),
                    "{hw_type:?} {path}"
                );
                assert_eq!(get_json(&router, path).await["Version"], old);
                assert_eq!(post_empty(&router, reset).await.status(), StatusCode::OK);
                if path == &uefi_path {
                    assert_eq!(get_json(&router, path).await["Version"], old);
                    state.on_event(&crate::bmc_state::BmcEvent::PowerOn);
                }
                assert_eq!(get_json(&router, path).await["Version"], new);
                // A poll after activation still reads this task's own record.
                let task = get_json(&router, &task_path).await;
                assert_eq!(task["TaskState"], "Completed");
                assert_eq!(
                    task["Messages"][0]["Message"],
                    format!("Firmware staged; version will be applied after the next {event}.")
                );
                if path == &bmc_path {
                    assert_eq!(get_json(&router, &uefi_path).await["Version"], "uefi-old");
                }
            }
            assert_eq!(get_json(&router, &bmc_path).await["Version"], "bmc-new");
            assert_eq!(get_json(&router, &uefi_path).await["Version"], "uefi-new");
        }
    }

    #[tokio::test]
    async fn initial_power_on_does_not_apply_staged_firmware() {
        let (_, bmc_state) = make_router("24.09.17", "24.10.00");
        bmc_state.on_event(&crate::bmc_state::BmcEvent::PowerOn);
        let inv = bmc_state
            .update_service_state
            .firmware_version("HostBMC_0")
            .unwrap();
        assert_eq!(inv, "24.09.17");
    }

    /// SimpleUpdate with explicit Targets must not consume the pending_upgrades
    /// map — a follow-up multipart upload should still peek BMC from the map.
    /// The BIOS entry is never uploaded so it retains its initial version.
    #[tokio::test]
    async fn simple_update_with_targets_does_not_consume_queue() {
        let (router, bmc_state) =
            make_router_with_uefi("24.09.17", "24.10.00", Some("01.05.03"), Some("01.06.00"));

        // SimpleUpdate targeting BMC explicitly — must NOT consume queue.
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(simple_update_target())
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"Targets":["/redfish/v1/UpdateService/FirmwareInventory/HostBMC_0"]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        // Multipart upload — peeks BMC from the map (SimpleUpdate did not consume it).
        let resp = post_empty(&router, MULTIPART_UPLOAD_PATH).await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        bmc_state.update_service_state.complete_all_tasks_for_test();
        bmc_state.on_event(&crate::bmc_state::BmcEvent::PowerOn);

        // BMC upgraded (both SimpleUpdate and multipart created tasks for it).
        let bmc = get_json(
            &router,
            "/redfish/v1/UpdateService/FirmwareInventory/HostBMC_0",
        )
        .await;
        assert_eq!(bmc["Version"], "24.10.00");

        // BIOS was never uploaded — must retain the initial version.
        let bios = get_json(
            &router,
            "/redfish/v1/UpdateService/FirmwareInventory/HostBIOS_0",
        )
        .await;
        assert_eq!(
            bios["Version"], "01.05.03",
            "BIOS was never uploaded; must be unchanged"
        );
    }

    const PRE_INGESTION_URI: &str =
        "carbide-pxe.forge//public/blobs/internal/aarch64/preingestion.bfb";
    const MANAGED_URI: &str = "carbide-pxe.forge//public/blobs/internal/aarch64/forge.bfb";

    fn dpu_os_state(delay: Duration) -> Arc<UpdateServiceState> {
        Arc::new(
            UpdateServiceConfig {
                task_completion_delay: delay,
                task_completion_jitter: Duration::ZERO,
                mode: UpdateModeConfig::BlueField {
                    bfb_install_target: "DPU_OS",
                },
                ..Default::default()
            }
            .into_parts()
            .0,
        )
    }

    fn task_state(state: &UpdateServiceState, task_path: &str) -> &'static str {
        state
            .find_task(task_path.rsplit('/').next().unwrap())
            .unwrap()
            .state
            .observed()
            .as_str()
    }

    #[test]
    fn bfb_image_kind_follows_the_image_file_name() {
        for (image_uri, expected) in [
            (PRE_INGESTION_URI, DpuOsImage::PreIngestion),
            (MANAGED_URI, DpuOsImage::Managed),
            (
                "http://dpf-bfb-registry/bfb/dpf-operator-system-bf-bundle.bfb",
                DpuOsImage::Managed,
            ),
        ] {
            assert_eq!(
                DpuOsImage::from_image_uri(image_uri),
                expected,
                "{image_uri}"
            );
        }
    }

    /// A power-on during the transfer is not the install's restart, so the
    /// image stays and the task keeps running.
    #[tokio::test(start_paused = true)]
    async fn bfb_install_ignores_power_on_before_its_restart() {
        let state = dpu_os_state(Duration::from_secs(600));
        let task_path = state
            .start_bfb_install::<crate::test_support::TestCallbacks>(
                DpuOsImage::PreIngestion,
                None,
                None,
                || false,
            )
            .map(|task| task_uri(&task.id))
            .unwrap();
        tokio::task::yield_now().await;
        state.on_dpu_power_on();
        assert_eq!(task_state(&state, &task_path), "Running");
        assert_eq!(
            state.dpu_os_status(),
            Some(DpuOsStatus {
                image: None,
                generation: 0
            })
        );
    }

    /// Without DPU power control the BMC cannot restart the DPU, so the task
    /// fails and no later power-on installs the image.
    #[tokio::test(start_paused = true)]
    async fn bfb_install_fails_when_the_dpu_cannot_restart() {
        let state = dpu_os_state(Duration::ZERO);
        let task_path = state
            .start_bfb_install::<crate::test_support::TestCallbacks>(
                DpuOsImage::PreIngestion,
                None,
                None,
                || false,
            )
            .map(|task| task_uri(&task.id))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
        let task = state
            .find_task(task_path.rsplit('/').next().unwrap())
            .unwrap();
        let task = task_json(&task);
        assert_eq!(task["TaskState"], "Exception");
        assert_eq!(task["TaskStatus"], "Critical");
        assert_eq!(
            state.task_states()[task_path.rsplit('/').next().unwrap()],
            BmcTaskState::Exception
        );
        state.on_dpu_power_on();
        assert_eq!(state.dpu_os_status().unwrap().image, None);
    }

    /// Power control that parks each restart until the test releases it, so
    /// a request can arrive after the restart was admitted but before the
    /// backend received it.
    #[derive(Default)]
    struct GatedRestart {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        restarts: std::sync::atomic::AtomicUsize,
        fail: bool,
    }

    impl Callbacks for GatedRestart {
        async fn computer_system_reset(
            &self,
            _reset_type: crate::ResourceResetType,
        ) -> Result<(), crate::ActionError> {
            self.entered.notify_one();
            self.release.notified().await;
            self.restarts.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                Err(crate::ActionError::Internal(eyre::eyre!(
                    "restart rejected"
                )))
            } else {
                Ok(())
            }
        }

        fn state_refresh_indication(&self) {}
    }

    /// Once an install's restart is admitted, a replacement is refused, so
    /// the only restart the DPU receives belongs to the install that lands.
    #[tokio::test]
    async fn replacement_during_restart_dispatch_is_refused() {
        let state = dpu_os_state(Duration::ZERO);
        let power = Arc::new(GatedRestart::default());
        let first = state
            .start_bfb_install(DpuOsImage::PreIngestion, None, Some(power.clone()), || {
                false
            })
            .map(|task| task_uri(&task.id))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), power.entered.notified())
            .await
            .expect("restart dispatch started");

        assert!(matches!(
            state.start_bfb_install(DpuOsImage::Managed, None, Some(power.clone()), || false),
            Err(BfbInstallRefused::RestartInProgress)
        ));
        power.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            while power.restarts.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("restart dispatched");
        assert_eq!(
            state.task_states().len(),
            1,
            "the refused install has no task"
        );
        state.on_dpu_power_on();
        assert_eq!(task_state(&state, &first), "Completed");
        assert_eq!(
            state.dpu_os_status(),
            Some(DpuOsStatus {
                image: Some(DpuOsImage::PreIngestion),
                generation: 1
            })
        );
        // The landed install no longer owns the DPU.
        assert!(
            state
                .start_bfb_install(DpuOsImage::Managed, None, Some(power.clone()), || false)
                .is_ok()
        );
        assert_eq!(power.restarts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dpu_os_status_source_reads_without_keeping_the_bmc_alive() {
        let state = dpu_os_state(Duration::ZERO);
        let source = state.dpu_os_status_source();
        state.record_dpu_os_image(Some(DpuOsImage::PreIngestion));
        assert_eq!(
            source.status(),
            Some(DpuOsStatus {
                image: Some(DpuOsImage::PreIngestion),
                generation: 1
            })
        );
        drop(state);
        assert_eq!(source.status(), None);
    }

    #[test]
    fn boot_progress_reports_running_only_for_the_booted_generation() {
        let state = dpu_os_state(Duration::ZERO);
        assert_eq!(state.dpu_boot_progress(true), None, "no boot observed yet");
        state.record_dpu_os_image(Some(DpuOsImage::Managed));
        state.on_dpu_power_on();
        assert!(matches!(
            state.dpu_boot_progress(true),
            Some(DpuBootProgress::BootStarted(_))
        ));
        state.on_dpu_boot_completed();
        assert!(matches!(
            state.dpu_boot_progress(true),
            Some(DpuBootProgress::Running(_))
        ));
        assert_eq!(state.dpu_boot_progress(false), Some(DpuBootProgress::Off));
        // An image change without a reboot leaves the running OS stale.
        state.record_dpu_os_image(Some(DpuOsImage::PreIngestion));
        assert!(matches!(
            state.dpu_boot_progress(true),
            Some(DpuBootProgress::BootStarted(_))
        ));
        // A boot with an empty disk never reaches a running OS.
        state.record_dpu_os_image(None);
        state.on_dpu_power_on();
        state.on_dpu_boot_completed();
        assert!(matches!(
            state.dpu_boot_progress(true),
            Some(DpuBootProgress::BootStarted(_))
        ));
    }

    fn bluefield3_dpu_info() -> crate::MachineInfo {
        let mut pool = crate::test_support::TEST_MAC_POOL.lock().unwrap();
        crate::MachineInfo::Dpu(crate::DpuMachineInfo::new(
            HardwareType::DellPowerEdgeR750,
            &mut pool,
            crate::DpuSettings {
                firmware_versions: dpu_firmware("old"),
                ..Default::default()
            },
        ))
    }

    fn dpu_firmware(version: &str) -> crate::DpuFirmwareVersions {
        crate::DpuFirmwareVersions {
            bmc: Some(format!("bmc-{version}")),
            cec: Some(format!("cec-{version}")),
            nic: Some(format!("nic-{version}")),
            ..Default::default()
        }
    }

    /// The versions NICo checks after a DPU install.
    async fn assert_dpu_firmware(router: &axum::Router, version: &str) {
        for (id, component) in [
            ("BMC_Firmware", "bmc"),
            ("Bluefield_FW_ERoT", "cec"),
            ("DPU_NIC", "nic"),
        ] {
            let path = software_inventory::firmware_inventory_resource(id).odata_id;
            assert_eq!(
                get_json(router, &path).await["Version"],
                format!("{component}-{version}"),
                "{id}"
            );
        }
    }

    fn bluefield3_dpu_bmc() -> (
        axum::Router,
        crate::bmc_state::BmcState<crate::test_support::TestCallbacks>,
    ) {
        let machine_info = bluefield3_dpu_info();
        let (router, state) = create_test_bmc(
            &machine_info,
            TestBmcConfig::default(),
            "test-dpu".into(),
            false,
            MachineRouterOptions {
                firmware_upgrade_duration: Some(Duration::ZERO),
                ..Default::default()
            },
        );
        let crate::MachineInfo::Dpu(dpu) = &machine_info else {
            unreachable!("the helper builds a DPU");
        };
        state
            .update_service_state
            .set_bfb_firmware(dpu.bfb_firmware(&dpu_firmware("new")));
        (router, state)
    }

    async fn post_bfb(router: &axum::Router) -> (StatusCode, String) {
        let response = router
            .clone()
            .oneshot(
                Request::post(simple_update_target())
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"ImageURI": MANAGED_URI,
                "Targets": ["/redfish/v1/UpdateService/FirmwareInventory/DPU_OS"]})
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let location = response
            .headers()
            .get("location")
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        (status, location)
    }

    #[tokio::test]
    async fn stale_snapshot_restores_keep_old_tasks_but_never_reuse_the_allocator() {
        let (router, original) = bluefield3_dpu_bmc();
        let mut old = String::new();
        // A retained old-epoch counter can exceed the new epoch's counter.
        for count in 1..=2 {
            let (status, path) = post_bfb(&router).await;
            assert_eq!(status, StatusCode::ACCEPTED);
            original
                .callbacks
                .as_ref()
                .unwrap()
                .wait_for_command_count(count)
                .await;
            original.on_event(&crate::BmcEvent::PowerOn);
            old = path;
        }
        let snapshot = original.persisted();
        let mut issued = std::collections::HashSet::new();
        for _ in 0..2 {
            let (router, restored) = bluefield3_dpu_bmc();
            restored.restore_persisted(&snapshot).unwrap();
            let (status, new) = post_bfb(&router).await;
            assert_eq!(status, StatusCode::ACCEPTED);
            assert_ne!(new, old);
            assert!(
                issued.insert(new),
                "a stale snapshot reused an unsaved task ID"
            );
            assert_eq!(get_json(&router, &old).await["TaskState"], "Completed");
            // A new snapshot contains tasks from both epochs and must validate.
            let saved = restored.persisted();
            saved.validate().unwrap();
            let (_, again) = bluefield3_dpu_bmc();
            again.restore_persisted(&saved).unwrap();
        }
    }

    #[tokio::test]
    async fn non_dpu_bmc_rejects_the_dpu_os_target() {
        let (router, state) = create_test_bmc(
            &crate::test_support::host_info(HardwareType::WiwynnGB200Nvl),
            TestBmcConfig::default(),
            "host".into(),
            false,
            Default::default(),
        );
        let (status, _) = post_bfb(&router).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(state.update_service_state.task_states().is_empty());
    }

    /// Backend validation can lead or lag the BMC's published power state.
    #[tokio::test]
    async fn bfb_restart_recovers_from_both_power_observation_lags() {
        use nv_redfish::resource::PowerState;
        struct Backend {
            power: std::sync::Mutex<PowerState>,
            commands: std::sync::Mutex<Vec<crate::ResourceResetType>>,
            internal_failure: bool,
        }
        impl Callbacks for Backend {
            async fn computer_system_reset(
                &self,
                request: crate::ResourceResetType,
            ) -> Result<(), crate::ActionError> {
                self.commands.lock().unwrap().push(request);
                if self.internal_failure {
                    return Err(crate::ActionError::Internal(eyre::eyre!(
                        "backend unavailable"
                    )));
                }
                let mut power = self.power.lock().unwrap();
                // Deliberately reject a stale power decision to exercise fallback.
                if matches!(
                    (*power, request),
                    (PowerState::Off, crate::ResourceResetType::ForceRestart)
                        | (PowerState::On, crate::ResourceResetType::On)
                ) {
                    return Err(crate::ActionError::BadRequest(eyre::eyre!(
                        "injected power state mismatch"
                    )));
                }
                *power = PowerState::On;
                Ok(())
            }
            fn state_refresh_indication(&self) {}
        }
        for (actual, observed, internal_failure, expected) in [
            (
                PowerState::Off,
                PowerState::On,
                false,
                vec![
                    crate::ResourceResetType::ForceRestart,
                    crate::ResourceResetType::On,
                ],
            ),
            (
                PowerState::On,
                PowerState::Off,
                false,
                vec![
                    crate::ResourceResetType::On,
                    crate::ResourceResetType::ForceRestart,
                ],
            ),
            (
                PowerState::Off,
                PowerState::On,
                true,
                vec![crate::ResourceResetType::ForceRestart],
            ),
        ] {
            let backend = Arc::new(Backend {
                power: std::sync::Mutex::new(actual),
                commands: Default::default(),
                internal_failure,
            });
            let (router, state) = crate::machine_router(
                &bluefield3_dpu_info(),
                backend.clone(),
                "lagging-power".into(),
                false,
                MachineRouterOptions {
                    firmware_upgrade_duration: Some(Duration::ZERO),
                    ..Default::default()
                },
            );
            state.system_state.set_power_state(observed);
            let (status, path) = post_bfb(&router).await;
            assert_eq!(status, StatusCode::ACCEPTED);
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let finished = if internal_failure {
                        task_state(&state.update_service_state, &path) == "Exception"
                    } else {
                        backend.commands.lock().unwrap().len() == expected.len()
                            && *backend.power.lock().unwrap() == PowerState::On
                    };
                    if finished {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(*backend.commands.lock().unwrap(), expected);
            state.on_event(&crate::BmcEvent::PowerOn);
            if internal_failure {
                assert_eq!(get_json(&router, &path).await["TaskState"], "Exception");
                assert_eq!(
                    state.update_service_state.dpu_os_status().unwrap().image,
                    None
                );
            } else {
                assert_eq!(*backend.power.lock().unwrap(), PowerState::On);
                assert_eq!(get_json(&router, &path).await["TaskState"], "Completed");
                assert_eq!(
                    state.update_service_state.dpu_os_status().unwrap().image,
                    Some(DpuOsImage::Managed)
                );
            }
        }
    }

    /// Restore both transfer and admitted-restart snapshots. Startup power-on
    /// cannot finish the task before the recovered worker dispatches its restart.
    // Submit the refusal probe before the spawned worker runs, so it exercises
    // the recovery fence rather than an already-admitted restart.
    #[tokio::test(flavor = "current_thread")]
    async fn bfb_snapshot_resumes_the_original_task_and_keeps_completed_history() {
        for admitted in [false, true] {
            let delay = if admitted {
                Duration::ZERO
            } else {
                Duration::from_secs(600)
            };
            let old = dpu_os_state(delay);
            let power = Arc::new(GatedRestart::default());
            let path = old
                .start_bfb_install(DpuOsImage::PreIngestion, None, Some(power.clone()), || {
                    false
                })
                .map(|task| task_uri(&task.id))
                .unwrap();
            if admitted {
                tokio::time::timeout(Duration::from_secs(5), power.entered.notified())
                    .await
                    .expect("restart dispatch started");
                power.release.notify_one();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while old.dpu_restart_admission_pending() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("restart admitted");
            }
            let saved = old.persisted_dpu_update().unwrap();
            let saved: PersistedDpuUpdate =
                serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
            let (router, restored) = bluefield3_dpu_bmc();
            let mut snapshot = restored.persisted();
            // Use the public snapshot format, including its pre-mutation validation.
            let mut json = serde_json::to_value(&snapshot).unwrap();
            json["dpu_update"] = serde_json::to_value(saved).unwrap();
            snapshot = serde_json::from_value(json).unwrap();
            restored.restore_persisted(&snapshot).unwrap();
            let (status, _) = post_bfb(&router).await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "recovery owns the install"
            );
            let live = restored.persisted();
            let round_trip = serde_json::from_str(&serde_json::to_string(&live).unwrap()).unwrap();
            assert!(
                live == round_trip,
                "runtime recovery fence must not affect snapshot equality"
            );
            restored.on_event(&crate::BmcEvent::PowerOn);
            assert_eq!(get_json(&router, &path).await["TaskState"], "Running");
            assert_eq!(
                restored
                    .update_service_state
                    .dpu_os_status()
                    .unwrap()
                    .generation,
                0
            );
            restored
                .callbacks
                .as_ref()
                .unwrap()
                .wait_for_command_count(1)
                .await;
            assert_eq!(
                restored
                    .callbacks
                    .as_ref()
                    .unwrap()
                    .commands
                    .lock()
                    .unwrap()
                    .as_slice(),
                &[crate::ResourceResetType::ForceRestart],
                "recovered On DPU must restart"
            );
            restored.on_event(&crate::BmcEvent::PowerOn);
            let expected = DpuOsStatus {
                image: Some(DpuOsImage::PreIngestion),
                generation: 1,
            };
            assert_eq!(get_json(&router, &path).await["TaskState"], "Completed");
            assert_eq!(
                restored.update_service_state.dpu_os_status(),
                Some(expected)
            );
            let completed = restored.persisted();
            let (fresh_router, fresh) = bluefield3_dpu_bmc();
            fresh.restore_persisted(&completed).unwrap();
            fresh.on_event(&crate::BmcEvent::PowerOn);
            fresh.on_event(&crate::BmcEvent::PowerOn);
            assert_eq!(
                get_json(&fresh_router, &path).await["TaskState"],
                "Completed"
            );
            assert_eq!(fresh.update_service_state.dpu_os_status(), Some(expected));
            assert_dpu_firmware(&fresh_router, "new").await;
            assert!(
                fresh
                    .callbacks
                    .as_ref()
                    .unwrap()
                    .commands
                    .lock()
                    .unwrap()
                    .is_empty()
            );
            let next = fresh
                .update_service_state
                .record_upload("DPU_SYS_IMAGE", String::new())
                .id;
            assert_ne!(next, path.rsplit('/').next().unwrap());
        }
    }

    #[tokio::test]
    async fn bfb_recovery_waits_for_restart_admission_before_publishing_completion() {
        for fail in [true, false] {
            let old = dpu_os_state(Duration::from_secs(600));
            let path = old
                .start_bfb_install::<crate::test_support::TestCallbacks>(
                    DpuOsImage::PreIngestion,
                    None,
                    None,
                    || false,
                )
                .map(|task| task_uri(&task.id))
                .unwrap();
            let gate = Arc::new(GatedRestart {
                fail,
                ..Default::default()
            });
            let (_, restored) = crate::machine_router(
                &bluefield3_dpu_info(),
                gate.clone(),
                "recovery-admission".into(),
                false,
                MachineRouterOptions {
                    firmware_upgrade_duration: Some(Duration::ZERO),
                    ..Default::default()
                },
            );
            let mut snapshot = serde_json::to_value(restored.persisted()).unwrap();
            snapshot["dpu_update"] =
                serde_json::to_value(old.persisted_dpu_update().unwrap()).unwrap();
            restored
                .restore_persisted(&serde_json::from_value(snapshot).unwrap())
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
                .await
                .unwrap();
            restored.on_event(&crate::BmcEvent::PowerOn);
            restored.on_event(&crate::BmcEvent::BootCompleted);
            let while_pending = task_state(&restored.update_service_state, &path);
            let disk_while_pending = restored.update_service_state.dpu_os_status().unwrap();
            let pending_snapshot = restored.persisted();
            let round_trip =
                serde_json::from_value(serde_json::to_value(&pending_snapshot).unwrap()).unwrap();
            assert!(
                pending_snapshot == round_trip,
                "runtime dispatch events changed portable snapshot equality"
            );
            gate.release.notify_one();
            tokio::time::timeout(Duration::from_secs(2), async {
                while gate.restarts.load(Ordering::SeqCst) == 0
                    || task_state(&restored.update_service_state, &path) == "Running"
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                task_state(&restored.update_service_state, &path),
                if fail { "Exception" } else { "Completed" }
            );
            assert_eq!(
                while_pending, "Running",
                "unaccepted restart published completion"
            );
            assert_eq!(
                disk_while_pending,
                DpuOsStatus {
                    image: None,
                    generation: 0
                }
            );
            let expected = if fail {
                DpuOsStatus {
                    image: None,
                    generation: 0,
                }
            } else {
                DpuOsStatus {
                    image: Some(DpuOsImage::PreIngestion),
                    generation: 1,
                }
            };
            assert_eq!(
                restored.update_service_state.dpu_os_status(),
                Some(expected)
            );
            if !fail {
                assert!(matches!(
                    restored.update_service_state.dpu_boot_progress(true),
                    Some(DpuBootProgress::Running(_))
                ));
            }
            restored.on_event(&crate::BmcEvent::PowerOn);
            assert_eq!(
                restored.update_service_state.dpu_os_status(),
                Some(expected)
            );
        }
    }

    #[tokio::test]
    async fn invalid_dpu_snapshots_do_not_mutate_any_bmc_resources() {
        let state = dpu_os_state(Duration::from_secs(600));
        let path = state
            .start_bfb_install::<crate::test_support::TestCallbacks>(
                DpuOsImage::Managed,
                None,
                None,
                || false,
            )
            .map(|task| task_uri(&task.id))
            .unwrap();
        let saved = serde_json::to_value(state.persisted_dpu_update().unwrap()).unwrap();
        for defect in ["duplicate", "counter", "missing task", "profile"] {
            let (_, target) = bluefield3_dpu_bmc();
            let before = target.persisted();
            let mut update = saved.clone();
            match defect {
                "duplicate" => {
                    let tasks = update["tasks"].as_array_mut().unwrap();
                    tasks.push(tasks[0].clone());
                }
                "counter" => update["next_task_id"] = json!(1),
                "missing task" => update["tasks"] = json!([]),
                "profile" => {}
                _ => unreachable!(),
            }
            let mut json = serde_json::to_value(&before).unwrap();
            json["dpu_update"] = update;
            let invalid = serde_json::from_value(json).unwrap();
            if defect == "profile" {
                let (_, host) = create_test_bmc(
                    &crate::test_support::host_info(HardwareType::WiwynnGB200Nvl),
                    TestBmcConfig::default(),
                    "host".into(),
                    false,
                    MachineRouterOptions::default(),
                );
                let host_before = host.persisted();
                let mut json = serde_json::to_value(&host_before).unwrap();
                json["dpu_update"] = saved.clone();
                assert!(
                    host.restore_persisted(&serde_json::from_value(json).unwrap())
                        .is_err()
                );
                assert!(host.persisted() == host_before);
            } else {
                assert!(target.restore_persisted(&invalid).is_err(), "{defect}");
                assert!(target.persisted() == before, "{defect}");
            }
        }
        assert_eq!(task_state(&state, &path), "Running");
        // Legacy snapshots have no update field and keep the fresh disk defaults.
        let (_, target) = bluefield3_dpu_bmc();
        let mut legacy = serde_json::to_value(target.persisted()).unwrap();
        legacy.as_object_mut().unwrap().remove("dpu_update");
        target
            .restore_persisted(&serde_json::from_value(legacy).unwrap())
            .unwrap();
        assert_eq!(
            target.update_service_state.dpu_os_status().unwrap().image,
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_a_bmc_cancels_its_delayed_bfb_restart() {
        let state = dpu_os_state(Duration::from_secs(10));
        let power = Arc::new(GatedRestart::default());
        let source = state.dpu_os_status_source();
        state
            .start_bfb_install(DpuOsImage::Managed, None, Some(power.clone()), || false)
            .unwrap();
        drop(state);
        assert_eq!(source.status(), None);
        tokio::time::sleep(Duration::from_secs(11)).await;
        assert_eq!(power.restarts.load(Ordering::SeqCst), 0);
        assert!(
            tokio::time::timeout(Duration::from_millis(1), power.entered.notified())
                .await
                .is_err()
        );
    }

    /// Drive a BFB install through the Redfish routes: the task completes only
    /// after the DPU restarts into the new image, and `BootProgress` reaches
    /// `OSRunning` only once that image has booted. A later managed install
    /// brings the managed image back.
    #[tokio::test]
    async fn bfb_install_lands_on_restart_and_boot_progress_follows() {
        let (router, state) = bluefield3_dpu_bmc();
        let callbacks = state.callbacks.clone().unwrap();
        let system_id = state.system_state.primary_system_odata_id().unwrap();
        state
            .update_service_state
            .record_dpu_os_image(Some(DpuOsImage::Managed));
        state.on_event(&crate::bmc_state::BmcEvent::BootCompleted);
        callbacks
            .computer_system_reset(crate::ResourceResetType::ForceOff)
            .await
            .unwrap();

        for (round, (image_uri, image)) in [
            (PRE_INGESTION_URI, DpuOsImage::PreIngestion),
            (MANAGED_URI, DpuOsImage::Managed),
        ]
        .into_iter()
        .enumerate()
        {
            let generation = state
                .update_service_state
                .dpu_os_status()
                .unwrap()
                .generation;
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(simple_update_target())
                        .header("Content-Type", "application/json")
                        .body(Body::from(
                            json!({
                                "ImageURI": image_uri,
                                "Targets": ["redfish/v1/UpdateService/FirmwareInventory/DPU_OS"],
                                "TransferProtocol": "HTTP",
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let task_path = response.headers()["Location"].to_str().unwrap().to_owned();
            let task: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(task["TaskState"], "Running");
            assert_eq!(task["@odata.id"], task_path);
            assert_eq!(task["HidePayload"], false);
            assert_eq!(task["Payload"]["HttpOperation"], "POST");
            assert_eq!(task["Payload"]["TargetUri"], simple_update_target());
            let echoed_request: serde_json::Value =
                serde_json::from_str(task["Payload"]["JsonBody"].as_str().unwrap()).unwrap();
            assert_eq!(echoed_request["ImageURI"], image_uri);
            callbacks.wait_for_command_count(round + 2).await;
            assert_eq!(
                callbacks.commands.lock().unwrap()[round + 1],
                if round == 0 {
                    crate::ResourceResetType::On
                } else {
                    crate::ResourceResetType::ForceRestart
                }
            );
            assert_eq!(get_json(&router, &task_path).await["TaskState"], "Running");
            assert_dpu_firmware(&router, if round == 0 { "old" } else { "new" }).await;
            state.on_event(&crate::bmc_state::BmcEvent::PowerOn);
            let completed = get_json(&router, &task_path).await;
            assert_eq!(completed["TaskState"], "Completed");
            assert_dpu_firmware(&router, "new").await;
            assert_eq!(
                state.update_service_state.dpu_os_status(),
                Some(DpuOsStatus {
                    image: Some(image),
                    generation: generation + 1
                })
            );
            let system = get_json(&router, &system_id).await;
            assert_eq!(system["BootProgress"]["LastState"], "OSBootStarted");
            assert!(system["BootProgress"]["LastStateTime"].is_string());
            state.on_event(&crate::bmc_state::BmcEvent::BootCompleted);
            assert_eq!(
                get_json(&router, &system_id).await["BootProgress"]["LastState"],
                "OSRunning"
            );
            assert_eq!(
                completed["Messages"][0]["Message"],
                "BFB installed; the DPU restarted into the new image."
            );
        }
    }

    #[tokio::test]
    async fn simple_update_resolves_the_bfb_target_from_the_profile() {
        let (_, mut state) = bluefield3_dpu_bmc();
        let (updates, resources) = UpdateServiceConfig {
            firmware_inventory: vec![
                software_inventory::builder(&software_inventory::firmware_inventory_resource(
                    "DPU_OS",
                ))
                .version("1")
                .build(),
            ],
            mode: UpdateModeConfig::BlueField {
                bfb_install_target: "BlueFieldOsSlot",
            },
            ..Default::default()
        }
        .into_parts();
        state.update_service_state = Arc::new(updates);
        state.update_service_resources = Arc::new(resources);
        let router = add_routes(Router::new()).with_state(state);

        for (id, expected) in [
            ("BlueFieldOsSlot", StatusCode::BAD_REQUEST),
            ("DPU_OS", StatusCode::ACCEPTED),
            ("Unknown", StatusCode::NOT_FOUND),
        ] {
            let target = software_inventory::firmware_inventory_resource(id).odata_id;
            let response = router
                .clone()
                .oneshot(
                    Request::post(simple_update_target())
                        .header("content-type", "application/json")
                        .body(Body::from(json!({"Targets": [target]}).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{id}");
        }
    }
}
