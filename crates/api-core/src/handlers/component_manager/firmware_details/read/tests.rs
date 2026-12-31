// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_instrument::testing::capture_logs;
use carbide_test_support::{Check, check_values, value_scenarios};
use component_manager::firmware_inventory::{FirmwareComponent, FirmwareInventoryEntry};
use component_manager::firmware_jobs::FirmwareJobObservation;
use model::firmware::FirmwareComponentType;

use super::*;

/// The real admission owner queues this request behind a blocked handler. The
/// listener receipt layer must stamp it first, so its shorter RPC budget is
/// already exhausted when admission grants the slot.
#[tokio::test]
async fn admission_queue_time_consumes_the_original_rpc_budget() {
    use axum::http::StatusCode;
    use tower::ServiceExt;

    use crate::admission::{ApiAdmissionControl, enforce_grpc};
    use crate::cfg::file::ApiAdmissionControlConfig;
    let test_meter = carbide_utils::test_support::test_meter::TestMeter::default();
    let shutdown = tokio_util::sync::CancellationToken::new();
    let mut tasks = tokio::task::JoinSet::new();
    let control = ApiAdmissionControl::from_config(
        &ApiAdmissionControlConfig {
            max_work_in_flight: 1,
            max_pending: 4,
            max_work_in_flight_per_client: 1,
            max_pending_per_client: 4,
            pending_timeout: Duration::from_secs(5),
            ..Default::default()
        },
        &test_meter.meter(),
        carbide_instrument::Instrumentation::new(test_meter.meter()),
        shutdown.clone(),
        &mut tasks,
    )
    .unwrap()
    .unwrap();
    let arrived = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handler_entered = entered.clone();
    let router = axum::Router::new()
        .route(
            ::rpc::service_path!("Hold"),
            axum::routing::get({
                let arrived = arrived.clone();
                let release = release.clone();
                move || {
                    let arrived = arrived.clone();
                    let release = release.clone();
                    async move {
                        arrived.notify_one();
                        release.notified().await;
                        StatusCode::OK
                    }
                }
            }),
        )
        .route(
            ::rpc::service_path!("GetComponentFirmwareDetails"),
            axum::routing::get(move |request: axum::extract::Request| async move {
                handler_entered.store(true, std::sync::atomic::Ordering::SeqCst);
                let request = Request::from_http(request);
                assert!(
                    grpc_request_deadline(&request)
                        .unwrap()
                        .is_some_and(|deadline| deadline <= Instant::now())
                );
                StatusCode::OK
            }),
        )
        .layer(axum::middleware::from_fn_with_state(control, enforce_grpc))
        .layer(crate::api::grpc_receipt_layer());
    let holding = tokio::spawn(
        router.clone().oneshot(
            axum::http::Request::builder()
                .uri(::rpc::service_path!("Hold"))
                .body(axum::body::Body::empty())
                .unwrap(),
        ),
    );
    tokio::time::timeout(Duration::from_secs(10), arrived.notified())
        .await
        .unwrap();
    let mut queued = Box::pin(
        router.oneshot(
            axum::http::Request::builder()
                .uri(::rpc::service_path!("GetComponentFirmwareDetails"))
                .header("grpc-timeout", "1S")
                .body(axum::body::Body::empty())
                .unwrap(),
        ),
    );
    assert!(futures::poll!(&mut queued).is_pending());

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2)).await;
    release.notify_one();
    let response = queued.await.unwrap();
    tokio::time::resume();

    assert_eq!(response.status(), StatusCode::OK);
    assert!(entered.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!response.headers().contains_key("grpc-status"));
    assert_eq!(holding.await.unwrap().unwrap().status(), StatusCode::OK);
    shutdown.cancel();
    tasks.shutdown().await;
}

/// This public wire validation is distinct from the loader's repeated-slot
/// support; duplicate managed IDs must never reach preparation.
#[test]
fn targets_require_bounded_unique_typed_ids() {
    let target = |count: u128| {
        Target::SwitchIds(rpc::SwitchIdList {
            ids: (0..count)
                .map(|id| uuid::Uuid::from_u128(id).into())
                .collect(),
        })
    };
    let duplicate = Target::PowerShelfIds(rpc::PowerShelfIdList {
        ids: vec![uuid::Uuid::nil().into(); 2],
    });

    check_values(
        [
            Check {
                scenario: "empty",
                input: target(0),
                expect: false,
            },
            Check {
                scenario: "maximum",
                input: target(64),
                expect: true,
            },
            Check {
                scenario: "oversized",
                input: target(65),
                expect: false,
            },
            Check {
                scenario: "typed host selection",
                input: Target::MachineIds(::rpc::common::HostMachineIdList {
                    machine_ids: vec![
                        carbide_uuid::machine::HostMachineId::try_from(
                            carbide_uuid::machine::MachineId::new(
                                carbide_uuid::machine::MachineIdSource::ProductBoardChassisSerial,
                                [9; 32],
                                carbide_uuid::machine::MachineType::Host,
                            ),
                        )
                        .expect("typed host fixture"),
                    ],
                }),
                expect: true,
            },
            Check {
                scenario: "duplicate typed shelves",
                input: duplicate,
                expect: false,
            },
        ],
        |target| validate_target(&target).is_ok(),
    );
}

