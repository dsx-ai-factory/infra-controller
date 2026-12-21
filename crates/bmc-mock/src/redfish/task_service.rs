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
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use nv_redfish_server_core::Enum as _;
use serde_json::json;

use crate::bmc_state::BmcState;
use crate::json::JsonExt;
use crate::redfish::schema::message::Message;
use crate::redfish::schema::resource::Health;
use crate::redfish::schema::task::{Payload, Task, TaskState as RedfishTaskState};
use crate::redfish::schema::task_service::TaskService;
use crate::redfish::update_service::simple_update_target;
use crate::redfish::{Collection, ModelExt};
use crate::state::update::tasks::{FirmwareComponent, FirmwareTask, TaskState};
use crate::{Callbacks, http, redfish};

const TASKS_PATH: &str = "/redfish/v1/TaskService/Tasks";

pub(crate) fn resource<'a>() -> redfish::Resource<'a> {
    redfish::Resource {
        odata_id: Cow::Borrowed("/redfish/v1/TaskService"),
        odata_type: Cow::Borrowed(TaskService::ODATA_TYPE),
        id: Cow::Borrowed("TaskService"),
        name: Cow::Borrowed("Task Service"),
    }
}

pub(crate) fn add_routes<C: Callbacks>(r: Router<BmcState<C>>) -> Router<BmcState<C>> {
    r.route(&resource().odata_id, get(get_task_service))
        .route(TASKS_PATH, get(get_tasks::<C>))
        .route(
            "/redfish/v1/TaskService/Tasks/{task_id}",
            get(get_task::<C>),
        )
}

async fn get_task_service() -> Response {
    let resource = resource();
    TaskService::new(
        resource.odata_id.as_ref(),
        resource.id.as_ref(),
        resource.name.as_ref(),
    )
    .tasks(TASKS_PATH)
    .into_json()
    .into_ok_response()
}

async fn get_tasks<C: Callbacks>(State(state): State<BmcState<C>>) -> Response {
    let members = state
        .update_service_state
        .task_ids()
        .into_iter()
        .map(|id| json!({ "@odata.id": task_uri(&id) }))
        .collect::<Vec<_>>();
    Collection {
        odata_id: Cow::Borrowed(TASKS_PATH),
        odata_type: Cow::Borrowed("#TaskCollection.TaskCollection"),
        name: Cow::Borrowed("Task Collection"),
    }
    .with_members(&members)
    .into_ok_response()
}

/// Return a task by ID: a live task or one from the BMC's bounded history of
/// finished tasks. Any other ID (never issued by this BMC instance, issued
/// before an unsaved simulator restart, or evicted from the history) is 404.
/// Saved DPU BFB tasks retain their IDs across a restart. A poll
/// loop cannot read completion of work the mock did not do.
async fn get_task<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(task_id): Path<String>,
) -> Response {
    state
        .update_service_state
        .find_task(&task_id)
        .map(|task| task_json(&task).into_ok_response())
        .unwrap_or_else(http::not_found)
}

pub(super) fn task_uri(id: &str) -> String {
    format!("{TASKS_PATH}/{id}")
}

pub(super) fn task_json(record: &FirmwareTask) -> serde_json::Value {
    let uri = task_uri(&record.id);
    // Report OK while running so clients don't treat the upload as degraded.
    let (state, percent, status) = match record.state {
        TaskState::Running => (RedfishTaskState::Running, 0, Health::Ok),
        TaskState::Completed => (RedfishTaskState::Completed, 100, Health::Ok),
        TaskState::Exception(_) => (RedfishTaskState::Exception, 100, Health::Critical),
    };
    let message = match (&record.state, record.component) {
        (TaskState::Exception(message), _) => message.as_str(),
        (TaskState::Running, FirmwareComponent::DpuOs) => "BFB install in progress.",
        (TaskState::Running, _) => "Firmware upload in progress.",
        (TaskState::Completed, FirmwareComponent::DpuOs) => {
            "BFB installed; the DPU restarted into the new image."
        }
        (TaskState::Completed, FirmwareComponent::Bmc) => {
            "Firmware staged; version will be applied after the next BMC reset."
        }
        (TaskState::Completed, _) => {
            "Firmware staged; version will be applied after the next host power-on."
        }
    };
    let messages = [Message::new("Update.1.0.OperationTransitionedToJob")
        .message(message)
        .severity(status.as_str())];
    let monitor = format!("{uri}/Monitor");
    let mut task = Task::new(uri, record.id.as_str(), "Firmware Update")
        .task_state(state)
        .percent_complete(percent)
        .start_time("2024-01-30T09:00:52+00:00")
        .task_monitor(monitor)
        .task_status(status)
        .messages(messages);
    if let Some(body) = &record.simple_update_body {
        task = task.hide_payload(false).payload(
            Payload::new()
                .http_operation("POST")
                .target_uri(simple_update_target())
                .json_body(body),
        );
    }
    task.into_json()
}
