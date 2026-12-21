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

use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{Response, Uri};
use axum::routing::get;
use clap::Parser;
use futures_util::StreamExt;
use prost::Message;
use sha2::{Digest, Sha256};

use super::*;

const TEST_MACHINE: &str = "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg";

#[derive(Default)]
struct Calls {
    reports: Vec<Bytes>,
    lose_report_once: bool,
    compete_on_poll: Option<(usize, PathBuf)>,
    partial_body_polls: Option<([usize; 2], PathBuf)>,
    retry_slow_lookup: Option<(usize, PathBuf)>,
    offers: std::collections::VecDeque<rpc_forge::ForgeAgentControlResponse>,
    failed_poll: Option<usize>,
    action: rpc_forge::ForgeAgentControlResponse,
    downloads: usize,
    polls: usize,
}

async fn grpc_stub(
    State(calls): State<Arc<Mutex<Calls>>>,
    uri: Uri,
    body: Bytes,
) -> Response<Body> {
    let mut calls = calls.lock().unwrap();
    let mut payload = Vec::new();
    let status = match uri.path() {
        "/forge.Forge/ForgeAgentControl" => {
            calls.polls += 1;
            if let Some((first, gate)) = &calls.retry_slow_lookup {
                if *first == calls.polls {
                    return tonic::Status::unavailable("retry the preliminary poll").into_http();
                }
                if *first + 1 == calls.polls {
                    std::fs::write(gate, []).unwrap();
                }
            }
            if let Some((polls, root)) = &calls.partial_body_polls
                && polls.contains(&calls.polls)
            {
                assert!(matches!(
                    std::fs::File::open(root).unwrap().try_lock(),
                    Err(std::fs::TryLockError::WouldBlock)
                ));
                // HTTP headers and the first protobuf byte arrive. The missing
                // second byte keeps the unary response open until Scout yields.
                let release_reader =
                    (polls[0] == calls.polls).then(|| root.join("finish-slow-read"));
                let body = futures_util::stream::once(async {
                    Ok::<_, std::io::Error>(Bytes::from_static(&[0, 0, 0, 0, 2, 98]))
                })
                .chain(futures_util::stream::once(async move {
                    if let Some(gate) = release_reader {
                        std::fs::write(gate, []).unwrap();
                    }
                    std::future::pending().await
                }));
                return Response::builder()
                    .header("content-type", "application/grpc")
                    .body(Body::from_stream(body))
                    .unwrap();
            }
            let replace = calls
                .compete_on_poll
                .as_ref()
                .is_some_and(|(poll, _)| *poll == calls.polls);
            if replace {
                let (_, path) = calls.compete_on_poll.take().unwrap();
                // A competing Scout uses the same directory lock. It cannot run another task
                // between the snapshot and the response authorizing a firmware action.
                assert!(matches!(
                    std::fs::File::open(path).unwrap().try_lock(),
                    Err(std::fs::TryLockError::WouldBlock),
                ));
            }
            if calls.failed_poll == Some(calls.polls) {
                Some(tonic::Status::unavailable("injected failed control poll"))
            } else {
                payload = calls
                    .offers
                    .pop_front()
                    .as_ref()
                    .unwrap_or(&calls.action)
                    .encode_to_vec();
                None
            }
        }
        "/forge.Forge/Version" => None,
        "/forge.Forge/ReportScoutFirmwareUpgradeStatus" => {
            calls.reports.push(body);
            if std::mem::take(&mut calls.lose_report_once) {
                Some(tonic::Status::unavailable("injected lost report response"))
            } else {
                None
            }
        }
        other => panic!("unexpected RPC {other}"),
    };
    match status {
        Some(status) => status.into_http::<Body>(),
        None => Response::builder()
            .header("content-type", "application/grpc")
            .header("grpc-status", "0")
            .body(Body::from(
                [&[0][..], &(payload.len() as u32).to_be_bytes(), &payload].concat(),
            ))
            .unwrap(),
    }
}

