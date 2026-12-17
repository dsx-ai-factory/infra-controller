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

use axum::Router;
use axum::extract::{Json, Path, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use lazy_static::lazy_static;
use nv_redfish_server_core::Enum;
use serde_json::json;

use crate::bmc_state::BmcState;
use crate::json::JsonExt;
use crate::redfish::ModelExt;
use crate::state::idrac::jobs::JobState;
use crate::state::oem::OemState;
use crate::{Callbacks, http, redfish};

pub(in crate::redfish) const JOB_SERVICE: &str =
    "/redfish/v1/Managers/iDRAC.Embedded.1/Oem/Dell/DellJobService";
pub(in crate::redfish) const CONFIGURATION_JOBS: &str =
    "/redfish/v1/Managers/iDRAC.Embedded.1/Oem/Dell/Jobs";
const DELETE_JOB_QUEUE: &str = "/redfish/v1/Managers/iDRAC.Embedded.1/Oem/Dell/DellJobService/Actions/DellJobService.DeleteJobQueue";

pub(crate) fn add_routes<C: Callbacks>(r: Router<BmcState<C>>) -> Router<BmcState<C>> {
    r.route(
        "/redfish/v1/Managers/iDRAC.Embedded.1/Attributes",
        get(get_managers_oem_dell_attributes::<C>).patch(patch_managers_oem_dell_attributes::<C>),
    ).route(
        "/redfish/v1/Managers/iDRAC.Embedded.1/Oem/Dell/DellAttributes/iDRAC.Embedded.1",
        get(get_managers_oem_dell_attributes::<C>).patch(patch_managers_oem_dell_attributes::<C>),
    ).route(
        "/redfish/v1/Managers/iDRAC.Embedded.1/Jobs",
        post(post_dell_create_bios_job::<C>),
    ).route(
        CONFIGURATION_JOBS,
        post(post_dell_create_bios_job::<C>),
    ).route(
        "/redfish/v1/Managers/iDRAC.Embedded.1/Jobs/{job_id}",
        get(get_dell_job::<C>),
    ).route(
        &format!("{CONFIGURATION_JOBS}/{{job_id}}"),
        get(get_dell_job::<C>),
    ).route(
        JOB_SERVICE,
        get(get_job_service::<C>),
    ).route(
        DELETE_JOB_QUEUE,
        post(post_delete_job_queue::<C>)
    ).route(
        "/redfish/v1/Managers/iDRAC.Embedded.1/Actions/Oem/EID_674_Manager.ImportSystemConfiguration",
        post(post_import_sys_configuration::<C>)
    )
}

async fn get_job_service<C: Callbacks>(State(state): State<BmcState<C>>) -> Response {
    if !matches!(state.oem_state, OemState::DellIdrac(_)) {
        return http::not_found();
    }
    json!({
        "@odata.id": JOB_SERVICE,
        "@odata.type": "#DellJobService.v1_2_0.DellJobService",
        "Id": "DellJobService",
        "Name": "Dell Job Service",
        "Actions": {"#DellJobService.DeleteJobQueue": {"target": DELETE_JOB_QUEUE}},
    })
    .into_ok_response()
}

fn attributes_resource() -> redfish::Resource<'static> {
    redfish::Resource {
        odata_id: Cow::Borrowed(
            "/redfish/v1/Managers/iDRAC.Embedded.1/Oem/Dell/DellAttributes/iDRAC.Embedded.1",
        ),
        odata_type: Cow::Borrowed(redfish::schema::dell_attributes::DellAttributes::ODATA_TYPE),
        name: Cow::Borrowed("OEMAttributeRegistry"),
        id: Cow::Borrowed("iDRACAttributes"),
    }
}

