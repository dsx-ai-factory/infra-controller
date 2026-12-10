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

use std::collections::BTreeSet;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::{delete, get};
use bmc_mock::test_support::TestBmc;
use bmc_mock::test_support::axum_http_client::AxumRouterHttpClient;
use carbide_test_support::value_scenarios;
use nv_redfish::ServiceRoot;
use nv_redfish::bmc_http::{BmcCredentials, CacheSettings, HttpBmc};
use nv_redfish::core::AsyncTask;
use serde_json::{Value, json};
use url::Url;

use super::*;
use crate::test_support::endpoint;

fn with_envelope(uri: &str, id: &str, fields: Value) -> Value {
    let mut body = json!({"@odata.id": uri, "Id": id, "Name": id});
    body.as_object_mut()
        .expect("body is an object")
        .extend(fields.as_object().expect("fields are an object").clone());
    body
}

fn task(fields: Value) -> Task {
    serde_json::from_value(with_envelope(
        "/redfish/v1/TaskService/Tasks/7",
        "7",
        fields,
    ))
    .expect("task body")
}

fn job(fields: Value) -> Job {
    serde_json::from_value(with_envelope("/redfish/v1/JobService/Jobs/3", "3", fields))
        .expect("job body")
}

fn dell_job(fields: Value) -> DellJob {
    serde_json::from_value(with_envelope(
        "/redfish/v1/Managers/iDRAC.Embedded.1/Oem/Dell/Jobs/JID_1",
        "JID_1",
        fields,
    ))
    .expect("Dell job body")
}

fn failed_with(state: &str, message: &str) -> Result<OperationStatus, ()> {
    Ok(OperationStatus::Failed {
        state: state.to_string(),
        message: Some(message.to_string()),
    })
}

fn running(percent_complete: Option<u32>) -> Result<OperationStatus, ()> {
    Ok(OperationStatus::Running { percent_complete })
}

fn needs_intervention(state: &str) -> Result<OperationStatus, ()> {
    Ok(OperationStatus::NeedsIntervention {
        state: state.to_string(),
    })
}

#[test]
fn task_states_classify_by_whether_the_work_can_still_finish() {
    value_scenarios!(run = |fields: Value| task_status(&task(fields)).map_err(drop);
        "still running" {
            json!({}) => running(None),
            json!({"TaskState": "Running"}) => running(None),
            json!({"TaskState": "Interrupted"}) => running(None),
        }
        "running with the progress it reports" {
            json!({"TaskState": "Running", "PercentComplete": 45}) => running(Some(45)),
        }
        "terminal" {
            json!({"TaskState": "Completed"}) => Ok(OperationStatus::Completed),
            json!({
                "TaskState": "Exception",
                "Messages": [
                    {"MessageId": "Base.1.0.GeneralError", "Message": "flash failed"},
                    {"MessageId": "Base.1.0.GeneralError", "Message": "rolled back"},
                ],
            }) => failed_with("Exception", "flash failed; rolled back"),
        }
        "unrecognized" {
            json!({"TaskState": "Exploded"}) => Err(()),
        }
    );
}

#[test]
fn job_states_separate_operator_waits_from_failures() {
    value_scenarios!(run = |fields: Value| job_status(&job(fields)).map_err(drop);
        "still running" {
            json!({"JobState": "Interrupted"}) => running(None),
            json!({"JobState": "Running", "PercentComplete": 30}) => running(Some(30)),
        }
        "terminal" {
            json!({"JobState": "Completed"}) => Ok(OperationStatus::Completed),
            json!({
                "JobState": "Invalid",
                "Messages": [{"MessageId": "Base.1.0.GeneralError", "Message": "bad payload"}],
            }) => failed_with("Invalid", "bad payload"),
        }
        "operator" {
            json!({"JobState": "UserIntervention"}) => needs_intervention("UserIntervention"),
            json!({"JobState": "Suspended"}) => needs_intervention("Suspended"),
        }
    );
}

