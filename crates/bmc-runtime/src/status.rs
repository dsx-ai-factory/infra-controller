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

//! One-shot status of asynchronous BMC work a driver handed back.

use std::sync::Arc;

use bmc_platform::{
    Cancellation, ClassifyBmcError, OperationReference, OperationStatus, PlatformError,
};
use nv_redfish::Bmc;
use nv_redfish::core::query::ExpandQuery;
use nv_redfish::core::{AsyncTask, EntityTypeRef, ModificationResponse, ODataId};
use nv_redfish::oem::dell::schema::dell_job::{DellJob, JobState as DellJobState};
use nv_redfish::schema::job::{Job, JobState};
use nv_redfish::schema::message::Message;
use nv_redfish::schema::task::{Task, TaskState};
use nv_redfish::schema::task_collection::TaskCollection;
use serde::Deserialize;
use serde_json::Value;

use crate::ConnectedBmc;
use crate::observe::observe;

/// The message of a `Scheduled` iDRAC job that will never start.
const JOB_INITIALIZATION_FAILURE: &str = "Job processing initialization failure.";

impl<B: Bmc + 'static> ConnectedBmc<B>
where
    B::Error: ClassifyBmcError,
{
    /// Reads where the work behind `reference` stands, without waiting.
    ///
    /// A task that handed its work to a job reports the job's status.
    pub async fn operation_status(
        &self,
        reference: &OperationReference,
    ) -> Result<OperationStatus, PlatformError> {
        observe(
            &self.instrumentation,
            self.endpoint(),
            None,
            "operation_status",
            async { self.read_operation_status(reference).await },
        )
        .await
    }

    /// Reads the Redfish Task resource behind `reference` through the BMC's
    /// `TaskService`, including its captured request `Payload` when the BMC
    /// records one.
    ///
    /// Resolves to the canonical `Tasks/<id>` URI (preferring the secondary
    /// `task` URI and stripping any trailing `/Monitor` segment). Monitor-only
    /// references without a Task URI, vendor jobs, and BMCs without a
    /// `TaskService` return `Unsupported`.
    pub async fn task(&self, reference: &OperationReference) -> Result<Arc<Task>, PlatformError> {
        observe(
            &self.instrumentation,
            self.endpoint(),
            None,
            "task",
            async {
                let task_uri = reference
                    .redfish_task_uri()
                    .ok_or(PlatformError::Unsupported)?;
                let task_service = self
                    .service_root()
                    .task_service()
                    .await
                    .map_err(PlatformError::from_redfish)?
                    .ok_or(PlatformError::Unsupported)?;
                task_service
                    .task_link(AsyncTask {
                        location: task_uri.into(),
                        retry_after: None,
                        task: None,
                    })
                    .map_err(PlatformError::from_redfish)?
                    .fetch()
                    .await
                    .map_err(PlatformError::from_redfish)
            },
        )
        .await
    }

    /// Lists every Task in the BMC's `TaskService`, expanding members in one
    /// request.
    pub async fn tasks(&self) -> Result<Vec<Arc<Task>>, PlatformError> {
        observe(
            &self.instrumentation,
            self.endpoint(),
            None,
            "tasks",
            async {
                let task_service = self
                    .service_root()
                    .task_service()
                    .await
                    .map_err(PlatformError::from_redfish)?
                    .ok_or(PlatformError::Unsupported)?;
                let tasks_collection = task_service.tasks().ok_or(PlatformError::Unsupported)?;
                let collection = self
                    .bmc()
                    .expand::<TaskCollection>(tasks_collection.odata_id(), ExpandQuery::current())
                    .await
                    .map_err(ClassifyBmcError::classify)?;
                let mut tasks = Vec::with_capacity(collection.members.len());
                for member in &collection.members {
                    tasks.push(
                        member
                            .get(self.bmc())
                            .await
                            .map_err(ClassifyBmcError::classify)?,
                    );
                }
                Ok(tasks)
            },
        )
        .await
    }

    /// Asks the BMC to stop the work behind `reference`, without waiting.
    ///
    /// A Task is cancelled by deleting its URI (DSP0266 12.2), its task
    /// monitor's or else the Task's; a BMC that cannot cancel it answers 405
    /// or 501, reported as `Unsupported`, as is a vendor job.
    pub async fn cancel_operation(
        &self,
        reference: &OperationReference,
    ) -> Result<Cancellation, PlatformError> {
        observe(
            &self.instrumentation,
            self.endpoint(),
            None,
            "cancel_operation",
            async {
                let OperationReference::RedfishTask { uri, task, .. } = reference else {
                    return Err(PlatformError::Unsupported);
                };
                let mut deleted = self.delete_task(uri).await;
                // A service can remove a task monitor or reject DELETE on a
                // GET-only monitor while the Task its 202 named still supports
                // DELETE (DSP0266 12.2).
                if matches!(
                    deleted,
                    Err(PlatformError::Bmc {
                        status: 404 | 405 | 410 | 501,
                        ..
                    })
                ) && let Some(task) = task
                    && task != uri
                {
                    deleted = self.delete_task(task).await;
                }
                cancellation(deleted)
            },
        )
        .await
    }

    async fn delete_task(
        &self,
        uri: &ODataId,
    ) -> Result<ModificationResponse<Task>, PlatformError> {
        self.bmc()
            .delete::<Task>(uri)
            .await
            .map_err(ClassifyBmcError::classify)
    }

    async fn read_operation_status(
        &self,
        reference: &OperationReference,
    ) -> Result<OperationStatus, PlatformError> {
        match reference {
            OperationReference::RedfishTask { uri, task, .. } => {
                let mut polled = self.poll(uri).await;
                // A service can remove a task monitor once the work completes
                // (DSP0266 12.2); the Task its 202 named still reports how it
                // ended.
                if matches!(
                    polled,
                    Err(PlatformError::Bmc {
                        status: 404 | 410,
                        ..
                    })
                ) && let Some(task) = task
                {
                    polled = self.poll(task).await;
                }
                match task_poll(polled)? {
                    TaskPoll::Status(status) => Ok(status),
                    TaskPoll::Task(task) => match transitioned_job(&task) {
                        Some(job) => job_status(&*self.get::<Job>(&job).await?),
                        None => task_status(&task),
                    },
                }
            }
            OperationReference::VendorJob { uri, .. } => {
                dell_job_status(&*self.get::<DellJob>(uri).await?)
            }
        }
    }

    async fn poll(&self, uri: &ODataId) -> Result<ModificationResponse<Value>, PlatformError> {
        self.bmc()
            .poll::<Value>(uri)
            .await
            .map_err(ClassifyBmcError::classify)
    }

    async fn get<T>(&self, uri: &ODataId) -> Result<Arc<T>, PlatformError>
    where
        T: EntityTypeRef + for<'de> Deserialize<'de> + Send + Sync + 'static,
    {
        self.bmc()
            .get::<T>(uri)
            .await
            .map_err(ClassifyBmcError::classify)
    }
}

