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

use serde_json::json;

use super::tasks::TASK_HISTORY_CAPACITY;
use super::*;

fn make_state(entries: &[(&str, &str)], pending: &[(&str, &str)]) -> Arc<UpdateServiceState> {
    make_state_with_delay(entries, pending, Duration::ZERO)
}

fn make_state_with_delay(
    entries: &[(&str, &str)],
    pending: &[(&str, &str)],
    delay: Duration,
) -> Arc<UpdateServiceState> {
    let firmware = FirmwareState::new(
        entries
            .iter()
            .map(|&(id, version)| (id.to_owned(), Some(version.to_owned())))
            .collect(),
        pending
            .iter()
            .map(|&(id, version)| (id.to_owned(), version.to_owned()))
            .collect(),
        Default::default(),
    );
    Arc::new(UpdateServiceState::new(
        firmware,
        UpdateModeConfig::Generic,
        delay,
        Duration::ZERO,
    ))
}

fn pending_pairs(state: &UpdateServiceState) -> Vec<(String, String)> {
    state.firmware.read().unwrap().pending_pairs()
}

fn dpu_os_state(delay: Duration) -> Arc<UpdateServiceState> {
    Arc::new(UpdateServiceState::new(
        FirmwareState::new(Default::default(), Default::default(), Default::default()),
        UpdateModeConfig::BlueField {
            bfb_install_target: "DPU_OS",
        },
        delay,
        Duration::ZERO,
    ))
}

#[test]
fn retarget_stages_clears_and_scopes_pending_targets() {
    let state = make_state(
        &[("BMC_Firmware", "24.09"), ("UEFI", "1.0")],
        &[("BMC_Firmware", "24.09"), ("UEFI", "1.1")],
    );
    // Drift vs active: stages the new target; other components untouched.
    state.retarget_pending_upgrade("BMC_Firmware", Some("24.10"));
    assert_eq!(
        pending_pairs(&state),
        vec![
            ("BMC_Firmware".to_string(), "24.10".to_string()),
            ("UEFI".to_string(), "1.1".to_string()),
        ]
    );
    // Active inventory is never touched by a retarget.
    let active = state.firmware_version("BMC_Firmware").unwrap();
    assert_eq!(active, "24.09");
    // Already at target: the pending entry clears (no re-queue).
    state.retarget_pending_upgrade("BMC_Firmware", Some("24.09"));
    // None withdraws a target.
    state.retarget_pending_upgrade("UEFI", None);
    assert!(pending_pairs(&state).is_empty());
}

/// A staged upload for the old target still applies when the target moves
/// forward; only withdrawing the target drops it.
#[tokio::test(start_paused = true)]
async fn retarget_drops_staged_uploads_only_when_the_target_is_withdrawn() {
    let state = make_state(&[("BMC_Firmware", "24.09")], &[("BMC_Firmware", "24.10")]);
    state.record_upload("BMC_Firmware", "24.10".to_string());
    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    state.retarget_pending_upgrade("BMC_Firmware", Some("24.11"));
    state.apply_staged_firmware();
    let active = state.firmware_version("BMC_Firmware").unwrap();
    assert_eq!(active, "24.10", "staged upload still applies");
    // 24.11 remains pending because the freshly-applied 24.10 != 24.11.
    assert_eq!(
        pending_pairs(&state),
        vec![("BMC_Firmware".to_string(), "24.11".to_string())]
    );
    // Rolling back to the active version withdraws the pending entry and the staged upload.
    state.record_upload("BMC_Firmware", "24.11".to_string());
    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    state.retarget_pending_upgrade("BMC_Firmware", Some("24.10"));
    state.apply_staged_firmware();
    let active = state.firmware_version("BMC_Firmware").unwrap();
    assert_eq!(active, "24.10", "withdrawn upload does not apply");
    assert!(pending_pairs(&state).is_empty());
    // Withdrawn while the upload task is still Running: completion stages nothing.
    state.retarget_pending_upgrade("BMC_Firmware", Some("24.11"));
    state.record_upload("BMC_Firmware", "24.11".to_string());
    state.retarget_pending_upgrade("BMC_Firmware", Some("24.10"));
    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    state.apply_staged_firmware();
    let active = state.firmware_version("BMC_Firmware").unwrap();
    assert_eq!(active, "24.10", "in-flight withdrawn upload does not apply");
    assert!(pending_pairs(&state).is_empty());
}