#[test]
fn dell_job_states_report_jobs_that_wait_for_a_host_reset() {
    value_scenarios!(run = |fields: Value| dell_job_status(&dell_job(fields)).map_err(drop);
        "awaiting reset" {
            json!({"JobState": "Scheduled", "Message": "Task successfully scheduled."})
                => Ok(OperationStatus::AwaitingReset),
            json!({"JobState": "PendingActivation"}) => Ok(OperationStatus::AwaitingReset),
        }
        "still running" {
            json!({"JobState": "Running"}) => running(None),
            json!({"JobState": "Running", "PercentComplete": 60}) => running(Some(60)),
        }
        "terminal" {
            json!({"JobState": "RebootCompleted"}) => Ok(OperationStatus::Completed),
            json!({"JobState": "CompletedWithErrors", "Message": "SYS051"})
                => failed_with("CompletedWithErrors", "SYS051"),
            json!({"JobState": "Scheduled", "Message": JOB_INITIALIZATION_FAILURE})
                => failed_with("ScheduledWithErrors", JOB_INITIALIZATION_FAILURE),
        }
        "operator" {
            json!({"JobState": "Paused"}) => needs_intervention("Paused"),
        }
        "invalid" {
            json!({}) => Err(()),
            json!({"JobState": "Unknown"}) => Err(()),
        }
    );
}

/// One poll's result and the status it should read as.
type Case = (
    &'static str,
    Result<ModificationResponse<Value>, PlatformError>,
    Result<OperationStatus, ()>,
);

/// A task URI can name a Task Monitor, which answers with the operation's
/// own response once the work finishes, rather than with a Task.
#[test]
fn task_polls_read_monitors_and_tasks_alike() {
    let pending = || {
        Ok(ModificationResponse::Task(AsyncTask {
            location: ODataId::from("/redfish/v1/TaskMonitor/1".to_string()).into(),
            retry_after: None,
            task: None,
        }))
    };
    let status = |polled| match task_poll(polled) {
        Ok(TaskPoll::Status(status)) => Ok(status),
        Ok(TaskPoll::Task(task)) => task_status(&task).map_err(|_| "unmapped task".to_string()),
        Err(error) => Err(error.to_string()),
    };
    let bmc_error = |status| {
        Err(PlatformError::Bmc {
            status,
            message_id: None,
            message: "refused".to_string(),
        })
    };
    let cases: [Case; 11] = [
        ("monitor still running", pending(), running(None)),
        (
            "monitor finished without a body",
            Ok(ModificationResponse::Empty),
            Ok(OperationStatus::Completed),
        ),
        (
            "monitor finished with Supermicro's response",
            Ok(ModificationResponse::Entity(json!({
                "Success": {"code": "Base.1.10.Success", "message": "Successfully Completed Request."}
            }))),
            Ok(OperationStatus::Completed),
        ),
        (
            "monitor finished with the resource it created",
            Ok(ModificationResponse::Entity(json!({
                "@odata.id": "/redfish/v1/AccountService/Accounts/3",
                "Id": "3",
                "Name": "User Account",
            }))),
            Ok(OperationStatus::Completed),
        ),
        (
            "a Task resource still running",
            Ok(ModificationResponse::Entity(with_envelope(
                "/redfish/v1/TaskService/Tasks/7",
                "7",
                json!({"TaskState": "Running"}),
            ))),
            running(None),
        ),
        (
            "a Task missing the fields it requires",
            Ok(ModificationResponse::Entity(
                json!({"@odata.type": "#Task.v1_4_3.Task", "TaskState": "Running"}),
            )),
            Err(()),
        ),
        (
            "monitor reports the operation rejected",
            bmc_error(400),
            Ok(OperationStatus::Failed {
                state: "HTTP 400".to_string(),
                message: Some("refused".to_string()),
            }),
        ),
        ("monitor gone", bmc_error(404), Err(())),
        ("monitor removed", bmc_error(410), Err(())),
        ("poll timed out", bmc_error(408), Err(())),
        ("poll throttled", bmc_error(429), Err(())),
    ];
    for (scenario, polled, expected) in cases {
        assert_eq!(status(polled).map_err(drop), expected, "{scenario}");
    }
}

#[test]
fn a_task_that_transitioned_to_a_job_names_that_job() {
    let transitioned = |message_id: &str| {
        task(json!({
            "TaskState": "Running",
            "Messages": [{
                "MessageId": message_id,
                "MessageArgs": ["/redfish/v1/JobService/Jobs/3"],
            }],
        }))
    };
    let job = Some(ODataId::from("/redfish/v1/JobService/Jobs/3".to_string()));
    value_scenarios!(run = |task: Task| transitioned_job(&task);
        "any Update registry version" {
            transitioned("Update.1.0.OperationTransitionedToJob") => job.clone(),
            transitioned("Update.1.0.1.OperationTransitionedToJob") => job,
        }
        "no handover" {
            transitioned("Base.1.0.OperationTransitionedToJob") => None,
            task(json!({"TaskState": "Running"})) => None,
        }
    );
}

