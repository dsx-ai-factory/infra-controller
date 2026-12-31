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

//! Portable BlueField disk and update task state.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use super::tasks::{
    BmcTaskState, FirmwareComponent, FirmwareTask, TASK_HISTORY_CAPACITY, TaskState, UpdateTasks,
};
use crate::state::bluefield::bfb::{BfbUpdateState, DpuOs, DpuOsStatus};

/// Disk and task state captured together for a BlueField update.
/// Firmware upload bytes, request headers and callback error text are excluded.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedDpuUpdate {
    epoch: u32,
    next_task_id: u64,
    os: DpuOs,
    tasks: Vec<PersistedDpuTask>,
    /// Active firmware versions by inventory ID. Older snapshots have none.
    #[serde(default)]
    pub(super) firmware: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedDpuTask {
    id: String,
    state: BmcTaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    simple_update_body: Option<String>,
}

impl PersistedDpuUpdate {
    /// The caller holds the tasks lock while the disk and its tasks are copied.
    pub(crate) fn capture(
        tasks: &UpdateTasks,
        bluefield: &BfbUpdateState,
        firmware: BTreeMap<String, String>,
    ) -> Self {
        let os = bluefield.os.lock().unwrap();
        let (epoch, next_task_id) = tasks.allocator_position();
        Self {
            epoch,
            next_task_id,
            os: os.clone(),
            tasks: tasks
                .iter()
                .filter(|task| task.component == FirmwareComponent::DpuOs)
                .map(|task| PersistedDpuTask {
                    id: task.id.clone(),
                    simple_update_body: task.simple_update_body.clone(),
                    state: task.state.observed(),
                })
                .collect(),
            firmware,
        }
    }

    pub(crate) fn has_pending_install(&self) -> bool {
        self.os.install_task_id().is_some()
    }

    /// Restore the validated disk and tasks while the caller holds the tasks lock.
    /// A pending install keeps its task ID and waits for its recovery restart.
    pub(crate) fn restore(
        &self,
        tasks: &mut UpdateTasks,
        bluefield: &BfbUpdateState,
    ) -> Option<String> {
        let mut os = bluefield.os.lock().unwrap();
        *os = self.os.clone();
        let pending = os.prepare_install_recovery();
        let records = self.tasks.iter().map(|saved| FirmwareTask {
            id: saved.id.clone(),
            component_id: bluefield.inventory_id.to_owned(),
            target_version: String::new(),
            component: FirmwareComponent::DpuOs,
            simple_update_body: saved.simple_update_body.clone(),
            state: match saved.state {
                BmcTaskState::Running => TaskState::Running,
                BmcTaskState::Completed => TaskState::Completed,
                BmcTaskState::Exception => {
                    TaskState::Exception("BFB install failed before snapshot.".to_owned())
                }
            },
        });
        tasks.restore(self.epoch, records);
        pending
    }

    pub(crate) fn status(&self) -> DpuOsStatus {
        self.os.status()
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        let mut ids = HashSet::new();
        let terminal_count = self
            .tasks
            .iter()
            .filter(|task| task.state != BmcTaskState::Running)
            .count();
        if self.next_task_id == 0
            || self.tasks.len() > TASK_HISTORY_CAPACITY + 1
            || terminal_count > TASK_HISTORY_CAPACITY
        {
            return Err("invalid DPU task allocator or history size");
        }
        for task in &self.tasks {
            let valid_id = task.id.split_once('-').is_some_and(|(epoch, counter)| {
                u32::from_str_radix(epoch, 16)
                    .ok()
                    .zip(counter.parse::<u64>().ok())
                    .is_some_and(|(parsed_epoch, n)| {
                        epoch == format!("{parsed_epoch:08x}")
                            && n > 0
                            && (parsed_epoch != self.epoch || n < self.next_task_id)
                    })
            });
            if !valid_id || !ids.insert(task.id.as_str()) {
                return Err("invalid or duplicate DPU task ID");
            }
            if task.state == BmcTaskState::Running
                && self.os.install_task_id() != Some(task.id.as_str())
            {
                return Err("running DPU task has no install");
            }
        }
        if let Some(install_id) = self.os.install_task_id()
            && !self
                .tasks
                .iter()
                .any(|task| task.id == install_id && task.state == BmcTaskState::Running)
        {
            return Err("DPU install has no running task");
        }
        self.os.validate_boot_record()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_history_cannot_exceed_the_terminal_capacity() {
        let epoch = 1;
        let mut saved = PersistedDpuUpdate {
            epoch,
            next_task_id: 100,
            os: DpuOs::default(),
            tasks: (1..=TASK_HISTORY_CAPACITY + 1)
                .map(|n| PersistedDpuTask {
                    id: format!("{epoch:08x}-{n}"),
                    state: BmcTaskState::Completed,
                    simple_update_body: None,
                })
                .collect(),
            firmware: BTreeMap::new(),
        };
        assert!(saved.validate().is_err());
        saved.tasks.pop();
        saved.validate().unwrap();
    }
}