/// Only matching caller identity may publish the collection. Member failure
/// preserves lookup identity and healthy peers; no name or version is inferred.
#[test]
fn inventory_projection_preserves_members_and_rejects_foreign_results() {
    let mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    let entries = vec![
        FirmwareInventoryEntry {
            inventory_id: Some("lookup".into()),
            firmware: Ok(FirmwareComponent {
                id: None,
                name: Some("BMC".into()),
                version: Some(String::new()),
                resource_uri: Some("private-artifact-location".into()),
                update_target: None,
                description: None,
                release_date: None,
            }),
        },
        FirmwareInventoryEntry {
            inventory_id: Some("unreadable".into()),
            firmware: Err(FirmwareReadError::ReadFailed),
        },
    ];
    let result = installed_from_inventory(
        Ok(vec![ComponentFirmwareInventoryResult {
            mac_address: mac,
            rms_target: None,
            inventory: Ok(entries),
        }]),
        mac,
        Source::Rms,
        Instant::now() + READ_TIMEOUT,
    )
    .section;

    let Some(InstalledResult::Inventory(inventory)) = result.result else {
        panic!("expected inventory")
    };
    assert!(result.observed_at.is_some());
    assert_eq!(result.source, Some(Source::Rms as i32));
    assert_eq!(inventory.entries.len(), 2);
    assert_eq!(
        inventory.entries[0].result,
        Some(MemberResult::Component(
            rpc::ComponentFirmwareInstalledComponent {
                id: None,
                name: Some("BMC".into()),
                version: Some(String::new())
            }
        ))
    );
    assert_eq!(
        inventory.entries[1].result,
        Some(MemberResult::Error(firmware_error(ErrorCode::ReadFailed)))
    );
    assert_eq!(
        inventory.entries[1].inventory_id.as_deref(),
        Some("unreadable")
    );
    assert!(!format!("{inventory:?}").contains("private-artifact-location"));

    let empty = installed_from_inventory(
        Ok(vec![ComponentFirmwareInventoryResult {
            mac_address: mac,
            rms_target: None,
            inventory: Ok(vec![]),
        }]),
        mac,
        Source::Rms,
        Instant::now() + READ_TIMEOUT,
    )
    .section;
    assert!(
        matches!(empty.result, Some(InstalledResult::Inventory(ref rows)) if rows.entries.is_empty())
    );
    assert!(empty.observed_at.is_some());

    for results in [
        vec![],
        vec![ComponentFirmwareInventoryResult {
            mac_address: MacAddress::new([2; 6]),
            rms_target: None,
            inventory: Ok(vec![]),
        }],
    ] {
        let result = super::installed_from_inventory(
            Ok(results),
            mac,
            Source::Rms,
            Instant::now() + READ_TIMEOUT,
        )
        .section;
        assert!(
            matches!(result.result, Some(InstalledResult::Error(error)) if error.code == ErrorCode::ReadFailed as i32)
        );
        assert!(result.observed_at.is_none());
    }
}

/// Frozen host targets and configured defaults use the same component names so
/// clients can compare them without translating display labels. Typed references
/// also preserve identity without parsing those names.
#[test]
fn host_targets_preserve_component_names_and_typed_references() {
    use model::firmware::DriveModel;

    use self::rpc::HostFirmwareComponentType as RpcComponentType;
    use self::rpc::component_firmware_work_target::Target;

    check_values(
        [
            // The human display label is BMC, but configuration stores bmc.
            Check {
                scenario: "ordinary component uses its stored slug",
                input: FirmwareComponentType::Bmc,
                expect: Some(Target::Host(rpc::ComponentHostFirmwareTarget {
                    component: Some("bmc".into()),
                    version: None,
                    component_ref: Some(rpc::HostFirmwareComponentRef {
                        r#type: RpcComponentType::Bmc as i32,
                        drive_model: None,
                    }),
                })),
            },
            // The action mapper must use the shared conversion for Cx8 too.
            Check {
                scenario: "Cx8 retains its own type",
                input: FirmwareComponentType::Cx8,
                expect: Some(Target::Host(rpc::ComponentHostFirmwareTarget {
                    component: Some("cx8".into()),
                    version: None,
                    component_ref: Some(rpc::HostFirmwareComponentRef {
                        r#type: RpcComponentType::Cx8 as i32,
                        drive_model: None,
                    }),
                })),
            },
            // A generic drive slug would discard the configured model selector.
            Check {
                scenario: "drive retains the exact model",
                input: FirmwareComponentType::Drive {
                    model: DriveModel::new("ACME Disk").expect("valid fixture model"),
                },
                expect: Some(Target::Host(rpc::ComponentHostFirmwareTarget {
                    component: Some("drive-ACME Disk".into()),
                    version: None,
                    component_ref: Some(rpc::HostFirmwareComponentRef {
                        r#type: RpcComponentType::Drive as i32,
                        drive_model: Some("ACME Disk".into()),
                    }),
                })),
            },
        ],
        |component| {
            work_target(FirmwareWork::Host {
                component: Some(component),
                version: None,
            })
            .target
        },
    );
}