/// A BMC whose task 2 finished: its monitor is gone and the task remains.
async fn finished_task_bmc() -> ConnectedBmc<TestBmc> {
    serving(
        Router::new()
            .route(
                "/redfish/v1/TaskService/TaskMonitors/2",
                get(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/redfish/v1/TaskService/Tasks/2",
                get(|| async {
                    axum::Json(with_envelope(
                        "/redfish/v1/TaskService/Tasks/2",
                        "2",
                        json!({"TaskState": "Completed", "TaskStatus": "OK"}),
                    ))
                }),
            ),
    )
    .await
}

/// Connects to an in-process Axum Redfish router.
async fn connect(router: Router) -> ConnectedBmc<TestBmc> {
    let bmc = Arc::new(HttpBmc::new(
        AxumRouterHttpClient::new(router),
        Url::parse("https://bmc.test").expect("valid URL"),
        BmcCredentials::new("root".to_string(), "password".to_string()),
        CacheSettings::with_capacity(0),
    ));
    let root = ServiceRoot::new(bmc.clone())
        .await
        .expect("test BMC serves a service root");
    ConnectedBmc::new(
        endpoint(BTreeSet::new()),
        bmc,
        Arc::new(root),
        None,
        carbide_instrument::Instrumentation::noop(),
    )
}

/// A BMC that serves `routes` beside its service root.
async fn serving(routes: Router) -> ConnectedBmc<TestBmc> {
    connect(routes.route(
        "/redfish/v1",
        get(|| async {
            axum::Json(json!({
                "@odata.id": "/redfish/v1", "Id": "RootService", "Name": "Root Service",
                "Links": {"Sessions": {"@odata.id": "/redfish/v1/SessionService/Sessions"}},
            }))
        }),
    ))
    .await
}

/// A removed monitor is read through the Task its `202` named; without one,
/// the monitor's 404 is the answer.
#[tokio::test]
async fn a_removed_monitor_reads_the_task_its_202_named() {
    let monitor = |task: Option<&str>| OperationReference::RedfishTask {
        uri: ODataId::from("/redfish/v1/TaskService/TaskMonitors/2".to_string()),
        retry_after_seconds: None,
        task: task.map(|task| ODataId::from(task.to_string())),
    };
    let cases = [
        (
            "the 202 named its Task",
            monitor(Some("/redfish/v1/TaskService/Tasks/2")),
            Ok(OperationStatus::Completed),
        ),
        ("the 202 named no Task", monitor(None), Err(())),
    ];
    let bmc = finished_task_bmc().await;
    for (scenario, reference, expected) in cases {
        assert_eq!(
            bmc.operation_status(&reference).await.map_err(drop),
            expected,
            "{scenario}"
        );
    }
}

/// Deleting a task cancels it: the BMC either stopped it, no longer has it,
/// or is stopping it, including through a 202 that names nothing to poll. A
/// removed monitor is cancelled through the Task its 202 named.
#[tokio::test]
async fn cancelling_a_task_reports_whether_it_stopped() {
    let task = |id: &str| OperationReference::RedfishTask {
        uri: ODataId::from(format!("/redfish/v1/TaskService/Tasks/{id}")),
        retry_after_seconds: None,
        task: None,
    };
    let bmc = serving(
        Router::new()
            .route(
                "/redfish/v1/TaskService/Tasks/1",
                delete(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/redfish/v1/TaskService/Tasks/2",
                delete(|| async { StatusCode::ACCEPTED }),
            )
            .route(
                "/redfish/v1/TaskService/Tasks/3",
                delete(|| async {
                    (
                        StatusCode::ACCEPTED,
                        axum::Json(with_envelope(
                            "/redfish/v1/TaskService/Tasks/3",
                            "3",
                            json!({"TaskState": "Cancelling"}),
                        )),
                    )
                }),
            )
            .route(
                "/redfish/v1/TaskService/Tasks/4",
                delete(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/redfish/v1/TaskService/Tasks/5",
                delete(|| async { StatusCode::METHOD_NOT_ALLOWED }),
            )
            .route(
                "/redfish/v1/TaskService/Tasks/6",
                delete(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
            )
            .route(
                "/redfish/v1/TaskService/Tasks/7",
                delete(|| async {
                    axum::Json(with_envelope(
                        "/redfish/v1/TaskService/Tasks/7",
                        "7",
                        json!({"TaskState": "Cancelling"}),
                    ))
                }),
            )
            .route(
                "/redfish/v1/TaskService/Tasks/8",
                delete(|| async {
                    axum::Json(with_envelope(
                        "/redfish/v1/TaskService/Tasks/8",
                        "8",
                        json!({"TaskState": "Cancelled"}),
                    ))
                }),
            )
            .route(
                "/redfish/v1/TaskService/TaskMonitors/2",
                delete(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/redfish/v1/TaskService/TaskMonitors/8",
                delete(|| async { StatusCode::METHOD_NOT_ALLOWED }),
            ),
    )
    .await;
    let cases = [
        ("stopped", task("1"), Ok(Cancellation::Stopped)),
        (
            "stopping, naming nothing to poll",
            task("2"),
            Ok(Cancellation::Requested),
        ),
        (
            "stopping, naming its Task",
            task("3"),
            Ok(Cancellation::Requested),
        ),
        (
            "200 OK with non-terminal Task",
            task("7"),
            Ok(Cancellation::Requested),
        ),
        (
            "200 OK with terminal Task",
            task("8"),
            Ok(Cancellation::Stopped),
        ),
        ("no longer known", task("4"), Ok(Cancellation::Stopped)),
        (
            "a removed monitor, through the Task its 202 named",
            OperationReference::RedfishTask {
                uri: ODataId::from("/redfish/v1/TaskService/TaskMonitors/2".to_string()),
                retry_after_seconds: None,
                task: Some(ODataId::from("/redfish/v1/TaskService/Tasks/2".to_string())),
            },
            Ok(Cancellation::Requested),
        ),
        (
            "a GET-only monitor, through the Task its 202 named",
            OperationReference::RedfishTask {
                uri: ODataId::from("/redfish/v1/TaskService/TaskMonitors/8".to_string()),
                retry_after_seconds: None,
                task: Some(ODataId::from("/redfish/v1/TaskService/Tasks/8".to_string())),
            },
            Ok(Cancellation::Stopped),
        ),
        (
            "cannot be cancelled",
            task("5"),
            Err(PlatformError::Unsupported),
        ),
        (
            "rejected",
            task("6"),
            Err(PlatformError::from_http_response(500, "")),
        ),
        (
            "a vendor job",
            OperationReference::VendorJob {
                uri: ODataId::from(
                    "/redfish/v1/Managers/iDRAC.Embedded.1/Oem/Dell/Jobs/JID_42".to_string(),
                ),
                job_id: "JID_42".parse().expect("nonempty"),
                retry_after_seconds: None,
            },
            Err(PlatformError::Unsupported),
        ),
    ];
    for (scenario, reference, expected) in cases {
        assert_eq!(
            bmc.cancel_operation(&reference).await,
            expected,
            "{scenario}"
        );
    }
}

/// A BMC that serves `routes` beside a service root advertising `TaskService`.
async fn serving_task_service(routes: Router) -> ConnectedBmc<TestBmc> {
    connect(
        routes
            .route(
                "/redfish/v1",
                get(|| async {
                    axum::Json(json!({
                        "@odata.id": "/redfish/v1",
                        "Id": "RootService",
                        "Name": "Root Service",
                        "Tasks": {"@odata.id": "/redfish/v1/TaskService"},
                        "Links": {"Sessions": {"@odata.id": "/redfish/v1/SessionService/Sessions"}},
                    }))
                }),
            )
            .route(
                "/redfish/v1/TaskService",
                get(|| async {
                    axum::Json(json!({
                        "@odata.id": "/redfish/v1/TaskService",
                        "Id": "TaskService",
                        "Name": "Task Service",
                        "Tasks": {"@odata.id": "/redfish/v1/TaskService/Tasks"},
                    }))
                }),
            ),
    )
    .await
}

#[tokio::test]
async fn task_reads_the_named_task_resource_with_its_payload() {
    let bmc = serving_task_service(
        Router::new()
            .route(
                "/redfish/v1/TaskService/Tasks/7",
                get(|| async {
                    axum::Json(with_envelope(
                        "/redfish/v1/TaskService/Tasks/7",
                        "7",
                        json!({
                            "TaskState": "Running",
                            "PercentComplete": 45,
                            "Payload": {
                                "HttpOperation": "POST",
                                "TargetUri": "/redfish/v1/UpdateService/Actions/UpdateService.SimpleUpdate",
                                "JsonBody": "{\"ImageURI\":\"http://images.invalid/preingestion.bfb\"}",
                            },
                        }),
                    ))
                }),
            )
            .route(
                "/redfish/v1/TaskService/TaskMonitors/7",
                get(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/redfish/v1/TaskService/Tasks/missing",
                get(|| async { StatusCode::NOT_FOUND }),
            ),
    )
    .await;

    let monitor_with_task = OperationReference::RedfishTask {
        uri: ODataId::from("/redfish/v1/TaskService/TaskMonitors/7".to_string()),
        retry_after_seconds: None,
        task: Some(ODataId::from("/redfish/v1/TaskService/Tasks/7".to_string())),
    };
    let sub_monitor = OperationReference::RedfishTask {
        uri: ODataId::from("/redfish/v1/TaskService/Tasks/7/Monitor".to_string()),
        retry_after_seconds: None,
        task: None,
    };
    for reference in [monitor_with_task, sub_monitor] {
        let read = bmc
            .task(&reference)
            .await
            .expect("reads the canonical Task resource");
        assert_eq!(read.id, "7");
        assert_eq!(read.task_state, Some(TaskState::Running));
        assert_eq!(
            read.payload
                .as_ref()
                .and_then(|payload| payload.http_operation.as_deref()),
            Some("POST")
        );
    }

    let missing = OperationReference::RedfishTask {
        uri: ODataId::from("/redfish/v1/TaskService/Tasks/missing".to_string()),
        retry_after_seconds: None,
        task: None,
    };
    assert!(matches!(
        bmc.task(&missing).await,
        Err(PlatformError::Bmc { status: 404, .. })
    ));

    let monitor_only = OperationReference::RedfishTask {
        uri: ODataId::from("/redfish/v1/TaskService/TaskMonitors/7".to_string()),
        retry_after_seconds: None,
        task: None,
    };
    assert_eq!(
        bmc.task(&monitor_only).await.err(),
        Some(PlatformError::Unsupported)
    );

    let vendor_job = OperationReference::VendorJob {
        uri: ODataId::from(
            "/redfish/v1/Managers/iDRAC.Embedded.1/Oem/Dell/Jobs/JID_42".to_string(),
        ),
        job_id: "JID_42".parse().expect("nonempty"),
        retry_after_seconds: None,
    };
    assert_eq!(
        bmc.task(&vendor_job).await.err(),
        Some(PlatformError::Unsupported)
    );
}

#[tokio::test]
async fn tasks_expands_the_collection_and_resolves_unexpanded_references() {
    let bmc = serving_task_service(
        Router::new()
            .route(
                "/redfish/v1/TaskService/Tasks",
                get(|uri: axum::http::Uri| async move {
                    assert_eq!(uri.query(), Some("$expand=.($levels=1)"));
                    axum::Json(json!({
                        "@odata.id": "/redfish/v1/TaskService/Tasks",
                        "@odata.type": "#TaskCollection.TaskCollection",
                        "Name": "Task Collection",
                        "Members": [
                            with_envelope(
                                "/redfish/v1/TaskService/Tasks/1",
                                "1",
                                json!({"TaskState": "Running"}),
                            ),
                            {"@odata.id": "/redfish/v1/TaskService/Tasks/2"},
                        ],
                    }))
                }),
            )
            .route(
                "/redfish/v1/TaskService/Tasks/2",
                get(|| async {
                    axum::Json(with_envelope(
                        "/redfish/v1/TaskService/Tasks/2",
                        "2",
                        json!({"TaskState": "Completed"}),
                    ))
                }),
            ),
    )
    .await;

    let tasks = bmc.tasks().await.expect("lists tasks");
    let summary: Vec<(&str, Option<TaskState>)> = tasks
        .iter()
        .map(|task| (task.id.as_str(), task.task_state))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("1", Some(TaskState::Running)),
            ("2", Some(TaskState::Completed)),
        ]
    );

    let without_task_service = serving(Router::new()).await;
    assert_eq!(
        without_task_service.tasks().await.err(),
        Some(PlatformError::Unsupported)
    );
}
