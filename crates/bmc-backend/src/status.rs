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

use bmc_platform::{
    Cancellation, DriverOutcome, OperationReference, OperationStatus, PlatformError,
    Task as RedfishTask, VendorJobId,
};
use libredfish::model::task::{Task, TaskState};
use libredfish::{JobState, Redfish};

use crate::BackendBmc;
use crate::convert::platform_error;

const TASKS_COLLECTION: &str = "/redfish/v1/TaskService/Tasks";

impl BackendBmc {
    /// See [`bmc_runtime::ConnectedBmc::operation_status`].
    pub async fn operation_status(
        &self,
        reference: &OperationReference,
    ) -> Result<OperationStatus, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                libredfish_operation_status(client.as_ref(), reference).await
            }
            // Boxed so callers' futures stay within the stack limit.
            Self::Drivers(bmc) => Box::pin(bmc.operation_status(reference)).await,
        }
    }

    /// See [`bmc_runtime::ConnectedBmc::cancel_operation`].
    pub async fn cancel_operation(
        &self,
        reference: &OperationReference,
    ) -> Result<Cancellation, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                libredfish_cancel_operation(client.as_ref(), reference).await
            }
            // Boxed so callers' futures stay within the stack limit.
            Self::Drivers(bmc) => Box::pin(bmc.cancel_operation(reference)).await,
        }
    }

    /// See [`bmc_runtime::ConnectedBmc::task`].
    pub async fn task(
        &self,
        reference: &OperationReference,
    ) -> Result<Arc<RedfishTask>, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let task_id = reference
                    .redfish_task_id()
                    .ok_or(PlatformError::Unsupported)?;
                let task = client.get_task(&task_id).await.map_err(platform_error)?;
                let value =
                    serde_json::to_value(task).map_err(|error| PlatformError::InvalidResponse {
                        message: error.to_string(),
                    })?;
                redfish_task_from_value(value).map(Arc::new)
            }
            // Boxed so callers' futures stay within the stack limit.
            Self::Drivers(bmc) => Box::pin(bmc.task(reference)).await,
        }
    }

    /// See [`bmc_runtime::ConnectedBmc::tasks`].
    pub async fn tasks(&self) -> Result<Vec<Arc<RedfishTask>>, PlatformError> {
        match self {
            Self::Libredfish(client) => libredfish_tasks(client.as_ref()).await,
            // Boxed so callers' futures stay within the stack limit.
            Self::Drivers(bmc) => Box::pin(bmc.tasks()).await,
        }
    }
}

async fn libredfish_tasks(client: &dyn Redfish) -> Result<Vec<Arc<RedfishTask>>, PlatformError> {
    let mut collection = client
        .get_collection(TASKS_COLLECTION.into())
        .await
        .map_err(platform_error)?;
    let members =
        collection
            .body
            .remove("Members")
            .ok_or_else(|| PlatformError::InvalidResponse {
                message: "expanded task collection is missing the members array".to_string(),
            })?;
    let members: Vec<serde_json::Value> =
        serde_json::from_value(members).map_err(|error| PlatformError::InvalidResponse {
            message: error.to_string(),
        })?;
    members
        .into_iter()
        .map(|value| redfish_task_from_value(value).map(Arc::new))
        .collect()
}

fn redfish_task_from_value(mut value: serde_json::Value) -> Result<RedfishTask, PlatformError> {
    if let Some(object) = value.as_object_mut()
        && let Some(id) = object
            .get("Id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    {
        if object.get("Name").is_none_or(serde_json::Value::is_null) {
            object.insert("Name".to_string(), serde_json::Value::String(id.clone()));
        }
        if object
            .get("@odata.id")
            .is_none_or(serde_json::Value::is_null)
        {
            object.insert(
                "@odata.id".to_string(),
                serde_json::Value::String(format!("{TASKS_COLLECTION}/{id}")),
            );
        }
    }
    serde_json::from_value(value).map_err(|error| PlatformError::InvalidResponse {
        message: error.to_string(),
    })
}

async fn libredfish_cancel_operation(
    client: &dyn Redfish,
    reference: &OperationReference,
) -> Result<Cancellation, PlatformError> {
    let task_id = reference
        .redfish_task_id()
        .ok_or(PlatformError::Unsupported)?;
    match client.cancel_task(&task_id).await {
        Ok(true) => Ok(Cancellation::Stopped),
        Ok(false) => Ok(Cancellation::Requested),
        Err(error) => Err(platform_error(error)),
    }
}

