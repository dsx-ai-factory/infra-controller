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

//! Active firmware versions and the queue of upgrades awaiting activation.

use std::collections::{BTreeMap, HashMap};

use indexmap::IndexMap;

use super::tasks::{FirmwareComponent, FirmwareTask, TaskState, UpdateTasks};

/// Set the versions of items the inventory has; other IDs are ignored.
fn overwrite_versions(
    active: &mut HashMap<String, Option<String>>,
    versions: &BTreeMap<String, String>,
) {
    for (id, version) in versions {
        if let Some(active) = active.get_mut(id) {
            *active = Some(version.clone());
        }
    }
}

pub(crate) struct FirmwareState {
    active: HashMap<String, Option<String>>,
    pending: IndexMap<String, String>,
    staged: HashMap<String, String>,
    /// Versions a landed BFB install activates.
    bfb: BTreeMap<String, String>,
}

impl FirmwareState {
    pub(crate) fn new(
        active: HashMap<String, Option<String>>,
        pending: IndexMap<String, String>,
    ) -> Self {
        Self {
            active,
            pending,
            staged: HashMap::new(),
            bfb: BTreeMap::new(),
        }
    }

    pub(crate) fn set_bfb(&mut self, versions: BTreeMap<String, String>) {
        self.bfb = versions;
    }

    /// Activate the firmware that a landed BFB install carries.
    pub(crate) fn activate_bfb(&mut self) {
        overwrite_versions(&mut self.active, &self.bfb);
    }

    /// The active versions, for a snapshot.
    pub(crate) fn active_versions(&self) -> BTreeMap<String, String> {
        self.active
            .iter()
            .filter_map(|(id, version)| Some((id.clone(), version.clone()?)))
            .collect()
    }

    /// Restore the active versions from a snapshot.
    pub(crate) fn restore_active_versions(&mut self, saved: &BTreeMap<String, String>) {
        overwrite_versions(&mut self.active, saved);
    }

    pub(crate) fn active_version(&self, id: &str) -> Option<&str> {
        self.active.get(id)?.as_deref()
    }

    /// Select the next upgrade without consuming it, so an upload may be retried.
    pub(crate) fn peek_pending(&self) -> Option<(String, String)> {
        self.pending
            .first()
            .map(|(id, version)| (id.clone(), version.clone()))
    }

    /// A known component with no queued upgrade still accepts a firmware upload.
    pub(crate) fn explicit_target_version(&self, id: &str, configured: bool) -> Option<String> {
        self.pending
            .get(id)
            .cloned()
            .or_else(|| (configured || self.active.contains_key(id)).then(String::new))
    }

    pub(crate) fn retarget(&mut self, id: &str, desired: Option<&str>) {
        match desired {
            Some(version) if self.active_version(id) != Some(version) => {
                self.pending.insert(id.to_owned(), version.to_owned());
            }
            _ => {
                self.pending.shift_remove(id);
                self.staged.remove(id);
            }
        }
    }

    /// Complete and stage the upload while the caller holds the tasks lock.
    pub(crate) fn complete_upload(&mut self, task: &mut FirmwareTask) {
        task.state = TaskState::Completed;
        // A target withdrawn during upload leaves nothing to activate.
        if self.pending.contains_key(&task.component_id) {
            self.stage_upload(task);
        }
    }

    #[cfg(test)]
    pub(crate) fn complete_all_for_test(&mut self, tasks: &mut UpdateTasks) {
        for task in tasks.live.values_mut().filter(|task| {
            task.state == TaskState::Running && task.component != FirmwareComponent::DpuOs
        }) {
            task.state = TaskState::Completed;
            self.stage_upload(task);
        }
    }

    pub(crate) fn activate_completed(
        &mut self,
        tasks: &mut UpdateTasks,
        component: Option<FirmwareComponent>,
    ) {
        let completed: Vec<_> = tasks
            .live
            .values()
            .filter(|task| {
                task.state == TaskState::Completed
                    && task.component != FirmwareComponent::DpuOs
                    && component.is_none_or(|kind| task.component == kind)
            })
            .map(|task| (task.id.clone(), task.component_id.clone()))
            .collect();
        for (task_id, component_id) in completed {
            tasks.retire(&task_id);
            let Some(version) = self.staged.remove(&component_id) else {
                tracing::debug!(component_id, "completed task had no staged firmware");
                continue;
            };
            let Some(active) = self.active.get_mut(&component_id) else {
                tracing::warn!(
                    component_id,
                    target_version = version,
                    "staged firmware has no matching inventory entry; version lost"
                );
                continue;
            };
            // A target changed after upload stays queued for the next pass.
            if self.pending.get(&component_id) == Some(&version) {
                self.pending.shift_remove(&component_id);
            }
            *active = Some(version);
        }
    }

    fn stage_upload(&mut self, task: &FirmwareTask) {
        if !task.target_version.is_empty() {
            self.staged
                .insert(task.component_id.clone(), task.target_version.clone());
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_pairs(&self) -> Vec<(String, String)> {
        self.pending
            .iter()
            .map(|(id, version)| (id.clone(), version.clone()))
            .collect()
    }
}