async fn setup(calls: Arc<Mutex<Calls>>) -> (String, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join("executions");
    let script =
        "#!/bin/sh\nprintf run >> \"$TARGET_VERSION\"\nprintf flashed\nprintf detail >&2\n";
    let digest = hex::encode(Sha256::digest(script.as_bytes()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let downloads = calls.clone();
    let server = Router::new()
        .route(
            "/upgrade.sh",
            get(move || {
                downloads.lock().unwrap().downloads += 1;
                async move { script }
            }),
        )
        .fallback(grpc_stub)
        .with_state(calls.clone());
    tokio::spawn(async move {
        axum::serve(listener, server).await.unwrap();
    });
    let task = rpc::scout_firmware_upgrade::ScoutFirmwareUpgradeTask {
        upgrade_task_id: "firmware-retry-task".into(),
        script: Some(rpc::scout_firmware_upgrade::FileArtifact {
            url: format!("{base}/upgrade.sh"),
            sha256: digest,
        }),
        target_version: marker.to_str().unwrap().into(),
        execution_timeout_seconds: 5,
        ..Default::default()
    };
    calls.lock().unwrap().action.action =
        Some(fac::Action::FirmwareUpgrade(fac::FirmwareUpgrade {
            task: Some(task),
        }));
    (base, directory)
}

fn options(base: &str) -> Options {
    Options::parse_from([
        "forge-scout",
        "--discovery-retries-max=1",
        "--discovery-retry-secs=0",
        &format!("--api={base}"),
        concat!(
            "--root-ca=",
            env!("CARGO_MANIFEST_DIR"),
            "/../../dev/certs/localhost/ca.crt"
        ),
        concat!(
            "--client-cert=",
            env!("CARGO_MANIFEST_DIR"),
            "/../../dev/certs/localhost/client.crt"
        ),
        concat!(
            "--client-key=",
            env!("CARGO_MANIFEST_DIR"),
            "/../../dev/certs/localhost/client.key"
        ),
    ])
}

fn check_status(result: Result<(), CarbideClientError>, code: tonic::Code) {
    match result {
        Err(CarbideClientError::TonicStatusError(status)) => assert_eq!(status.code(), code),
        other => panic!("expected {code:?}, got {other:?}"),
    }
}

/// A separate Scout process polls Core and handles the confirmed action.
async fn poll_firmware_task() {
    let mut config = options(&std::env::var("SCOUT_TEST_API").unwrap());
    let machine = TEST_MACHINE.parse().unwrap();
    let mut lookup = FirmwareScriptLookup::default();
    let control = RunControl::default();
    let timings = |poll_interval| ScoutTimings {
        poll_interval,
        ..Default::default()
    };
    let mut wait = POLL_INTERVAL;
    match std::env::var("SCOUT_TEST_CASE").unwrap().as_str() {
        // Explicit standalone commands only use the initial contact with Core.
        "standalone" => {
            config.mode = Mode::Standalone;
            for (command, uses_script) in [("reset", false), ("auto-detect", true)] {
                config.subcmd = Options::parse_from(["forge-scout", command]).subcmd;
                let (response, poll) = lookup
                    .poll(&config, &machine, ScoutTimings::default(), None, &control)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(
                    response.action,
                    Some(fac::Action::FirmwareUpgrade(_))
                ));
                assert_eq!(poll.is_some(), uses_script, "{command}");
            }
            return;
        }
        // Complete the slow read after Core starts an incomplete preliminary response.
        // The subsequent confirmation also stalls and must release the directory lock.
        "partial-control-body" => {
            let wait = Duration::from_millis(500);
            let root = PathBuf::from(std::env::var_os("MLX_FIRMWARE_STATE_DIRECTORY").unwrap());
            let gate = root.join("finish-slow-read");
            let (ready, pending) = tokio::sync::oneshot::channel();
            let locked = begin_firmware_script_poll();
            lookup.pending = Some(pending);
            let finish_read = async {
                while !gate.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert!(ready.send(locked).is_ok());
            };
            let (action, _) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    lookup.poll(&config, &machine, timings(wait), None, &control),
                    finish_read
                )
            })
            .await
            .expect("the stalled unary responses must yield the pass");
            assert!(action.unwrap().is_none());
            std::fs::File::open(root)
                .unwrap()
                .try_lock()
                .expect("another Scout must be able to take the receipt lock");
            // AutoDetect also yields when the confirming response is Retry. Its
            // next ordinary poll receives a fresh offer and confirms it separately.
            config.mode = Mode::Standalone;
            config.subcmd = Options::parse_from(["forge-scout", "auto-detect"]).subcmd;
            let started = tokio::time::Instant::now();
            let action = tokio::time::timeout(
                Duration::from_secs(5),
                lookup.poll(&config, &machine, timings(wait), None, &control),
            )
            .await
            .expect("a Core Retry on confirmation must yield the pass")
            .unwrap();
            assert!(action.is_none());
            assert!(started.elapsed() >= wait);
        }
        // The first preliminary request fails while the original receipt read is
        // pending. Its error must reach the replacement task without the prior signed URL.
        "pending-retry" => {
            let gate = PathBuf::from(std::env::var_os("SCOUT_TEST_READ_GATE").unwrap());
            lookup.pending = Some(
                FirmwareScriptLookup::start(move || {
                    while !gate.exists() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let result = begin_firmware_script_poll();
                    // A replacement read would succeed. Only the retained reader can
                    // report this failure to the subsequently confirmed Core action.
                    let root =
                        PathBuf::from(std::env::var_os("MLX_FIRMWARE_STATE_DIRECTORY").unwrap());
                    std::fs::remove_file(root.join("scout-script-result.json")).unwrap();
                    result
                })
                .await
                .unwrap(),
            );
        }
        // An error confirming an offer must yield the pass without re-entering
        // discovery retries, even when their configured backoff is several minutes.
        "lost" => {
            wait = Duration::from_millis(500);
            config.discovery_retry_secs = 300;
        }
        // AutoDetect must honor the no-op returned while a ready receipt is locked.
        "replaced-by-noop" => {
            config.mode = Mode::Standalone;
            config.subcmd = Options::parse_from(["forge-scout", "auto-detect"]).subcmd;
        }
        // A worker inside a real blocking read must let the outer service pass return on
        // a continued offer. A later AutoDetect no-op must let the whole process exit.
        "stalled-lookup" => {
            let (started, running) = tokio::sync::oneshot::channel();
            lookup.pending = Some(
                FirmwareScriptLookup::start(move || {
                    // Keep both ends on this worker: the kernel read stays blocked even when
                    // the standalone runtime begins shutting down and the receiver is dropped.
                    let (mut read, _write) = std::os::unix::net::UnixStream::pair().unwrap();
                    started.send(()).unwrap();
                    read.read_exact(&mut [0; 1]).unwrap();
                    unreachable!("the test sends no byte")
                })
                .await
                .unwrap(),
            );
            running.await.unwrap();
            let wait = Duration::from_millis(500);
            let mut discovery = discovery::DiscoveryAction::default();
            discovery
                .run(
                    std::future::ready(Ok(())),
                    std::future::ready(Err::<(), _>(CarbideClientError::AttestQuoteAborted(
                        tonic::Status::aborted("fresh quote required"),
                    ))),
                    async { panic!("an aborted quote cannot complete Discovery") },
                )
                .await
                .unwrap_err();
            assert!(discovery.awaiting_quote());
            for _ in 0..2 {
                assert!(
                    lookup
                        .poll(
                            &config,
                            &machine,
                            timings(wait),
                            Some(&mut discovery),
                            &control
                        )
                        .await
                        .unwrap()
                        .is_none()
                );
                assert_eq!(SCRIPT_RECEIPT_LOOKUP.available_permits(), 0);
                assert!(
                    !discovery.awaiting_quote(),
                    "the firmware offer withdrew Discovery"
                );
            }
            config.mode = Mode::Standalone;
            config.subcmd = Options::parse_from(["forge-scout", "auto-detect"]).subcmd;
            let (response, receipt) = lookup
                .poll(&config, &machine, timings(wait), None, &control)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(response.action, Some(fac::Action::Noop(_))));
            assert!(receipt.is_none());
            return;
        }
        _ => {}
    }
    if std::env::var("SCOUT_TEST_CASE").as_deref() == Ok("invalid-staging") {
        nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o477));
    }
    let (response, mut script_poll) = loop {
        // An interrupted confirmation relinquishes the receipt before the next
        // request. A later pass must reacquire it to execute the confirmed task.
        let started = tokio::time::Instant::now();
        if let Some(action) = lookup
            .poll(&config, &machine, timings(wait), None, &control)
            .await
            .unwrap()
        {
            break action;
        }
        assert!(
            started.elapsed() >= wait,
            "a deferred poll must observe the service cadence"
        );
    };
    let scenario = std::env::var("SCOUT_TEST_CASE").unwrap();
    let paused = match scenario.as_str() {
        // Before staging, cleanup can finish when the write returns.
        "preparing-write-timeout" => Some(1),
        // A late dispatch marker makes the outcome unknown on reopen even though
        // this invocation returned before it could run a script.
        "dispatch-write-timeout" => Some(2),
        // After the tool returns, the late checkpoint may still publish its result.
        "terminal-write-timeout" => Some(3),
        _ => None,
    }
    .map(|number| {
        script_poll
            .as_mut()
            .unwrap()
            .as_mut()
            .unwrap()
            .1
            .pause_write(number)
    });
    let action = response.action.expect("Core supplies an action");
    let (result, logs) = carbide_instrument::testing::capture_logs_async(handle_action(
        action,
        &machine,
        uuid::Uuid::nil(),
        ActionContext {
            config: &config,
            platform: &LinuxScout,
            instrumentation: &Instrumentation::noop(),
        },
        script_poll,
        None,
        &mut false,
    ))
    .await;
    assert!(!format!("{logs:?}").contains("staging-path-signature"));
    if let Some(release) = paused {
        assert!(
            matches!(result, Err(CarbideClientError::StdIo(error)) if error.kind() == std::io::ErrorKind::TimedOut)
        );
        // The same service can poll Core again before the late writer releases the flock.
        let (next, receipt) = lookup
            .poll(&config, &machine, timings(wait), None, &control)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(next.action, Some(fac::Action::Noop(_))));
        assert!(receipt.is_none());
        let root = PathBuf::from(std::env::var_os("MLX_FIRMWARE_STATE_DIRECTORY").unwrap());
        let marker = root.join("mutation.json");
        let retained = scenario != "preparing-write-timeout";
        let staged = || {
            std::fs::read_dir(std::env::temp_dir())
                .unwrap()
                .next()
                .is_some()
        };
        if !retained {
            // The pending preparation write cannot dispatch. It releases staging
            // and the hardware claim even while the receipt filesystem is busy.
            tokio::time::timeout(Duration::from_secs(5), async {
                while marker.exists() || staged() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        assert_eq!(marker.exists(), retained);
        assert_eq!(staged(), retained);
        release.send(()).unwrap();
        let directory = std::fs::File::open(&root).unwrap();
        directory.lock().expect("late checkpoint finished");
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("scout-script-result.json")).unwrap())
                .unwrap();
        let result = &saved["attempt"]["result"];
        if scenario == "dispatch-write-timeout" {
            assert!(result.is_null());
            assert!(marker.exists() && staged());
        } else {
            assert_eq!(result["success"], retained);
        }
        if scenario == "terminal-write-timeout" {
            assert!(marker.exists() && staged());
            assert!(
                saved["attempt"]["result"]["error"]
                    .as_str()
                    .unwrap()
                    .contains("cleanup unconfirmed")
            );
            let messages: Vec<_> = logs
                .iter()
                .filter_map(|event| match event {
                    log if log.field("stdout") == Some("flashed") => Some("stdout"),
                    log if log.field("stderr") == Some("detail") => Some("stderr"),
                    log if log.message.contains("result checkpoint failed") => {
                        Some("checkpoint timeout")
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(messages, ["stdout", "stderr", "checkpoint timeout"]);
        }
        return;
    }
    match scenario.as_str() {
        "pending-retry" => {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("read Scout firmware script results"));
            assert!(error.contains("MLX_FIRMWARE_STATE_DIRECTORY"));
            assert!(!error.contains("earlier-task-signature"));
        }
        "invalid-staging" | "lost" => check_status(result, tonic::Code::Unavailable),
        "restart" | "replaced-by-noop" | "partial-control-body" => result.unwrap(),
        "unsafe-root" => assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("open private firmware state directory")
        ),
        "invalid-config" => assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("repair configuration")
        ),
        "replay-rejection" | "stale" => assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("staging path must be valid UTF-8")
        ),
        other => panic!("unknown scenario {other}"),
    }
}