/// Where the work behind `reference` stands through libredfish, which reads
/// iDRAC jobs and the Tasks it knows the id of.
pub async fn libredfish_operation_status(
    client: &dyn Redfish,
    reference: &OperationReference,
) -> Result<OperationStatus, PlatformError> {
    match reference {
        OperationReference::VendorJob { job_id, .. } => client
            .get_job_state(job_id.as_str())
            .await
            .map(job_status)
            .map_err(platform_error),
        OperationReference::RedfishTask { .. } => {
            let task_id = reference
                .redfish_task_id()
                .ok_or(PlatformError::Unsupported)?;
            let task = client.get_task(&task_id).await.map_err(platform_error)?;
            task_status(task)
        }
    }
}

/// The iDRAC configuration job known by `job_id`.
pub fn idrac_job(job_id: VendorJobId) -> OperationReference {
    OperationReference::VendorJob {
        uri: format!("/redfish/v1/Managers/iDRAC.Embedded.1/Oem/Dell/Jobs/{job_id}").into(),
        job_id,
        retry_after_seconds: None,
    }
}

/// The iDRAC job a libredfish write started, by the id it returned.
pub fn idrac_outcome(job_id: Option<String>) -> DriverOutcome {
    job_id
        .and_then(|job_id| VendorJobId::new(job_id).ok())
        .map_or_else(DriverOutcome::complete, |job_id| {
            DriverOutcome::accepted(idrac_job(job_id))
        })
}

/// The Task resource known by `task_id`, for work tracked by libredfish's
/// Task id.
pub fn redfish_task(task_id: &str) -> OperationReference {
    OperationReference::RedfishTask {
        uri: format!("{TASKS_COLLECTION}/{task_id}").into(),
        retry_after_seconds: None,
        task: None,
    }
}

/// An iDRAC job state libredfish does not recognize is still running.
fn job_status(state: JobState) -> OperationStatus {
    match state {
        JobState::Scheduled => OperationStatus::AwaitingReset,
        JobState::Running | JobState::Unknown => OperationStatus::Running {
            percent_complete: None,
        },
        JobState::Completed => OperationStatus::Completed,
        JobState::ScheduledWithErrors | JobState::CompletedWithErrors | JobState::Failed => {
            OperationStatus::Failed {
                state: format!("{state:?}"),
                message: None,
            }
        }
    }
}

