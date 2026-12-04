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

//! iDRAC configuration jobs complete on the next power-on.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Mutex;

use chrono::{DateTime, Utc};

#[derive(Clone, Copy)]
pub(crate) enum JobState {
    Scheduled,
    Completed,
}

#[derive(Clone, Copy)]
pub(crate) struct Job {
    pub(crate) state: JobState,
    pub(crate) start_time: DateTime<Utc>,
}

#[derive(Default)]
pub(crate) struct Jobs {
    jobs: Mutex<HashMap<u64, Job>>,
}

impl Jobs {
    pub(crate) fn schedule(&self) -> u64 {
        let mut jobs = self.jobs.lock().expect("iDRAC jobs mutex poisoned");
        loop {
            let id = rand::random();
            if let Entry::Vacant(entry) = jobs.entry(id) {
                entry.insert(Job {
                    state: JobState::Scheduled,
                    start_time: Utc::now(),
                });
                return id;
            }
        }
    }

    pub(crate) fn get(&self, id: u64) -> Option<Job> {
        self.jobs
            .lock()
            .expect("iDRAC jobs mutex poisoned")
            .get(&id)
            .copied()
    }

    pub(crate) fn on_power_on(&self) {
        let mut jobs = self.jobs.lock().expect("iDRAC jobs mutex poisoned");
        for job in jobs.values_mut() {
            job.state = JobState::Completed;
        }
    }
}