async fn get_managers_oem_dell_attributes<C: Callbacks>(
    State(state): State<BmcState<C>>,
) -> Response {
    let OemState::DellIdrac(state) = state.oem_state else {
        return http::not_found();
    };
    lazy_static! {
        // Only attributes required by libredfish:
        static ref base: serde_json::Value = {
            let resource = attributes_resource();
            // Attributes are registry-defined; the bundled CSDL leaves their type opaque.
            redfish::schema::dell_attributes::DellAttributes::new(resource.odata_id.as_ref(), resource.id.as_ref(), resource.name.as_ref())
                .into_json().patch(json!({
            "Attributes": {
                "IPMILan.1.Enable": "Enabled",
                "IPMISOL.1.BaudRate": "115200",
                "IPMISOL.1.Enable": "Enabled",
                "IPMISOL.1.MinPrivilege": "Administrator",
                "Lockdown.1.SystemLockdown": "Disabled",
                "OS-BMC.1.AdminState": "Disabled",
                "Racadm.1.Enable": "Enabled",
                "SSH.1.Enable": "Enabled",
                "SerialRedirection.1.Enable": "Enabled",
                "WebServer.1.HostHeaderCheck": "Disabled",
            }
        }))
        };
    }
    base.clone()
        .patch(state.attribute_overrides())
        .into_ok_response()
}

async fn patch_managers_oem_dell_attributes<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Json(attrs): Json<serde_json::Value>,
) -> Response {
    let OemState::DellIdrac(state) = state.oem_state else {
        return http::not_found();
    };
    state.patch_attributes(attrs);
    json!({}).into_ok_response()
}

const DELL_JOB_TYPE: &str = "DellConfiguration";

async fn get_dell_job<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(job_id): Path<String>,
) -> Response {
    let OemState::DellIdrac(state) = state.oem_state else {
        return http::not_found();
    };
    let job = job_id
        .strip_prefix("JID_")
        .and_then(|id| id.parse::<u64>().ok())
        .filter(|id| format!("JID_{id}") == job_id)
        .and_then(|id| state.jobs.get(id));
    let Some(job) = job else {
        return json!(format!("could not find iDRAC job: {job_id}"))
            .into_response(StatusCode::NOT_FOUND);
    };

    use crate::redfish::schema::dell_job::{DellJob, JobState as RedfishJobState};
    let (job_state, percent_complete) = match job.state {
        JobState::Scheduled => (RedfishJobState::Scheduled, 0),
        JobState::Completed => (RedfishJobState::Completed, 100),
    };
    DellJob::new(
        format!("{CONFIGURATION_JOBS}/{job_id}"),
        job_id,
        DELL_JOB_TYPE,
    )
    .odata_context("/redfish/v1/$metadata#DellJob.DellJob")
    .actual_running_start_time(job.start_time.to_string())
    .actual_running_stop_time_null()
    .completion_time_null()
    .description("Job Instance")
    .end_time("TIME_NA")
    .job_state(job_state)
    .message(job_state.as_str())
    .message_args(std::iter::empty::<&str>())
    .message_id("PR19")
    .percent_complete(percent_complete)
    .start_time(job.start_time.to_string())
    .target_settings_uri_null()
    .into_json()
    // The legacy mock JobType is absent from Dell's CSDL enum. Preserve it and
    // the captured structural-array count annotation for existing clients.
    .patch(json!({"JobType": DELL_JOB_TYPE, "MessageArgs@odata.count": 0}))
    .into_ok_response()
}

pub(in crate::redfish) fn create_job_with_location<C: Callbacks>(state: BmcState<C>) -> Response {
    let OemState::DellIdrac(state) = state.oem_state else {
        return http::not_found();
    };
    let id = state.jobs.schedule();
    let location = HeaderValue::try_from(format!(
        "/redfish/v1/Managers/iDRAC.Embedded.1/Jobs/JID_{id}"
    ))
    .expect("numeric job ID forms a valid Location header");
    json!({}).into_ok_response_with_location(location)
}

async fn post_dell_create_bios_job<C: Callbacks>(State(state): State<BmcState<C>>) -> Response {
    create_job_with_location(state)
}

#[derive(serde::Deserialize)]
struct DeleteJobQueueRequest {
    #[serde(rename = "JobID")]
    job_id: String,
}

async fn post_delete_job_queue<C: Callbacks>(
    State(state): State<BmcState<C>>,
    request: Result<Json<DeleteJobQueueRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if matches!(state.oem_state, OemState::DellIdrac(_))
        && let Ok(Json(request)) = request
        && request.job_id == "JID_CLEARALL"
        && let Some(system) = state.system_state.controlled_system()
    {
        system.state.bios.cancel_pending_tpm_clear();
    }
    StatusCode::OK.into_response()
}

async fn post_import_sys_configuration<C: Callbacks>(State(state): State<BmcState<C>>) -> Response {
    create_job_with_location(state)
}