/// Mirrors [`bmc_runtime::status::task_status`]: non-terminal states and an
/// omitted `TaskState` are still running; only terminal failure states map to
/// `OperationStatus::Failed`.
fn task_status(task: Task) -> Result<OperationStatus, PlatformError> {
    Ok(match task.task_state {
        None
        | Some(
            TaskState::New
            | TaskState::Starting
            | TaskState::Running
            | TaskState::Suspended
            | TaskState::Interrupted
            | TaskState::Pending
            | TaskState::Stopping
            | TaskState::Service
            | TaskState::Cancelling,
        ) => OperationStatus::Running {
            percent_complete: task.percent_complete,
        },
        Some(TaskState::Completed) => OperationStatus::Completed,
        Some(state @ (TaskState::Killed | TaskState::Exception | TaskState::Cancelled)) => {
            OperationStatus::Failed {
                state: format!("{state:?}"),
                message: (!task.messages.is_empty()).then(|| {
                    task.messages
                        .iter()
                        .map(|message| message.message.as_str())
                        .collect::<Vec<_>>()
                        .join("; ")
                }),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;

    #[test]
    fn idrac_job_states_map_to_operation_statuses() {
        let failed = |state: &str| OperationStatus::Failed {
            state: state.to_string(),
            message: None,
        };
        value_scenarios!(job_status:
            "awaiting the host restart" {
                JobState::Scheduled => OperationStatus::AwaitingReset,
            }
            "running, including states libredfish does not recognize" {
                JobState::Running => OperationStatus::Running { percent_complete: None },
                JobState::Unknown => OperationStatus::Running { percent_complete: None },
            }
            "completed" {
                JobState::Completed => OperationStatus::Completed,
            }
            "ended without completing" {
                JobState::ScheduledWithErrors => failed("ScheduledWithErrors"),
                JobState::CompletedWithErrors => failed("CompletedWithErrors"),
                JobState::Failed => failed("Failed"),
            }
        );
    }

    #[test]
    fn a_libredfish_job_id_is_the_idrac_job_to_poll() {
        let job = || VendorJobId::new("JID_42".to_string()).expect("nonempty");
        value_scenarios!(idrac_outcome:
            "a started job" {
                Some("JID_42".to_string()) => DriverOutcome::accepted(idrac_job(job())),
            }
            "no job" {
                None => DriverOutcome::complete(),
                Some(" ".to_string()) => DriverOutcome::complete(),
            }
        );
    }

    #[test]
    fn task_states_map_to_operation_statuses() {
        let task = |task_state, percent_complete| Task {
            task_state,
            percent_complete,
            ..serde_json::from_value(serde_json::json!({
                "@odata.id": "/redfish/v1/TaskService/Tasks/7",
                "@odata.type": "#Task.v1_4_3.Task",
                "Id": "7",
            }))
            .expect("minimal task")
        };
        value_scenarios!(run = |(task_state, percent_complete)| task_status(task(task_state, percent_complete));
            "running, including non-terminal and omitted states" {
                (None, None) => Ok(OperationStatus::Running { percent_complete: None }),
                (Some(TaskState::New), None) => Ok(OperationStatus::Running { percent_complete: None }),
                (Some(TaskState::Pending), None) => Ok(OperationStatus::Running { percent_complete: None }),
                (Some(TaskState::Suspended), None) => Ok(OperationStatus::Running { percent_complete: None }),
                (Some(TaskState::Stopping), None) => Ok(OperationStatus::Running { percent_complete: None }),
                (Some(TaskState::Cancelling), None) => Ok(OperationStatus::Running { percent_complete: None }),
            }
            "running, with the progress it reports" {
                (Some(TaskState::Running), Some(45)) => Ok(OperationStatus::Running { percent_complete: Some(45) }),
            }
            "completed" {
                (Some(TaskState::Completed), None) => Ok(OperationStatus::Completed),
            }
            "ended without completing" {
                (Some(TaskState::Killed), None) => Ok(OperationStatus::Failed {
                    state: "Killed".to_string(),
                    message: None,
                }),
                (Some(TaskState::Exception), None) => Ok(OperationStatus::Failed {
                    state: "Exception".to_string(),
                    message: None,
                }),
                (Some(TaskState::Cancelled), None) => Ok(OperationStatus::Failed {
                    state: "Cancelled".to_string(),
                    message: None,
                }),
            }
        );
    }

    #[test]
    fn a_failed_task_reports_every_message() {
        let task: Task = serde_json::from_value(serde_json::json!({
            "@odata.id": "/redfish/v1/TaskService/Tasks/7",
            "@odata.type": "#Task.v1_4_3.Task",
            "Id": "7",
            "TaskState": "Exception",
            "Messages": [
                {"MessageId": "Update.1.0.UpdateInProgress", "Message": "flashing"},
                {"MessageId": "Base.1.0.GeneralError", "Message": "flash failed"},
            ],
        }))
        .expect("failed task");

        assert_eq!(
            task_status(task),
            Ok(OperationStatus::Failed {
                state: "Exception".to_string(),
                message: Some("flashing; flash failed".to_string()),
            })
        );
    }

    #[test]
    fn libredfish_task_converts_to_redfish_task_preserving_payload_and_messages() {
        let task: Task = serde_json::from_value(serde_json::json!({
            "@odata.id": "/redfish/v1/TaskService/Tasks/7",
            "@odata.type": "#Task.v1_4_3.Task",
            "Id": "7",
            "TaskState": "Exception",
            "PercentComplete": 45,
            "Messages": [
                {"MessageId": "Update.1.0.TransferFailed", "Message": "BFB transfer failed"},
                {"MessageId": "Update.1.0.InstallFailed", "Message": "DPU restart rejected"},
            ],
            "Payload": {
                "HttpOperation": "POST",
                "TargetUri": "/redfish/v1/UpdateService/Actions/UpdateService.SimpleUpdate",
                "JsonBody": "{\"ImageURI\":\"http://images.invalid/preingestion.bfb\"}",
            },
        }))
        .expect("libredfish task");

        let converted = redfish_task_from_value(serde_json::to_value(task).expect("serializes"))
            .expect("converts to nv-redfish Task");
        assert_eq!(converted.id, "7");
        assert_eq!(
            converted.task_state,
            Some(bmc_platform::TaskState::Exception)
        );
        assert_eq!(converted.percent_complete, Some(Some(45)));
        let messages: Vec<&str> = converted
            .messages
            .iter()
            .flatten()
            .filter_map(|message| message.message.as_deref())
            .collect();
        assert_eq!(
            messages,
            vec!["BFB transfer failed", "DPU restart rejected"]
        );
        let payload = converted.payload.as_ref().expect("payload preserved");
        assert_eq!(payload.http_operation.as_deref(), Some("POST"));
        assert_eq!(
            payload.target_uri.as_deref(),
            Some("/redfish/v1/UpdateService/Actions/UpdateService.SimpleUpdate")
        );
        assert_eq!(
            payload.json_body.as_deref(),
            Some("{\"ImageURI\":\"http://images.invalid/preingestion.bfb\"}")
        );
    }
}