/// Wire conversion preserves job and recovery handles, timestamps, request
/// sources, and initiators when an unsafe object ID is omitted. Current work and
/// replacement requests keep independent targets and times so clients can follow
/// each operation.
#[test]
fn stored_actions_preserve_recorded_metadata_and_target_variants() {
    use self::rpc::component_firmware_work_target::Target as WorkTarget;
    use super::super::{CurrentFirmwareWork, FirmwareRequestEvidence};

    let started_at: chrono::DateTime<chrono::Utc> =
        "2026-11-01T01:02:03.123456789Z".parse().unwrap();
    let requested_at: chrono::DateTime<chrono::Utc> =
        "2026-11-02T04:05:06.987654321Z".parse().unwrap();

    check_values(
        [
            // Object ID filtering must leave host targets and request metadata alone.
            Check {
                scenario: "host mapper preserves the supplied request version and metadata",
                input: (
                    vec![CurrentFirmwareWork {
                        work: FirmwareWork::Host {
                            component: Some(FirmwareComponentType::Bmc),
                            version: Some("current:host/version".into()),
                        },
                        job_id: Some("scout-task".into()),
                        started_at: Some(started_at),
                        password_recovery_job_id: None,
                    }],
                    vec![FirmwareRequestEvidence {
                        source: FirmwareRequestSource::HostReprovision,
                        work: FirmwareWork::Host {
                            component: None,
                            version: Some("requested-host-version".into()),
                        },
                        requested_at: Some(requested_at),
                        initiator: Some("host-operator".into()),
                    }],
                ),
                expect: rpc::ComponentStoredFirmwareActions {
                    current: vec![rpc::ComponentCurrentFirmwareWork {
                        target: Some(rpc::ComponentFirmwareWorkTarget {
                            target: Some(WorkTarget::Host(rpc::ComponentHostFirmwareTarget {
                                component: Some("bmc".into()),
                                version: Some("current:host/version".into()),
                                component_ref: Some(rpc::HostFirmwareComponentRef {
                                    r#type: rpc::HostFirmwareComponentType::Bmc as i32,
                                    drive_model: None,
                                }),
                            })),
                        }),
                        job_id: Some("scout-task".into()),
                        started_at: Some(started_at.into()),
                        password_recovery_job_id: None,
                    }],
                    outstanding_requests: vec![rpc::ComponentFirmwareRequest {
                        source: rpc::ComponentFirmwareRequestSource::HostReprovision as i32,
                        target: Some(rpc::ComponentFirmwareWorkTarget {
                            target: Some(WorkTarget::Host(rpc::ComponentHostFirmwareTarget {
                                component: None,
                                version: Some("requested-host-version".into()),
                                component_ref: None,
                            })),
                        }),
                        requested_at: Some(requested_at.into()),
                        initiator: Some("host-operator".into()),
                    }],
                    ..Default::default()
                },
            },
            // Current work and replacement requests remain independent: omit the
            // unsafe current ID while retaining the safe request and legacy absence.
            Check {
                scenario: "firmware-object keeps a safe request and absent metadata",
                input: (
                    vec![CurrentFirmwareWork {
                        work: FirmwareWork::FirmwareObject {
                            object_id: Some("https://artifacts.example/current-object".into()),
                        },
                        job_id: Some("firmware-job".into()),
                        started_at: None,
                        password_recovery_job_id: None,
                    }],
                    vec![FirmwareRequestEvidence {
                        source: FirmwareRequestSource::RackMaintenance,
                        work: FirmwareWork::FirmwareObject {
                            object_id: Some("requested-object".into()),
                        },
                        requested_at: None,
                        initiator: None,
                    }],
                ),
                expect: rpc::ComponentStoredFirmwareActions {
                    current: vec![rpc::ComponentCurrentFirmwareWork {
                        target: Some(rpc::ComponentFirmwareWorkTarget {
                            target: Some(WorkTarget::FirmwareObject(
                                rpc::ComponentFirmwareObjectTarget { object_id: None },
                            )),
                        }),
                        job_id: Some("firmware-job".into()),
                        started_at: None,
                        password_recovery_job_id: None,
                    }],
                    outstanding_requests: vec![rpc::ComponentFirmwareRequest {
                        source: rpc::ComponentFirmwareRequestSource::RackMaintenance as i32,
                        target: Some(rpc::ComponentFirmwareWorkTarget {
                            target: Some(WorkTarget::FirmwareObject(
                                rpc::ComponentFirmwareObjectTarget {
                                    object_id: Some("requested-object".into()),
                                },
                            )),
                        }),
                        requested_at: None,
                        initiator: None,
                    }],
                    ..Default::default()
                },
            },
            // Withholding a replacement NVOS ID must preserve current image work,
            // recovery handles, and the request's explicitly empty initiator.
            Check {
                scenario: "NVOS keeps its current ID and empty request initiator",
                input: (
                    vec![CurrentFirmwareWork {
                        work: FirmwareWork::Nvos {
                            object_id: Some("submitted-image".into()),
                            version: Some("current-nvos-version".into()),
                        },
                        job_id: Some("image-job".into()),
                        started_at: Some(started_at),
                        password_recovery_job_id: Some("recovery-job".into()),
                    }],
                    vec![FirmwareRequestEvidence {
                        source: FirmwareRequestSource::SwitchReprovision,
                        work: FirmwareWork::Nvos {
                            object_id: Some("https://artifacts.example/requested-image".into()),
                            version: None,
                        },
                        requested_at: Some(requested_at),
                        initiator: Some(String::new()),
                    }],
                ),
                expect: rpc::ComponentStoredFirmwareActions {
                    current: vec![rpc::ComponentCurrentFirmwareWork {
                        target: Some(rpc::ComponentFirmwareWorkTarget {
                            target: Some(WorkTarget::Nvos(rpc::ComponentNvosFirmwareTarget {
                                object_id: Some("submitted-image".into()),
                                version: Some("current-nvos-version".into()),
                            })),
                        }),
                        job_id: Some("image-job".into()),
                        started_at: Some(started_at.into()),
                        password_recovery_job_id: Some("recovery-job".into()),
                    }],
                    outstanding_requests: vec![rpc::ComponentFirmwareRequest {
                        source: rpc::ComponentFirmwareRequestSource::SwitchReprovision as i32,
                        target: Some(rpc::ComponentFirmwareWorkTarget {
                            target: Some(WorkTarget::Nvos(rpc::ComponentNvosFirmwareTarget {
                                object_id: None,
                                version: None,
                            })),
                        }),
                        requested_at: Some(requested_at.into()),
                        initiator: Some(String::new()),
                    }],
                    ..Default::default()
                },
            },
            // The other two caller/target paths must also withhold unsafe IDs.
            // Mixed actions preserve ordering, an already absent ID, and populated
            // request metadata; the version's colon and slash remain unchanged.
            Check {
                scenario: "withheld and absent IDs preserve their actions and metadata",
                input: (
                    vec![
                        CurrentFirmwareWork {
                            work: FirmwareWork::Nvos {
                                object_id: Some(
                                    "https://user:private-token@artifacts.example/image".into(),
                                ),
                                version: Some("current:nvos/version".into()),
                            },
                            job_id: Some("image-job".into()),
                            started_at: Some(started_at),
                            password_recovery_job_id: Some("recovery-job".into()),
                        },
                        CurrentFirmwareWork {
                            work: FirmwareWork::FirmwareObject { object_id: None },
                            job_id: None,
                            started_at: None,
                            password_recovery_job_id: None,
                        },
                    ],
                    vec![FirmwareRequestEvidence {
                        source: FirmwareRequestSource::RackMaintenance,
                        work: FirmwareWork::FirmwareObject {
                            object_id: Some(
                                "https://user:private-token@artifacts.example/fw".into(),
                            ),
                        },
                        requested_at: Some(requested_at),
                        initiator: Some("rack-operator".into()),
                    }],
                ),
                expect: rpc::ComponentStoredFirmwareActions {
                    current: vec![
                        rpc::ComponentCurrentFirmwareWork {
                            target: Some(rpc::ComponentFirmwareWorkTarget {
                                target: Some(WorkTarget::Nvos(rpc::ComponentNvosFirmwareTarget {
                                    object_id: None,
                                    version: Some("current:nvos/version".into()),
                                })),
                            }),
                            job_id: Some("image-job".into()),
                            started_at: Some(started_at.into()),
                            password_recovery_job_id: Some("recovery-job".into()),
                        },
                        rpc::ComponentCurrentFirmwareWork {
                            target: Some(rpc::ComponentFirmwareWorkTarget {
                                target: Some(WorkTarget::FirmwareObject(
                                    rpc::ComponentFirmwareObjectTarget { object_id: None },
                                )),
                            }),
                            job_id: None,
                            started_at: None,
                            password_recovery_job_id: None,
                        },
                    ],
                    outstanding_requests: vec![rpc::ComponentFirmwareRequest {
                        source: rpc::ComponentFirmwareRequestSource::RackMaintenance as i32,
                        target: Some(rpc::ComponentFirmwareWorkTarget {
                            target: Some(WorkTarget::FirmwareObject(
                                rpc::ComponentFirmwareObjectTarget { object_id: None },
                            )),
                        }),
                        requested_at: Some(requested_at.into()),
                        initiator: Some("rack-operator".into()),
                    }],
                    ..Default::default()
                },
            },
        ],
        |(current, request)| {
            stored_actions(StoredFirmwareActions {
                current,
                outstanding_requests: request,
            })
        },
    );
}