/// What deleting a task says of its cancellation. A task the BMC no longer
/// has has stopped. A 202 that names no Location or Task still means the BMC
/// is stopping the work, as does a 200 Task entity whose state is not yet
/// terminal.
fn cancellation(
    deleted: Result<ModificationResponse<Task>, PlatformError>,
) -> Result<Cancellation, PlatformError> {
    match deleted {
        Ok(ModificationResponse::Task(_)) | Err(PlatformError::Bmc { status: 202, .. }) => {
            Ok(Cancellation::Requested)
        }
        Ok(ModificationResponse::Entity(task)) => match task.task_state {
            Some(
                TaskState::Completed
                | TaskState::Killed
                | TaskState::Exception
                | TaskState::Cancelled,
            ) => Ok(Cancellation::Stopped),
            Some(TaskState::UnsupportedValue) => Err(unrecognized("task", &task.odata_id)),
            None | Some(_) => Ok(Cancellation::Requested),
        },
        Ok(ModificationResponse::Message(_) | ModificationResponse::Empty)
        | Err(PlatformError::Bmc {
            status: 404 | 410, ..
        }) => Ok(Cancellation::Stopped),
        Err(PlatformError::Bmc {
            status: 405 | 501, ..
        }) => Err(PlatformError::Unsupported),
        Err(error) => Err(error),
    }
}

