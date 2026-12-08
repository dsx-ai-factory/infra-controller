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

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};

pub(crate) struct Entry<T> {
    pub(crate) id: u64,
    pub(crate) value: T,
    pub(crate) created: String,
}

struct Journal<T> {
    next_id: u64,
    entries: VecDeque<Entry<T>>,
}

/// A bounded event log that replaces its oldest entry when full.
pub(crate) struct EventLog<T> {
    id: &'static str,
    capacity: usize,
    journal: Mutex<Journal<T>>,
}

impl<T> EventLog<T> {
    pub(crate) fn new<'a>(
        id: &'static str,
        capacity: usize,
        entries: impl IntoIterator<Item = (T, &'a str)>,
    ) -> Self {
        let entries: VecDeque<_> = entries
            .into_iter()
            .enumerate()
            .map(|(id, (value, created))| Entry {
                id: id as u64,
                value,
                created: created.to_owned(),
            })
            .collect();
        assert!(capacity > 0, "an event log holds at least one entry");
        assert!(
            entries.len() <= capacity,
            "seeded entries exceed the log's capacity"
        );
        Self {
            id,
            capacity,
            journal: Mutex::new(Journal {
                next_id: entries.len() as u64,
                entries,
            }),
        }
    }

    pub(crate) fn id(&self) -> &str {
        self.id
    }

    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    fn lock(&self) -> MutexGuard<'_, Journal<T>> {
        self.journal.lock().expect("event log poisoned")
    }

    pub(crate) fn append(&self, value: T, created: &str) -> u64 {
        let mut journal = self.lock();
        let id = journal.next_id;
        journal.next_id += 1;
        journal.entries.push_back(Entry {
            id,
            value,
            created: created.to_owned(),
        });
        if journal.entries.len() > self.capacity {
            journal.entries.pop_front();
        }
        id
    }

    pub(crate) fn clear(&self) {
        let mut journal = self.lock();
        journal.entries.clear();
        journal.next_id = 0;
    }

    pub(crate) fn map_entries<R>(&self, read: impl FnMut(&Entry<T>) -> R) -> Vec<R> {
        self.lock().entries.iter().map(read).collect()
    }

    pub(crate) fn map_entry<R>(&self, id: u64, read: impl FnOnce(&Entry<T>) -> R) -> Option<R> {
        self.lock()
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .map(read)
    }
}
