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

//! Sustained-rejection detection for API admission.
//!
//! Admitted and rejected requests are counted in fixed windows. A window is
//! rejecting when its rejections reach a volume floor and at least equal its
//! admissions. A run of rejecting windows is reported with the scope, service
//! identifiers, and routes that account for most of the rejections.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use super::RejectionScopeLabel;

/// Length of one window: 60 seconds, twice the longest retry delay admission
/// advertises, so a window spans the retries of a rejected client.
pub(super) const REJECTION_WINDOW: Duration = Duration::from_secs(60);

/// Consecutive rejecting windows before a report: 3. A shorter run, such as a
/// restart burst, is not reported.
const SUSTAINED_WINDOW_COUNT: u32 = 3;

/// Rejections a window needs to be rejecting: 100 requests, so a few
/// rejections on an idle API are not reported.
const MIN_REJECTED_PER_WINDOW: u64 = 100;

/// Distinct routes tallied per window: 256. The route suffix is caller
/// supplied, so the tally is bounded.
const MAX_TRACKED_ROUTES: usize = 256;

/// Distinct service identifiers tallied per window: 64, which bounds the
/// tally when many service identities call the API.
const MAX_TRACKED_SERVICES: usize = 64;

/// Entries of each tally named in a report: 3, to keep the log line short.
const TOP_ENTRY_COUNT: usize = 3;

/// Occurrence counts for at most `capacity` distinct keys.
struct BoundedTally {
    counts: HashMap<String, u64>,
    capacity: usize,
}

impl BoundedTally {
    fn new(capacity: usize) -> Self {
        Self {
            counts: HashMap::new(),
            capacity,
        }
    }

    /// Counts one occurrence of `key`. A new key is not tracked once the
    /// tally holds `capacity` keys.
    fn record(&mut self, key: &str) {
        if let Some(count) = self.counts.get_mut(key) {
            *count += 1;
        } else if self.counts.len() < self.capacity {
            self.counts.insert(key.to_owned(), 1);
        }
    }

    /// The `count` most frequent keys, by descending count and then by key.
    fn top(&self, count: usize) -> TopCounts {
        let mut entries: Vec<(&str, u64)> = self
            .counts
            .iter()
            .map(|(key, count)| (key.as_str(), *count))
            .collect();
        entries.sort_unstable_by(|(left_key, left_count), (right_key, right_count)| {
            right_count
                .cmp(left_count)
                .then_with(|| left_key.cmp(right_key))
        });
        entries.truncate(count);
        TopCounts(
            entries
                .into_iter()
                .map(|(key, count)| (key.to_owned(), count))
                .collect(),
        )
    }
}

/// The most frequent keys of a tally, rendered as `name=count, name=count`.
#[derive(Default)]
pub(super) struct TopCounts(Vec<(String, u64)>);

impl fmt::Display for TopCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, (name, count)) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{name}={count}")?;
        }
        Ok(())
    }
}

/// Rejections of the open window by scope, service identifier, and route.
struct RejectedTally {
    global: u64,
    client: u64,
    other: u64,
    services: BoundedTally,
    routes: BoundedTally,
}

impl RejectedTally {
    fn new() -> Self {
        Self {
            global: 0,
            client: 0,
            other: 0,
            services: BoundedTally::new(MAX_TRACKED_SERVICES),
            routes: BoundedTally::new(MAX_TRACKED_ROUTES),
        }
    }

    fn record(&mut self, scope: RejectionScopeLabel, service: Option<&str>, route: &str) {
        match scope {
            RejectionScopeLabel::Global => self.global += 1,
            RejectionScopeLabel::Client => self.client += 1,
            RejectionScopeLabel::Other => self.other += 1,
        }
        if let Some(service) = service {
            self.services.record(service);
        }
        self.routes.record(route);
    }

    /// The scope with the most rejections. A tie goes to the earlier variant.
    fn dominant_scope(&self) -> RejectionScopeLabel {
        let mut dominant = (RejectionScopeLabel::Global, self.global);
        for candidate in [
            (RejectionScopeLabel::Client, self.client),
            (RejectionScopeLabel::Other, self.other),
        ] {
            if candidate.1 > dominant.1 {
                dominant = candidate;
            }
        }
        dominant.0
    }
}

/// Admissions and rejections since the window was last closed.
pub(super) struct RejectionWindow {
    admitted: AtomicU64,
    rejected: Mutex<RejectedTally>,
}

impl RejectionWindow {
    pub(super) fn new() -> Self {
        Self {
            admitted: AtomicU64::new(0),
            rejected: Mutex::new(RejectedTally::new()),
        }
    }