/// What one poll of a task URI says.
#[derive(Debug)]
enum TaskPoll {
    Status(OperationStatus),
    /// A Task resource, whose state and messages say where the work stands.
    Task(Box<Task>),
}

/// Reads one poll of a task URI, which names either a Task or a Task
/// Monitor. A Task answers with itself throughout. A monitor answers 202
/// while the work runs and, once it finishes, with the operation's own
/// response, such as Supermicro's `{"Success": …}`; a 4xx then means the
/// operation was rejected, except a 404 or 410, which means the monitor is
/// gone rather than that the work failed, and a 408 or 429, which asks for the
/// poll to be retried. A Task that cannot be read is an invalid response, not
/// finished work.
fn task_poll(
    polled: Result<ModificationResponse<Value>, PlatformError>,
) -> Result<TaskPoll, PlatformError> {
    match polled {
        Ok(ModificationResponse::Task(_)) => Ok(TaskPoll::Status(OperationStatus::Running {
            percent_complete: None,
        })),
        Ok(ModificationResponse::Empty | ModificationResponse::Message(_)) => {
            Ok(TaskPoll::Status(OperationStatus::Completed))
        }
        Ok(ModificationResponse::Entity(body)) => {
            match is_task(&body).then(|| serde_json::from_value::<Task>(body)) {
                Some(Ok(task)) => Ok(TaskPoll::Task(Box::new(task))),
                Some(Err(error)) => Err(PlatformError::InvalidResponse {
                    message: format!("unreadable task: {error}"),
                }),
                None => Ok(TaskPoll::Status(OperationStatus::Completed)),
            }
        }
        Err(PlatformError::Bmc {
            status: status @ 400..=499,
            message,
            ..
        }) if !matches!(status, 404 | 408 | 410 | 429) => {
            Ok(TaskPoll::Status(OperationStatus::Failed {
                state: format!("HTTP {status}"),
                message: Some(message),
            }))
        }
        Err(error) => Err(error),
    }
}

/// Whether a body is a Task rather than the operation's own response, such
/// as the resource it created, which also carries an `@odata.id`, `Id` and
/// `Name`: a Task names its type or reports its state.
fn is_task(body: &Value) -> bool {
    body.get("@odata.type")
        .and_then(Value::as_str)
        .is_some_and(|odata_type| odata_type.starts_with("#Task."))
        || body.get("TaskState").is_some()
}

/// The job a task handed its work to, if it did, named in the first argument
/// of its `OperationTransitionedToJob` message. The Update registry version in
/// the message id varies: Lenovo XCC2 sends `Update.1.0`, XCC3 `Update.1.0.1`.
fn transitioned_job(task: &Task) -> Option<ODataId> {
    task.messages
        .iter()
        .flatten()
        .find(|message| {
            message.message_id.starts_with("Update.")
                && message.message_id.ends_with(".OperationTransitionedToJob")
        })?
        .message_args
        .as_ref()?
        .first()
        .map(|job| ODataId::from(job.clone()))
}

fn failed(state: String, message: Option<String>) -> OperationStatus {
    OperationStatus::Failed { state, message }
}

fn joined_messages(messages: Option<&Vec<Message>>) -> Option<String> {
    let text: Vec<&str> = messages
        .into_iter()
        .flatten()
        .filter_map(|message| message.message.as_deref())
        .collect();
    (!text.is_empty()).then(|| text.join("; "))
}