#[test]
fn task_state_observations_keep_the_redfish_wire_names() {
    for (state, wire) in [
        (BmcTaskState::Running, "Running"),
        (BmcTaskState::Completed, "Completed"),
        (BmcTaskState::Exception, "Exception"),
    ] {
        assert_eq!(state.to_string(), wire);
        assert_eq!(wire.parse::<BmcTaskState>().unwrap(), state);
        assert_eq!(serde_json::to_value(state).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<BmcTaskState>(json!(wire)).unwrap(),
            state
        );
    }
    for invalid in ["", "running", "Starting", " Running"] {
        assert!(invalid.parse::<BmcTaskState>().is_err(), "{invalid:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn task_starts_running_then_completes() {
    let state = make_state(&[("HostBMC_0", "24.09.17")], &[("HostBMC_0", "24.10.00")]);
    let running = state.record_upload("HostBMC_0", "24.10.00".into());
    assert_eq!(running.state, TaskState::Running);
    let task_id = &running.id;
    assert_eq!(state.task_states()[task_id], BmcTaskState::Running);

    // Yield to the runtime so the spawned task can run (delay=ZERO, no advance needed).
    tokio::task::yield_now().await;

    assert_eq!(
        state.find_task(task_id).unwrap().state,
        TaskState::Completed
    );
    assert_eq!(state.task_states()[task_id], BmcTaskState::Completed);
}

#[tokio::test(start_paused = true)]
async fn firmware_staged_only_after_task_completes() {
    let state = make_state(&[("HostBMC_0", "24.09.17")], &[("HostBMC_0", "24.10.00")]);
    state.record_upload("HostBMC_0", "24.10.00".into());

    // Still old immediately — task is Running.
    assert_eq!(state.firmware_version("HostBMC_0").unwrap(), "24.09.17");
    state.apply_staged_firmware();
    assert_eq!(
        state.firmware_version("HostBMC_0").unwrap(),
        "24.09.17",
        "must not change until task Completed"
    );

    tokio::task::yield_now().await;

    state.apply_staged_firmware();
    assert_eq!(state.firmware_version("HostBMC_0").unwrap(), "24.10.00");
}

/// `task_completion_delay` is the whole time the task reports `Running`:
/// still Running just before it, Completed right after, with no jitter
/// when jitter is zero (the router caps jitter at the delay, so a zero
/// delay from `firmware_upgrade = "0s"` completes immediately).
#[tokio::test(start_paused = true)]
async fn task_completes_after_the_configured_delay() {
    let state = make_state_with_delay(
        &[("HostBMC_0", "24.09.17")],
        &[("HostBMC_0", "24.10.00")],
        Duration::from_secs(600),
    );
    let task_id = state.record_upload("HostBMC_0", "24.10.00".into()).id;
    let task_state =
        |s: &UpdateServiceState| s.find_task(&task_id).unwrap().state.observed().as_str();
    // Let the spawned completion task run up to its sleep, so the sleep is
    // registered at t=0 before the clock is advanced.
    tokio::task::yield_now().await;
    assert_eq!(task_state(&state), "Running", "right after the upload");

    tokio::time::advance(Duration::from_secs(599)).await;
    tokio::task::yield_now().await;
    assert_eq!(task_state(&state), "Running", "one second before the delay");

    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;
    assert_eq!(task_state(&state), "Completed", "once the delay has passed");
}

#[tokio::test]
async fn apply_staged_noop_without_completed_tasks() {
    let state = make_state(&[("HostBMC_0", "24.09.17")], &[("HostBMC_0", "24.10.00")]);
    state.apply_staged_firmware();
    assert_eq!(state.firmware_version("HostBMC_0").unwrap(), "24.09.17");
}

/// PowerOn fires while the upload task is still Running (task not yet Completed).
/// The version must not be applied; it must be applied on the *next* PowerOn
/// after the task completes.
#[tokio::test(start_paused = true)]
async fn power_on_while_task_running_does_not_apply_version() {
    let state = make_state(&[("HostBMC_0", "24.09.17")], &[("HostBMC_0", "24.10.00")]);
    state.record_upload("HostBMC_0", "24.10.00".into());

    // PowerOn fires before the background task runs.
    state.apply_staged_firmware();
    assert_eq!(
        state.firmware_version("HostBMC_0").unwrap(),
        "24.09.17",
        "must not apply while task is Running"
    );

    tokio::task::yield_now().await;

    state.apply_staged_firmware();
    assert_eq!(state.firmware_version("HostBMC_0").unwrap(), "24.10.00");
}

/// A second upload for the same component while the first task is still Running
/// must overwrite the staged version (last-upload-wins).
#[tokio::test(start_paused = true)]
async fn double_upload_last_wins() {
    // Completion only stages while the component is still pending.
    let state = make_state(&[("HostBMC_0", "24.09.17")], &[("HostBMC_0", "24.11.00")]);
    state.record_upload("HostBMC_0", "24.10.00".into());
    state.record_upload("HostBMC_0", "24.11.00".into());

    tokio::task::yield_now().await;

    state.apply_staged_firmware();
    assert_eq!(
        state.firmware_version("HostBMC_0").unwrap(),
        "24.11.00",
        "last upload version must win"
    );
}

/// Applied tasks leave the live map but stay readable from the history,
/// which keeps only the newest `TASK_HISTORY_CAPACITY` tasks.
#[tokio::test(start_paused = true)]
async fn applied_tasks_move_to_a_bounded_history() {
    let state = make_state(&[("HostBMC_0", "24.09.17")], &[]);
    let first = state.record_upload("HostBMC_0", "24.10.00".into()).id;
    tokio::task::yield_now().await;

    assert_eq!(state.tasks.read().unwrap().live.len(), 1);
    state.apply_staged_firmware();
    assert_eq!(
        state.tasks.read().unwrap().live.len(),
        0,
        "applied task leaves the live map"
    );
    let task = state
        .find_task(&first)
        .expect("applied task stays readable");
    assert_eq!(task.state, TaskState::Completed);
    assert_eq!(task.id, first);
    assert_eq!(state.task_states()[&first], BmcTaskState::Completed);

    for _ in 0..TASK_HISTORY_CAPACITY {
        state.record_upload("HostBMC_0", "24.10.00".into());
        tokio::task::yield_now().await;
        state.apply_staged_firmware();
    }
    assert_eq!(
        state.tasks.read().unwrap().iter().count(),
        TASK_HISTORY_CAPACITY
    );
    assert!(
        state.find_task(&first).is_none(),
        "oldest record is evicted"
    );
    assert!(!state.task_states().contains_key(&first));
    assert_eq!(state.task_states().len(), TASK_HISTORY_CAPACITY);
}

/// Task IDs carry a per-instance epoch, so an ID issued before a restart
/// does not name a task of the new instance.
#[test]
fn task_ids_do_not_alias_across_instances() {
    let before = make_state(&[], &[]);
    let after = make_state(&[], &[]);
    let id_before = before.tasks.write().unwrap().allocate_id();
    let id_after = after.tasks.write().unwrap().allocate_id();
    assert_ne!(id_before, id_after);
    assert!(id_before.ends_with("-1") && id_after.ends_with("-1"));
}

#[test]
fn queue_operations() {
    // peek_pending returns the first entry without consuming it.
    let state = make_state(
        &[("HostBMC_0", "24.09.17"), ("HostBIOS_0", "01.05.03")],
        &[("HostBMC_0", "24.10.00"), ("HostBIOS_0", "01.06.00")],
    );

    // Multiple peeks all return the same first entry (non-destructive).
    assert_eq!(
        state.peek_pending(),
        Some(("HostBMC_0".to_string(), "24.10.00".to_string())),
        "first peek"
    );
    assert_eq!(
        state.peek_pending(),
        Some(("HostBMC_0".to_string(), "24.10.00".to_string())),
        "second peek must return same entry (non-destructive)"
    );

    assert_eq!(
        state.explicit_target_version("HostBMC_0").as_deref(),
        Some("24.10.00")
    );
    assert_eq!(
        state.explicit_target_version("HostBIOS_0").as_deref(),
        Some("01.06.00")
    );

    // After peeking, entry is still present.
    assert_eq!(
        state.peek_pending(),
        Some(("HostBMC_0".to_string(), "24.10.00".to_string())),
        "looking up explicit targets still leaves the first pending entry"
    );
}

/// After apply_staged_firmware removes an entry, peek returns the next one.
#[tokio::test(start_paused = true)]
async fn pending_entry_removed_after_apply() {
    let state = make_state(
        &[("HostBMC_0", "24.09.17"), ("HostBIOS_0", "01.05.03")],
        &[("HostBMC_0", "24.10.00"), ("HostBIOS_0", "01.06.00")],
    );

    // Upload BMC, complete it, then apply.
    state.record_upload("HostBMC_0", "24.10.00".into());
    tokio::task::yield_now().await;
    state.apply_staged_firmware();

    // BMC upgraded and removed from pending; BIOS is now first.
    assert_eq!(state.firmware_version("HostBMC_0").unwrap(), "24.10.00");
    assert_eq!(
        state.peek_pending(),
        Some(("HostBIOS_0".to_string(), "01.06.00".to_string())),
        "after BMC removed, BIOS becomes first pending entry"
    );
}

/// A retried install replaces the open one: the old task fails and only
/// the new one lands.
#[tokio::test(start_paused = true)]
async fn newer_bfb_install_supersedes_the_open_one() {
    let state = dpu_os_state(Duration::from_secs(600));
    let first = state
        .start_bfb_install::<crate::test_support::TestCallbacks>(
            DpuOsImage::PreIngestion,
            None,
            None,
            || false,
        )
        .unwrap()
        .id;
    let second = state
        .start_bfb_install::<crate::test_support::TestCallbacks>(
            DpuOsImage::Managed,
            None,
            None,
            || false,
        )
        .unwrap()
        .id;
    assert_eq!(state.task_states()[&first], BmcTaskState::Exception);
    assert_eq!(state.task_states()[&second], BmcTaskState::Running);
    // The first install's timer fires first but no longer owns the install.
    assert!(!state.begin_bfb_reboot(&first));
    assert!(state.begin_bfb_reboot(&second));
    state.admit_bfb_restart(&second);
    state.on_dpu_power_on();
    assert_eq!(state.task_states()[&second], BmcTaskState::Completed);
    assert_eq!(
        state.dpu_os_status(),
        Some(DpuOsStatus {
            image: Some(DpuOsImage::Managed),
            generation: 1
        })
    );
}

#[tokio::test]
async fn dpu_snapshots_commit_the_disk_and_task_together() {
    let state = dpu_os_state(Duration::from_secs(600));
    let id = state
        .start_bfb_install::<crate::test_support::TestCallbacks>(
            DpuOsImage::Managed,
            None,
            None,
            || false,
        )
        .unwrap()
        .id;
    assert!(state.begin_bfb_reboot(&id));
    state.admit_bfb_restart(&id);
    let worker = std::thread::spawn({
        let state = state.clone();
        move || state.on_dpu_power_on()
    });
    for _ in 0..100 {
        let saved = state.persisted_dpu_update().unwrap();
        saved.validate().unwrap();
        let disk_and_tasks = serde_json::to_value(&saved).unwrap();
        match disk_and_tasks["tasks"][0]["state"].as_str().unwrap() {
            "Running" => {
                assert_eq!(saved.status().image, None);
                assert!(saved.has_pending_install());
            }
            "Completed" => {
                assert_eq!(
                    saved.status(),
                    DpuOsStatus {
                        image: Some(DpuOsImage::Managed),
                        generation: 1,
                    }
                );
                assert!(!saved.has_pending_install());
            }
            unexpected => panic!("unexpected install state: {unexpected}"),
        }
    }
    worker.join().unwrap();
    assert_eq!(state.task_states()[&id], BmcTaskState::Completed);
}