    pub(super) fn record_admitted(&self) {
        self.admitted.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one rejection. `service` is the SPIFFE service identifier of the
    /// caller. Other client kinds pass `None` and are not tallied by name.
    pub(super) fn record_rejected(
        &self,
        scope: RejectionScopeLabel,
        service: Option<&str>,
        route: &str,
    ) {
        self.lock_rejected().record(scope, service, route);
    }

    /// Returns the counts of the open window and starts an empty one.
    pub(super) fn close(&self) -> ClosedWindow {
        // Hold the lock across both reads so that no rejection lands between them.
        let mut open = self.lock_rejected();
        let rejected = std::mem::replace(&mut *open, RejectedTally::new());
        let admitted = self.admitted.swap(0, Ordering::Relaxed);
        drop(open);
        ClosedWindow {
            admitted,
            rejected: rejected.global + rejected.client + rejected.other,
            scope: rejected.dominant_scope(),
            top_services: rejected.services.top(TOP_ENTRY_COUNT),
            top_routes: rejected.routes.top(TOP_ENTRY_COUNT),
        }
    }

    fn lock_rejected(&self) -> MutexGuard<'_, RejectedTally> {
        self.rejected
            .lock()
            .expect("rejection window mutex must not be poisoned")
    }
}

/// The counts of one closed window.
pub(super) struct ClosedWindow {
    pub(super) admitted: u64,
    pub(super) rejected: u64,
    /// The scope with the most rejections.
    pub(super) scope: RejectionScopeLabel,
    pub(super) top_services: TopCounts,
    pub(super) top_routes: TopCounts,
}

/// Tracks the current run of consecutive rejecting windows.
#[derive(Default)]
pub(super) struct SustainedRejection {
    consecutive: u32,
}

impl SustainedRejection {
    /// Feeds the counts of one closed window. Returns the length of the
    /// current run of rejecting windows once it reaches
    /// `SUSTAINED_WINDOW_COUNT`. Any other window ends the run.
    pub(super) fn observe(&mut self, admitted: u64, rejected: u64) -> Option<u32> {
        if rejected < MIN_REJECTED_PER_WINDOW || rejected < admitted {
            self.consecutive = 0;
            return None;
        }
        self.consecutive = self.consecutive.saturating_add(1);
        (self.consecutive >= SUSTAINED_WINDOW_COUNT).then_some(self.consecutive)
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::{Check, check_values};

    use super::*;

    #[test]
    fn sustained_rejection_fires_from_the_third_rejecting_window() {
        check_values(
            [
                Check {
                    scenario: "a minority of requests rejected",
                    input: vec![(1000, 600); 4],
                    expect: vec![None; 4],
                },
                Check {
                    scenario: "rejections below the volume floor",
                    input: vec![(0, 99); 4],
                    expect: vec![None; 4],
                },
                Check {
                    scenario: "rejections equal to admissions, then a continued run",
                    input: vec![(500, 500), (500, 500), (500, 500), (100, 900)],
                    expect: vec![None, None, Some(3), Some(4)],
                },
                Check {
                    scenario: "a healthy window ends the run",
                    input: vec![(100, 900), (100, 900), (900, 100), (100, 900), (100, 900)],
                    expect: vec![None; 5],
                },
            ],
            |windows| {
                let mut sustained = SustainedRejection::default();
                windows
                    .into_iter()
                    .map(|(admitted, rejected)| sustained.observe(admitted, rejected))
                    .collect::<Vec<_>>()
            },
        );
    }

    #[test]
    fn closed_window_attributes_rejections_and_resets() {
        let window = RejectionWindow::new();
        for _ in 0..4 {
            window.record_admitted();
        }
        for _ in 0..5 {
            window.record_rejected(RejectionScopeLabel::Client, Some("machine-a-tron"), "A");
        }
        for _ in 0..2 {
            window.record_rejected(RejectionScopeLabel::Client, Some("machine-a-tron"), "B");
        }
        window.record_rejected(RejectionScopeLabel::Global, None, "A");

        let rendered = |closed: ClosedWindow| {
            (
                closed.admitted,
                closed.rejected,
                closed.scope,
                closed.top_services.to_string(),
                closed.top_routes.to_string(),
            )
        };
        assert_eq!(
            rendered(window.close()),
            (
                4,
                8,
                RejectionScopeLabel::Client,
                "machine-a-tron=7".to_owned(),
                "A=6, B=2".to_owned(),
            )
        );
        assert_eq!(
            rendered(window.close()),
            (
                0,
                0,
                RejectionScopeLabel::Global,
                String::new(),
                String::new()
            )
        );
    }

    #[test]
    fn bounded_tally_stops_tracking_new_keys_at_capacity() {
        let mut tally = BoundedTally::new(2);
        for key in ["a", "b", "c", "a"] {
            tally.record(key);
        }
        assert_eq!(tally.top(3).to_string(), "a=2, b=1");
    }
}