fn unrecognized(kind: &str, uri: &ODataId) -> PlatformError {
    PlatformError::InvalidResponse {
        message: format!("{kind} {uri} reports a state this schema does not define"),
    }
}

/// `Interrupted` is not terminal: the Redfish schema expects interrupted
/// work to restart.
fn task_status(task: &Task) -> Result<OperationStatus, PlatformError> {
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
            percent_complete: task
                .percent_complete
                .flatten()
                .and_then(|percent| u32::try_from(percent).ok()),
        },
        Some(TaskState::Completed) => OperationStatus::Completed,
        Some(state @ (TaskState::Killed | TaskState::Exception | TaskState::Cancelled)) => failed(
            format!("{state:?}"),
            joined_messages(task.messages.as_ref()),
        ),
        Some(TaskState::UnsupportedValue) => return Err(unrecognized("task", &task.odata_id)),
    })
}

/// A suspended job resumes only through its `Resume` action, so it waits on
/// an operator like one in `UserIntervention`.
fn job_status(job: &Job) -> Result<OperationStatus, PlatformError> {
    Ok(match job.job_state {
        None
        | Some(
            JobState::New
            | JobState::Starting
            | JobState::Running
            | JobState::Interrupted
            | JobState::Pending
            | JobState::Stopping
            | JobState::Service
            | JobState::Continue
            | JobState::Validating,
        ) => OperationStatus::Running {
            percent_complete: job
                .percent_complete
                .flatten()
                .and_then(|percent| u32::try_from(percent).ok()),
        },
        Some(JobState::Completed) => OperationStatus::Completed,
        Some(state @ (JobState::Exception | JobState::Cancelled | JobState::Invalid)) => {
            failed(format!("{state:?}"), joined_messages(job.messages.as_ref()))
        }
        Some(state @ (JobState::UserIntervention | JobState::Suspended)) => {
            OperationStatus::NeedsIntervention {
                state: format!("{state:?}"),
            }
        }
        Some(JobState::UnsupportedValue) => return Err(unrecognized("job", &job.odata_id)),
    })
}

/// Only Dell iDRAC produces [`OperationReference::VendorJob`]. A job that
/// reports no `JobState` is an invalid response, not a running job.
fn dell_job_status(job: &DellJob) -> Result<OperationStatus, PlatformError> {
    let state = job
        .job_state
        .flatten()
        .ok_or_else(|| PlatformError::InvalidResponse {
            message: format!("Dell job {} reports no JobState", job.id),
        })?;
    let message = job.message.clone().flatten();
    Ok(match state {
        DellJobState::Scheduled if message.as_deref() == Some(JOB_INITIALIZATION_FAILURE) => {
            failed("ScheduledWithErrors".to_string(), message)
        }
        DellJobState::Scheduled | DellJobState::PendingActivation => OperationStatus::AwaitingReset,
        DellJobState::New
        | DellJobState::Scheduling
        | DellJobState::Downloading
        | DellJobState::Downloaded
        | DellJobState::ReadyForExecution
        | DellJobState::Waiting
        | DellJobState::Running
        | DellJobState::RebootPending => OperationStatus::Running {
            percent_complete: job
                .percent_complete
                .and_then(|percent| u32::try_from(percent).ok()),
        },
        DellJobState::Completed | DellJobState::RebootCompleted => OperationStatus::Completed,
        DellJobState::Failed | DellJobState::CompletedWithErrors | DellJobState::RebootFailed => {
            failed(format!("{state:?}"), message)
        }
        DellJobState::Paused | DellJobState::UserIntervention => {
            OperationStatus::NeedsIntervention {
                state: format!("{state:?}"),
            }
        }
        DellJobState::Unknown | DellJobState::UnsupportedValue => {
            return Err(unrecognized("Dell job", &job.odata_id));
        }
    })
}

#[cfg(test)]
mod tests;
