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

//! Update task records, identifiers, and bounded history.

use std::collections::{HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TaskState {
    Running,
    Completed,
    /// The operation failed; the payload is the task message.
    Exception(String),
}

impl TaskState {
    pub(crate) fn observed(&self) -> BmcTaskState {
        match self {
            Self::Running => BmcTaskState::Running,
            Self::Completed => BmcTaskState::Completed,
            Self::Exception(_) => BmcTaskState::Exception,
        }
    }
}

#[derive(Clone)]
pub(crate) struct FirmwareTask {
    pub(crate) id: String,
    pub(crate) component_id: String,
    /// The target version stored on the task so the background completion
    /// closure can read it from the locked task map rather than capturing a
    /// separate clone.  Also used by the test-only `complete_all_tasks_for_test`
    /// helper.
    pub(crate) target_version: String,
    pub(crate) state: TaskState,
    /// Which host firmware component this task updates, resolved from
    /// `component_id` against the platform's inventory ids when the upload is
    /// recorded. It decides which event activates the staged version (a BMC
    /// reset for the BMC, the host's next power-on for the rest) and names
    /// that event in the task message.
    pub(crate) component: FirmwareComponent,
    pub(crate) simple_update_body: Option<String>,
}

/// The host firmware component a task targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FirmwareComponent {
    Bmc,
    Uefi,
    /// A BFB install on a BlueField. It completes on the DPU's power-on, not
    /// on a timer, and stages no firmware version.
    DpuOs,
    /// Any other inventory entry (a DPU component appended by the platform, or
    /// an id the platform does not recognise).
    Other,
}

/// Payload-free Redfish task states used by effect observations and snapshots.
/// Serialization, display and parsing use these exact, case-sensitive wire names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BmcTaskState {
    /// The accepted operation has not reached a terminal state.
    Running,
    /// The BMC reports the operation completed.
    Completed,
    /// The operation failed or was superseded.
    Exception,
}

impl BmcTaskState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Completed => "Completed",
            Self::Exception => "Exception",
        }
    }
}

impl std::fmt::Display for BmcTaskState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An unrecognized, case-sensitive Redfish task-state name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unknown BMC task state")]
pub struct UnknownBmcTaskState;

impl std::str::FromStr for BmcTaskState {
    type Err = UnknownBmcTaskState;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "Running" => Ok(Self::Running),
            "Completed" => Ok(Self::Completed),
            "Exception" => Ok(Self::Exception),
            _ => Err(UnknownBmcTaskState),
        }
    }
}

/// Finished tasks each BMC remembers for later lookups.
pub(crate) const TASK_HISTORY_CAPACITY: usize = 32;

pub(crate) struct UpdateTasks {
    /// Running tasks and completed firmware tasks that are still staged.
    pub(crate) live: HashMap<String, FirmwareTask>,
    /// Finished tasks, oldest first.
    finished: VecDeque<FirmwareTask>,
    epoch: u32,
    next_id: u64,
}

impl Default for UpdateTasks {
    fn default() -> Self {
        Self {
            live: HashMap::new(),
            finished: VecDeque::new(),
            epoch: rand::random(),
            next_id: 1,
        }
    }
}

impl UpdateTasks {
    pub(crate) fn allocate_id(&mut self) -> String {
        let id = format!("{:08x}-{}", self.epoch, self.next_id);
        self.next_id += 1;
        id
    }

    pub(crate) fn allocator_position(&self) -> (u32, u64) {
        (self.epoch, self.next_id)
    }

    pub(crate) fn find(&self, id: &str) -> Option<&FirmwareTask> {
        self.live
            .get(id)
            .or_else(|| self.finished.iter().find(|task| task.id == id))
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &FirmwareTask> {
        self.live.values().chain(self.finished.iter())
    }

    pub(crate) fn retire(&mut self, id: &str) {
        if let Some(task) = self.live.remove(id) {
            if self.finished.len() == TASK_HISTORY_CAPACITY {
                self.finished.pop_front();
            }
            self.finished.push_back(task);
        }
    }

    pub(crate) fn restore(
        &mut self,
        saved_epoch: u32,
        tasks: impl IntoIterator<Item = FirmwareTask>,
    ) {
        self.live.clear();
        self.finished.clear();
        // Keep saved task IDs and choose a fresh epoch even if unsaved tasks
        // were issued between capture and restore.
        let mut used_epochs = HashSet::from([saved_epoch, self.epoch]);
        for task in tasks {
            if let Some((epoch, _)) = task.id.split_once('-')
                && let Ok(epoch) = u32::from_str_radix(epoch, 16)
            {
                used_epochs.insert(epoch);
            }
            if task.state == TaskState::Running {
                self.live.insert(task.id.clone(), task);
            } else {
                self.finished.push_back(task);
            }
        }
        self.epoch = loop {
            let candidate = rand::random();
            if !used_epochs.contains(&candidate) {
                break candidate;
            }
        };
        self.next_id = 1;
    }
}