/// Separate processes share only Core's response and the firmware state directory.
#[tokio::test]
async fn firmware_action_recovers_lost_report() {
    use std::os::unix::ffi::OsStrExt;

    if std::env::var_os("SCOUT_TEST_API").is_some() {
        poll_firmware_task().await;
        return;
    }

    let calls = Arc::new(Mutex::new(Calls::default()));
    let (base, directory) = setup(calls.clone()).await;
    let initial_offer = calls.lock().unwrap().action.clone();
    let test_path = concat!(module_path!(), "::firmware_action_recovers_lost_report");
    let (_, test_name) = test_path.split_once("::").unwrap();
    let executable = std::env::current_exe().unwrap();
    let deps = executable.parent().unwrap();
    let bin = tempfile::tempdir_in(deps).unwrap();
    let state = match std::env::var_os("LIBMLX_TEST_STATE_DIRECTORY") {
        Some(parent) => tempfile::tempdir_in(parent),
        None => tempfile::tempdir(),
    }
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let child = bin.path().join("scout-test");
    std::fs::hard_link(&executable, &child).unwrap();
    let helper = deps
        .ancestors()
        .nth(4)
        .unwrap()
        .join("mlx-firmware-supervisor");
    std::fs::hard_link(helper, bin.path().join("mlx-firmware-supervisor"))
        .expect("run cargo make build-nic-firmware-test-helper before Scout tests");
    let invalid_tmp = directory
        .path()
        .join(std::ffi::OsStr::from_bytes(b"invalid-\xff"));
    std::fs::create_dir(&invalid_tmp).unwrap();

    for scenario in [
        "invalid-config",
        "unsafe-root",
        "invalid-staging",
        "replay-rejection",
        "stale",
        "lost",
        "restart",
        "standalone",
        "replaced-by-noop",
        "stalled-lookup",
        "partial-control-body",
        "pending-retry",
        "preparing-write-timeout",
        "dispatch-write-timeout",
        "terminal-write-timeout",
    ] {
        let polls_before = calls.lock().unwrap().polls;
        let mut command = tokio::process::Command::new(&child);
        command
            .args(["--exact", test_name])
            .kill_on_drop(true)
            .env("SCOUT_TEST_API", &base)
            .env("SCOUT_TEST_CASE", scenario)
            .env("DISABLE_TLS_ENFORCEMENT", "1")
            .env(
                "MLX_FIRMWARE_STATE_DIRECTORY",
                state.path().join("firmware"),
            )
            .env("MLX_FIRMWARE_SUPERVISOR_LAUNCH", "standalone");
        match scenario {
            // Invalid supervisor config leaves Core's task pending with no report.
            "invalid-config" => {
                command.env("MLX_FIRMWARE_SUPERVISOR_LAUNCH", "invalid");
            }
            // Unsafe state could contain evidence of an earlier run; leave the task pending.
            "unsafe-root" => {
                let root = state.path().join("unsafe");
                std::fs::create_dir(&root).unwrap();
                std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
                command.env("MLX_FIRMWARE_STATE_DIRECTORY", root);
            }
            // Lose the first terminal status reply even when staging rejected the task.
            "invalid-staging" => {
                let root = state.path().join("firmware");
                std::fs::create_dir(&root).unwrap();
                std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
                command.env("TMPDIR", &invalid_tmp);
                calls.lock().unwrap().lose_report_once = true;
            }
            // The first offer is for a new task. Only a task confirmed while the
            // receipt is locked may run, including when a control reply is lost.
            "stale" | "lost" => {
                let mut calls = calls.lock().unwrap();
                let mut next = calls.action.clone();
                let Some(fac::Action::FirmwareUpgrade(action)) = &mut next.action else {
                    unreachable!()
                };
                action.task.as_mut().unwrap().upgrade_task_id = "next-firmware-task".into();
                if scenario == "stale" {
                    // The confirming reply still wants the previously saved rejection.
                    calls.offers.push_back(next);
                } else {
                    let script = action.task.as_mut().unwrap().script.as_mut().unwrap();
                    script.url = format!(
                        "{}?token=staging-path-signature",
                        script.url.replacen("http://", "http:", 1)
                    );
                    // A real staged path can include the signed task URL. The
                    // download, dispatch and status diagnostics must keep it private.
                    let tmp = directory.path().join(&script.url);
                    std::fs::create_dir_all(&tmp).unwrap();
                    command.env("TMPDIR", tmp);
                    calls.action = next;
                }
                calls.compete_on_poll = Some((calls.polls + 2, state.path().join("firmware")));
                calls.failed_poll = (scenario == "lost").then_some(calls.polls + 2);
                calls.lose_report_once = scenario == "lost";
            }
            // Core can withdraw a ready or still-reading script before dispatch.
            "replaced-by-noop" | "stalled-lookup" => {
                let mut calls = calls.lock().unwrap();
                let offered = rpc_forge::ForgeAgentControlResponse {
                    action: Some(fac::Action::FirmwareUpgrade(fac::FirmwareUpgrade {
                        task: None,
                    })),
                    ..Default::default()
                };
                calls.offers.push_back(offered.clone());
                if scenario == "stalled-lookup" {
                    calls.offers.push_back(offered);
                } else {
                    calls.compete_on_poll = Some((calls.polls + 2, state.path().join("firmware")));
                }
                calls.action.action = Some(fac::Action::Noop(Default::default()));
            }
            // Let a real later control request withdraw the firmware offer while the
            // checkpoint still holds the lock. Separate roots isolate each failure boundary.
            "preparing-write-timeout" | "dispatch-write-timeout" | "terminal-write-timeout" => {
                let root = state.path().join(scenario);
                let staging = directory.path().join(scenario);
                std::fs::create_dir(&staging).unwrap();
                command
                    .env("MLX_FIRMWARE_STATE_DIRECTORY", &root)
                    .env("TMPDIR", staging);
                let mut calls = calls.lock().unwrap();
                calls.offers.push_back(initial_offer.clone());
                calls.offers.push_back(initial_offer.clone());
                calls.action.action = Some(fac::Action::Noop(Default::default()));
                calls.compete_on_poll = Some((calls.polls + 3, root));
            }
            // Gate the original receipt read until Core retries the preliminary offer.
            // The next confirmed task has a different URL and cannot redact the old one.
            "pending-retry" => {
                use std::os::unix::fs::DirBuilderExt;

                let signed = format!(
                    "{}/upgrade.sh?token=earlier-task-signature",
                    base.replacen("http://", "http:", 1)
                );
                let root = state.path().join(&signed);
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&root)
                    .unwrap();
                let path = root.join("scout-script-result.json");
                std::fs::write(&path, b"{").unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
                let gate = state.path().join("finish-slow-read");
                command
                    .env("MLX_FIRMWARE_STATE_DIRECTORY", &root)
                    .env("SCOUT_TEST_READ_GATE", &gate);
                let mut calls = calls.lock().unwrap();
                calls.retry_slow_lookup = Some((calls.polls + 1, gate));
                let mut old = initial_offer.clone();
                let Some(fac::Action::FirmwareUpgrade(action)) = old.action.as_mut() else {
                    unreachable!()
                };
                action.task.as_mut().unwrap().script.as_mut().unwrap().url = signed;
                calls.offers.push_back(old);
            }
            // Stall the preliminary offer while its reader finishes and the next
            // confirmation while locked. Only a subsequent complete poll can run.
            "partial-control-body" => {
                let mut calls = calls.lock().unwrap();
                calls.action = initial_offer.clone();
                let Some(fac::Action::FirmwareUpgrade(action)) = &mut calls.action.action else {
                    unreachable!()
                };
                action.task.as_mut().unwrap().upgrade_task_id = "after-incomplete-replies".into();
                let root = state.path().join("firmware");
                calls.partial_body_polls = Some(([calls.polls + 1, calls.polls + 2], root.clone()));
                let offered = calls.action.clone();
                calls
                    .offers
                    .extend([offered, ForgeAgentControlResponse::retry()]);
                calls.compete_on_poll = Some((calls.polls + 6, root));
            }
            // A fresh process receives precisely the same task on the next real poll.
            "restart" | "replay-rejection" | "standalone" => {}
            other => panic!("unknown scenario {other}"),
        }
        let stdout = tempfile::NamedTempFile::new_in(bin.path()).unwrap();
        let stderr = tempfile::NamedTempFile::new_in(bin.path()).unwrap();
        let mut process = command
            .stdout(stdout.reopen().unwrap())
            .stderr(stderr.reopen().unwrap())
            .spawn()
            .unwrap();
        let waited = tokio::time::timeout(Duration::from_secs(30), process.wait()).await;
        if waited.is_err() {
            process
                .kill()
                .await
                .expect("terminate and reap timed-out Scout");
        }
        if scenario == "invalid-staging" {
            // The restrictive child umask can leave unreadable test staging directories.
            for entry in std::fs::read_dir(&invalid_tmp).unwrap() {
                let path = entry.unwrap().path();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
                std::fs::set_permissions(
                    path.join("downloads"),
                    std::fs::Permissions::from_mode(0o700),
                )
                .ok();
            }
        }
        let status = waited.expect("Scout subprocess timed out").unwrap();
        let stdout = std::fs::read_to_string(stdout.path()).unwrap();
        let stderr = std::fs::read_to_string(stderr.path()).unwrap();
        assert!(status.success(), "{scenario}: {stdout} {stderr}");
        assert!(stdout.contains("1 passed"));
        let calls = calls.lock().unwrap();
        let counts = (calls.downloads, calls.reports.len());
        let polls = calls.polls - polls_before;
        match scenario {
            "invalid-config" | "unsafe-root" => assert_eq!(counts, (0, 0)),
            "invalid-staging" => {
                assert_eq!(counts, (0, 1));
                let report =
                    rpc_forge::ScoutFirmwareUpgradeStatusRequest::decode(&calls.reports[0][5..])
                        .unwrap();
                assert_eq!(report.machine_id, Some(TEST_MACHINE.parse().unwrap()));
                assert_eq!(report.upgrade_task_id, "firmware-retry-task");
                assert_eq!(report.exit_code, -1);
                assert!(
                    !report.success && report.error.contains("staging path must be valid UTF-8")
                );
            }
            "replay-rejection" => {
                // The replacement process has a valid staging directory; a fresh attempt would succeed.
                assert_eq!(counts, (0, 2));
                assert_eq!(calls.reports[0], calls.reports[1]);
            }
            "stale" => {
                assert_eq!(counts, (0, 3));
                assert_eq!(calls.reports[0], calls.reports[2]);
                assert!(!directory.path().join("executions").exists());
            }
            "lost" => {
                assert_eq!(
                    polls, 4,
                    "one failed confirmation, then a fresh offer and confirmation"
                );
                assert_eq!(counts, (1, 4));
                let report =
                    rpc_forge::ScoutFirmwareUpgradeStatusRequest::decode(&calls.reports[3][5..])
                        .unwrap();
                assert_eq!(
                    (report.stdout.as_str(), report.stderr.as_str()),
                    ("flashed", "detail")
                );
                assert_eq!(
                    std::fs::read(directory.path().join("executions")).unwrap(),
                    b"run"
                );
            }
            "restart" => {
                assert_eq!(counts, (1, 5));
                assert_eq!(polls, 2);
                assert_eq!(calls.reports[3], calls.reports[4]);
                let report =
                    rpc_forge::ScoutFirmwareUpgradeStatusRequest::decode(&calls.reports[4][5..])
                        .unwrap();
                assert!(report.success);
                assert_eq!(report.machine_id, Some(TEST_MACHINE.parse().unwrap()));
                assert_eq!(report.exit_code, 0);
                assert_eq!(report.upgrade_task_id, "next-firmware-task");
                assert_eq!(
                    std::fs::read(directory.path().join("executions")).unwrap(),
                    b"run"
                );
            }
            "standalone" => {
                assert_eq!(counts, (1, 5));
                assert_eq!(polls, 3);
            }
            "replaced-by-noop" | "stalled-lookup" => {
                assert_eq!(counts, (1, 5));
                assert_eq!(polls, if scenario == "stalled-lookup" { 3 } else { 2 });
                assert_eq!(
                    std::fs::read(directory.path().join("executions")).unwrap(),
                    b"run"
                );
            }
            "pending-retry" => {
                assert_eq!(counts, (2, 6));
                let (first, _) = calls.retry_slow_lookup.as_ref().unwrap();
                assert_eq!(
                    calls.polls,
                    first + 2,
                    "the retained read must be freshly confirmed"
                );
            }
            "preparing-write-timeout" | "dispatch-write-timeout" | "terminal-write-timeout" => {
                let ran = scenario == "terminal-write-timeout";
                let downloads = if ran {
                    4
                } else if scenario == "dispatch-write-timeout" {
                    3
                } else {
                    2
                };
                assert_eq!(counts, (downloads, 6), "no premature status");
                assert!(
                    calls.compete_on_poll.is_none(),
                    "Core saw the next poll while locked"
                );
                let runs = std::fs::read(directory.path().join("executions")).unwrap();
                assert_eq!(runs, b"run".repeat(if ran { 3 } else { 2 }));
            }
            "partial-control-body" => {
                assert_eq!(
                    polls, 6,
                    "each confirmation requires its own preceding offer"
                );
                assert_eq!(counts, (2, 6));
                assert!(
                    calls.compete_on_poll.is_none(),
                    "a fresh confirmation must hold the lock"
                );
                let report =
                    rpc_forge::ScoutFirmwareUpgradeStatusRequest::decode(&calls.reports[5][5..])
                        .unwrap();
                assert_eq!(report.upgrade_task_id, "after-incomplete-replies");
                assert!(report.success);
                assert_eq!(
                    std::fs::read(directory.path().join("executions")).unwrap(),
                    b"runrun"
                );
            }
            other => panic!("unknown scenario {other}"),
        }
    }
}