/// Display filtering must hide locations and structured input without rewriting
/// safe opaque IDs. Each group protects a distinct way private input could be
/// mistaken for an ID; the action conversion test covers the caller wiring.
#[test]
fn displayed_firmware_object_ids_exclude_private_input() {
    value_scenarios!(run = |id: &str| displayable_firmware_object_id(id.to_owned());
        // Inspection trims edge whitespace and permits interior U+0085 whitespace;
        // neither that inspection nor unquoting may rewrite accepted bytes.
        "accepted bytes stay exact" {
            "\t fw-é%41\u{0085}id\r\n" => Some("\t fw-é%41\u{0085}id\r\n".into()),
            r#""fw\u002d1""# => Some(r#""fw\u002d1""#.into()),
        }
        // A nonempty stored ID does not become absent just because inspection trims it.
        "whitespace-only ID stays exact" { " \t " => Some(" \t ".into()) }
        // Absent identity must not become a displayed empty string.
        "empty ID has no identity" { "" => None }
        // Escaped locations remain withheld after decoding.
        "quoted location" { r#""https:\/\/user:private-token@artifacts.example/fw""# => None }
        // A Unicode escape must reveal its forbidden delimiter before inspection.
        "quoted Unicode path delimiter" { r#""fw\u002fprivate-token""# => None }
        // Repeated unquoting would turn this nested quoted value into an accepted ID.
        "nested quotes are not decoded twice" { r#""\"fw-1\"""# => None }
        // A valid string prefix does not make trailing non-JSON input displayable.
        "quoted value with trailing data" { r#""fw-1" trailing"# => None }
        // Rust rejects malformed UTF-16 rather than accepting Go's replacement character.
        "unpaired UTF-16 escape" { r#""fw-\ud800""# => None }
        // Structured text may be embedded after an otherwise ordinary prefix.
        "inline payload" { r#"fw {"token":"private-token"}"# => None }
        // Bracketed input must not rely on quotes or braces to be rejected.
        "bracketed payload" { "[private-token]" => None }
        // Locations need not have a scheme, and a scheme need not have slashes.
        "relative path" { "images/fw.bin" => None }
        "scheme without path" { "mailto:private-token" => None }
        // Backslash paths have no forward slash for the URI guard to catch.
        "backslash path" { r"images\private-token" => None }
        // Query, userinfo, and fragment text can each expose credentials by itself.
        "URI metadata delimiters" {
            "fw?private-token" => None,
            "user@private-token" => None,
            "fw#private-token" => None,
        }
        // Assignment syntax can expose a token without any URI delimiter.
        "credential assignment" { "token=private-token" => None }
        // Invisible text must not make an unsafe value look like an ordinary ID.
        "format character" { "fw\u{200b}private-token" => None }
        "embedded ASCII control" { "fw\nprivate-token" => None }
        // A C1 control is neither ASCII nor the permitted whitespace exception.
        "embedded C1 control" { "fw\u{009f}private-token" => None }
        // Inspect every escape: a valid first escape must not hide a malformed later one.
        "later malformed percent escape" { "fw%41%2z" => None }
        "incomplete percent escape" { "fw%2" => None }
    );
}

/// Terminal tracking is history; unavailable references establish no active
/// operation. A sampled stage survives a failure reading persistent tracking.
#[test]
fn backend_projection_excludes_history_and_keeps_uncertainty() {
    let mac = MacAddress::new([2; 6]);
    let job = |id: &str, state| FirmwareJobObservation {
        kind: FirmwareJobKind::FirmwareObject,
        job_id: id.into(),
        state,
    };
    let result = backend_work(
        ComponentFirmwareJobsResult {
            mac_address: mac,
            jobs: Ok(vec![
                job("active", Ok(FirmwareState::InProgress)),
                job("terminal", Ok(FirmwareState::Completed)),
                job("missing", Err(FirmwareJobReadError::JobNotFound)),
            ]),
            staged: Some(StagedFirmwareJob::Failed),
        },
        Source::Rms,
        Instant::now() + READ_TIMEOUT,
    );

    assert_eq!(result.source, Some(Source::Rms as i32));
    assert!(result.observed_at.is_some());
    assert_eq!(
        result.active_jobs[0].kind,
        rpc::ComponentFirmwareJobKind::FirmwareObject as i32
    );
    assert_eq!(
        result.active_jobs[0].state,
        rpc::ComponentFirmwareActiveJobState::InProgress as i32
    );
    assert_eq!(
        result
            .active_jobs
            .iter()
            .map(|job| job.job_id.as_str())
            .collect::<Vec<_>>(),
        ["active"]
    );
    assert_eq!(result.unresolved_references[0].job_id, "missing");
    assert_eq!(
        result.unresolved_references[0].error.as_ref().unwrap().code,
        ErrorCode::JobNotFound as i32
    );
    assert!(result.local_stage.is_none());
    assert!(!format!("{result:?}").contains("terminal"));

    let result = backend_work(
        ComponentFirmwareJobsResult {
            mac_address: mac,
            jobs: Err(FirmwareJobReadError::TrackingReadFailed),
            staged: Some(StagedFirmwareJob::Submitting {
                system_image_job_id: "preceding-image".into(),
            }),
        },
        Source::Rms,
        Instant::now() + READ_TIMEOUT,
    );

    assert_eq!(
        result.error.as_ref().unwrap().code,
        ErrorCode::TrackingReadFailed as i32
    );
    assert!(result.observed_at.is_some());
    let stage = result.local_stage.unwrap();
    assert_eq!(stage.system_image_job_id, "preceding-image");
    assert_eq!(
        stage.state,
        rpc::ComponentFirmwareLocalStageState::Submitting as i32
    );

    let failed_reply = backend_work(
        ComponentFirmwareJobsResult {
            mac_address: mac,
            jobs: Err(FirmwareJobReadError::TrackingReadFailed),
            staged: None,
        },
        Source::Rms,
        Instant::now() + READ_TIMEOUT,
    );

    assert_eq!(
        failed_reply.error.as_ref().unwrap().code,
        ErrorCode::TrackingReadFailed as i32
    );
    assert!(failed_reply.observed_at.is_some());
    assert!(failed_reply.local_stage.is_none());
    assert!(
        backend_error(ErrorCode::DeadlineExceeded, Some(Source::Rms))
            .observed_at
            .is_none()
    );

    let logs = capture_logs(|| {
        assert_eq!(
            backend_failure(ComponentManagerError::Internal("private-payload".into())),
            ErrorCode::ReadFailed
        )
    });
    assert!(
        logs.iter()
            .any(|log| log.field("error_category") == Some("ReadFailed"))
    );
    assert!(
        logs.iter()
            .all(|log| !format!("{log:?}").contains("private-payload"))
    );
}

/// The new public comparison retains unknown classification and proposal
/// absence, but does not publish opaque targets or backend diagnostic text.
#[test]
fn comparisons_preserve_unknown_values_without_exposing_targets() {
    let mut response = Ok(vec![DeviceFirmwareExpectations {
        node_id: "requested-host".into(),
        expectations: Ok(vec![
            component_manager::FirmwareExpectation {
                component: Some("BMC".into()),
                proposed_version: None,
                sku_id: Some("sku-a".into()),
                reported_target: Some("https://private-target?token=private".into()),
                status: FirmwareExpectationStatus::Unknown(74),
                installed: None,
            };
            2
        ]),
    }]);
    // Look up a foreign identity while the legitimate node is still present.
    let foreign = expected_from_comparisons(
        &mut response,
        "other-host",
        Some(Instant::now() + READ_TIMEOUT),
    )
    .section;
    assert!(
        matches!(foreign.result, Some(ExpectedResult::Error(error)) if error.code == ErrorCode::ReadFailed as i32)
    );
    let result = expected_from_comparisons(
        &mut response,
        "requested-host",
        Some(Instant::now() + READ_TIMEOUT),
    )
    .section;

    let Some(ExpectedResult::Comparisons(rows)) = result.result else {
        panic!("expected comparison")
    };
    assert_eq!(result.source, Some(Source::Rms as i32));
    assert!(result.observed_at.is_some());
    assert_eq!(
        rows.entries[0].status,
        rpc::ComponentFirmwareComparisonStatus::Unrecognized as i32
    );
    assert_eq!(rows.entries[0].component.as_deref(), Some("BMC"));
    assert_eq!(rows.entries[0].sku_id.as_deref(), Some("sku-a"));
    assert_eq!(rows.entries.len(), 2);
    assert_eq!(rows.entries[0], rows.entries[1]);
    assert_eq!(rows.entries[0].unrecognized_status, Some(74));
    assert!(rows.entries[0].proposed_version.is_none());
    assert!(!format!("{rows:?}").contains("private-target"));
}

/// Both manifests arrived before the caller's deadline. Spending the last
/// instant before the optional name scan may cost their links, never their rows.
#[tokio::test(start_paused = true)]
async fn completed_rms_manifests_survive_expiry_before_optional_matching() {
    use librms::protos::rack_manager as rms;
    use model::rack_type::RackProductFamily;
    use rms_mock::test_support::MockRmsApi;

    let rack = RackId::new("rack-a");
    let mut profile = RackProfile {
        product_family: Some(RackProductFamily::Gb200),
        ..Default::default()
    };
    profile.rack_capabilities.compute.count = 2;
    profile.rack_capabilities.compute.vendor = Some("NVIDIA".into());
    let mut reply = rms::CompareFirmwareObjectResponse::default();
    let envelope = reply.response.get_or_insert_default();
    envelope.status = rms::ReturnCode::Success as i32;
    let devices = ["node-a", "node-b"].map(|id| {
        envelope.node_results.push(rms::NodeOperationResult {
            node_id: id.into(),
            status: rms::ReturnCode::Success as i32,
            ..Default::default()
        });
        reply.nodes.push(rms::NodeFirmwareManifestComparison {
            node_id: id.into(),
            components: vec![rms::FirmwareManifestComponentComparison {
                component: "BMC".into(),
                proposed_version: format!("expected-{id}"),
                installed_component: "BMC_0".into(),
                installed_version: "old".into(),
                status: rms::FirmwareComparisonStatus::Mismatched as i32,
                ..Default::default()
            }],
            ..Default::default()
        });
        FirmwareUpgradeDeviceInfo {
            node_id: id.into(),
            mac: "02:00:00:00:00:01".into(),
            bmc_ip: "192.0.2.1".into(),
            bmc_username: "admin".into(),
            bmc_password: "test".into(),
            os_mac: None,
            os_ip: None,
            os_username: None,
            os_password: None,
            os_hostname: None,
        }
    });
    let mock = Arc::new(MockRmsApi::new());
    let manager = component_manager::rms::rms_rack_firmware_update_manager(
        mock.clone(),
        carbide_instrument::Instrumentation::noop(),
    );

    for (run, expire) in [false, true].into_iter().enumerate() {
        mock.enqueue_compare_firmware_object(Ok(reply.clone()))
            .await;
        let deadline = Instant::now() + Duration::from_secs(2);
        let request = RackFirmwareExpectationsRequest {
            rack_id: &rack,
            profile: &profile,
            config_json: "{}",
            components: &[],
            machines: &devices,
            switches: &[],
            power_shelves: &[],
            inventory_associations_deadline: Some(deadline),
        };
        let slots = devices
            .iter()
            .enumerate()
            .map(|(index, device)| (index, device.node_id.clone()))
            .collect();
        let mut read = Box::pin(read_rms_comparisons(&manager, request, slots, deadline));

        // The queued response is immediately ready. RMS yields after validating
        // both manifests and before it spends any time on the installed names.
        assert!(futures::poll!(&mut read).is_pending());
        assert_eq!(mock.compare_firmware_object_calls().await.len(), run + 1);
        if expire {
            tokio::time::advance(Duration::from_secs(2)).await;
        }

        // The control confirms both links are eligible. At expiry, both nodes
        // must still report their respective expected version without a link.
        let results = read.await;
        assert_eq!(results.len(), devices.len());
        for (index, (slot, desired)) in results.into_iter().enumerate() {
            assert_eq!(slot, index);
            let Some(ExpectedResult::Comparisons(rows)) = desired.section.result else {
                panic!("the completed RMS comparison must survive");
            };
            assert_eq!(rows.entries.len(), 1);
            assert_eq!(
                rows.entries[0].proposed_version,
                Some(format!("expected-{}", devices[index].node_id))
            );
            assert_eq!(desired.association.is_some(), !expire);
        }
    }
}

/// A gated result released at virtual expiry must not bypass the final check.
/// Dropping a pending caller also drops the owned read.
#[tokio::test(start_paused = true)]
async fn deadlines_reject_late_ready_results_and_drop_cancelled_work() {
    let result = until_deadline(Instant::now(), async { Ok(()) }).await;
    assert_eq!(result, Err(ErrorCode::DeadlineExceeded));

    let (release, wait) = tokio::sync::oneshot::channel::<()>();
    let mut late = Box::pin(until_deadline(Instant::now() + READ_TIMEOUT, async {
        wait.await.expect("late result is released");
        Ok(())
    }));
    assert!(futures::poll!(&mut late).is_pending());

    tokio::time::advance(READ_TIMEOUT).await;
    release.send(()).unwrap();

    assert_eq!(late.await, Err(ErrorCode::DeadlineExceeded));

    let (release, wait) = tokio::sync::oneshot::channel::<()>();
    let mut read = Box::pin(until_deadline(Instant::now() + READ_TIMEOUT, async {
        wait.await.expect("caller retains release");
        Ok(())
    }));
    assert!(futures::poll!(&mut read).is_pending());

    drop(read);

    assert!(release.is_closed());
}

/// Host defaults preserve component identity and deterministic ordering for clients
/// comparing versions. Unavailable configuration stays distinct from an empty
/// match, and expiry takes precedence over absence.
#[test]
fn host_default_projection_distinguishes_absence_and_expiry() {
    use std::collections::HashMap;

    use bmc_vendor::BMCVendor;
    use carbide_firmware::FirmwareConfig;
    use model::firmware::{DriveModel, Firmware, FirmwareComponent, FirmwareEntry};
    use model::site_explorer::EndpointExplorationReport;

    let host: model::machine::HostMachine =
        model::test_support::machine_snapshot::host_machine().into();
    let expected = |result| rpc::ComponentFirmwareExpected {
        source: Some(Source::EffectiveHostConfiguration as i32),
        observed_at: None,
        result: Some(result),
    };
    // An available version without a default is a known model with empty
    // expectations, rather than a missing configuration.
    let configured = Firmware {
        vendor: BMCVendor::Dell,
        model: "configured-host".into(),
        components: HashMap::from([(
            FirmwareComponentType::Bmc,
            FirmwareComponent {
                known_firmware: vec![FirmwareEntry {
                    version: "available-only".into(),
                    default: false,
                    ..Default::default()
                }],
                ..Default::default()
            },
        )]),
        ..Default::default()
    };
    // Distinct defaults exercise name ordering, the drive selector and the
    // unknown-component sentinel in the configured-default projection itself.
    let with_defaults = Firmware {
        vendor: BMCVendor::Dell,
        model: "host-with-defaults".into(),
        components: [
            (FirmwareComponentType::Uefi, "uefi-default"),
            (
                FirmwareComponentType::Drive {
                    model: DriveModel::new("ACME Disk").unwrap(),
                },
                "drive-default",
            ),
            (FirmwareComponentType::Cx8, "cx8-default"),
            (FirmwareComponentType::Unknown, "unknown-default"),
        ]
        .into_iter()
        .map(|(component, version)| {
            (
                component,
                FirmwareComponent {
                    known_firmware: vec![FirmwareEntry {
                        version: version.into(),
                        default: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
        })
        .collect(),
        ..Default::default()
    };
    let config = FirmwareConfig::new(
        Default::default(),
        &HashMap::from([
            ("host".into(), configured),
            ("defaults".into(), with_defaults),
        ]),
        &HashMap::new(),
    );

    check_values(
        [
            Check {
                scenario: "expiry wins over unavailable configuration",
                input: (None, true),
                expect: expected(ExpectedResult::Error(firmware_error(
                    ErrorCode::DeadlineExceeded,
                ))),
            },
            Check {
                scenario: "nonexpired absent catalog is unavailable",
                input: (None, false),
                expect: expected(ExpectedResult::Error(firmware_error(
                    ErrorCode::ConfigurationUnavailable,
                ))),
            },
            Check {
                scenario: "nonexpired unmatched report is unavailable",
                input: (Some("unconfigured-host"), false),
                expect: expected(ExpectedResult::Error(firmware_error(
                    ErrorCode::ConfigurationUnavailable,
                ))),
            },
            Check {
                scenario: "matched model without defaults has empty expectations",
                input: (Some("configured-host"), false),
                expect: expected(ExpectedResult::Host(
                    rpc::ComponentHostFirmwareExpectations {
                        vendor: "dell".into(),
                        model: "configured-host".into(),
                        entries: vec![],
                    },
                )),
            },
            Check {
                scenario: "populated defaults retain exact references in component-name order",
                input: (Some("host-with-defaults"), false),
                expect: expected(ExpectedResult::Host(
                    rpc::ComponentHostFirmwareExpectations {
                        vendor: "dell".into(),
                        model: "host-with-defaults".into(),
                        entries: vec![
                            rpc::ComponentHostFirmwareExpectation {
                                component: "cx8".into(),
                                version: "cx8-default".into(),
                                component_ref: Some(rpc::HostFirmwareComponentRef {
                                    r#type: rpc::HostFirmwareComponentType::Cx8 as i32,
                                    drive_model: None,
                                }),
                            },
                            rpc::ComponentHostFirmwareExpectation {
                                component: "drive-ACME Disk".into(),
                                version: "drive-default".into(),
                                component_ref: Some(rpc::HostFirmwareComponentRef {
                                    r#type: rpc::HostFirmwareComponentType::Drive as i32,
                                    drive_model: Some("ACME Disk".into()),
                                }),
                            },
                            rpc::ComponentHostFirmwareExpectation {
                                component: "uefi".into(),
                                version: "uefi-default".into(),
                                component_ref: Some(rpc::HostFirmwareComponentRef {
                                    r#type: rpc::HostFirmwareComponentType::Uefi as i32,
                                    drive_model: None,
                                }),
                            },
                            rpc::ComponentHostFirmwareExpectation {
                                component: "unknown".into(),
                                version: "unknown-default".into(),
                                component_ref: Some(rpc::HostFirmwareComponentRef {
                                    r#type: rpc::HostFirmwareComponentType::Unspecified as i32,
                                    drive_model: None,
                                }),
                            },
                        ],
                    },
                )),
            },
        ],
        |(model, expired)| {
            let mut context = FirmwareReadContext::default();
            if let Some(model) = model {
                context.host_catalog = Some(config.create_snapshot());
                context.host_reports.insert(
                    host.status.bmc_info.ip.expect("fixture BMC IP"),
                    EndpointExplorationReport {
                        vendor: Some(BMCVendor::Dell),
                        model: Some(model.into()),
                        ..Default::default()
                    },
                );
            }
            let deadline = if expired {
                Instant::now()
            } else {
                Instant::now() + READ_TIMEOUT
            };

            host_expected(&context, &host, false, deadline).section
        },
    );

    // A previous device can leave a report at the same BMC IP. Its matching
    // vendor/model still selects the catalog, but cannot identify live members.
    let report = EndpointExplorationReport {
        vendor: Some(BMCVendor::Dell),
        model: Some("host-with-defaults".into()),
        managers: vec![model::site_explorer::Manager {
            ethernet_interfaces: vec![model::site_explorer::EthernetInterface {
                mac_address: Some(host.status.bmc_info.mac.expect("fixture BMC MAC")),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut context = FirmwareReadContext {
        host_catalog: Some(config.create_snapshot()),
        ..Default::default()
    };
    for (reason, report) in [
        (
            "different managed machine",
            EndpointExplorationReport {
                machine_id: Some(carbide_uuid::machine::MachineId::new(
                    carbide_uuid::machine::MachineIdSource::ProductBoardChassisSerial,
                    [234; 32],
                    carbide_uuid::machine::MachineType::Host,
                )),
                ..report.clone()
            },
        ),
        (
            "explicit switch identity",
            EndpointExplorationReport {
                switch_id: Some(uuid::Uuid::from_u128(42).into()),
                ..report.clone()
            },
        ),
        (
            "reported shelf without a managed ID",
            EndpointExplorationReport {
                chassis: vec![model::site_explorer::Chassis {
                    id: "powershelf".into(),
                    ..Default::default()
                }],
                ..report
            },
        ),
    ] {
        context
            .host_reports
            .insert(host.status.bmc_info.ip.unwrap(), report);
        let result = host_expected(&context, &host, true, Instant::now() + READ_TIMEOUT);
        assert!(
            matches!(result.section.result, Some(ExpectedResult::Host(rows)) if !rows.entries.is_empty()),
            "{reason}: configured defaults remain visible"
        );
        assert!(result.association.is_none(), "{reason}");
    }
}
