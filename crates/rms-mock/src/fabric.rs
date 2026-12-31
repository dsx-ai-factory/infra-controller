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

//! Scale-up fabric state.
//!
//! Remembers which switch of each fabric was elected to run the fabric manager;
//! only that switch reads back as enabled.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::resolve::NodeRef;

/// The `status` value a caller maps to a healthy fabric manager.
pub(crate) const FABRIC_MANAGER_OK: &str = "ok";

/// The `addition-info` value that marks the primary's control plane as
/// configured.
const CONTROL_PLANE_STATE_CONFIGURED: &str = "CONTROL_PLANE_STATE_CONFIGURED";

/// The JSON body reported for a healthy fabric manager service on a switch.
pub(crate) fn status_json(primary: bool) -> String {
    if primary {
        format!(
            r#"{{"status":"{FABRIC_MANAGER_OK}","addition-info":"{CONTROL_PLANE_STATE_CONFIGURED}"}}"#
        )
    } else {
        format!(r#"{{"status":"{FABRIC_MANAGER_OK}"}}"#)
    }
}

/// A switch the inventory has, and so one that can run a rack's fabric
/// manager.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Candidate<'a> {
    pub(crate) node_id: &'a str,
    /// Rack slot reported by RMS inventory.
    pub(crate) slot: Option<u32>,
}

impl<'a> Candidate<'a> {
    /// The candidate a requested node stands for, if it matched a device.
    pub(crate) fn of(node: &NodeRef<'a>) -> Option<Self> {
        node.node.map(|device| Self {
            node_id: node.node_id,
            slot: device.slot_number,
        })
    }
}

/// The candidate at the lowest rack position; unplaced candidates sort last
/// and node id breaks ties.
fn lowest<'a>(candidates: impl IntoIterator<Item = Candidate<'a>>) -> Option<&'a str> {
    candidates
        .into_iter()
        .min_by_key(|c| (c.slot.unwrap_or(u32::MAX), c.node_id))
        .map(|c| c.node_id)
}

/// Scale-up fabric state for whole racks.
pub(crate) struct FabricState {
    state: Mutex<FabricData>,
}

#[derive(Default)]
struct FabricData {
    /// Member racks configured together share a primary node ID. An entry
    /// prevents an unconfigured-rack read from electing another primary.
    primaries: HashMap<String, String>,
    resets: HashMap<(String, String), ResetRecord>,
}

#[derive(Default)]
struct ResetRecord {
    generation: u64,
    cleared_primary: bool,
}

/// A switch's fabric state without electing a primary or advancing any job.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SwitchFabricSnapshot {
    pub is_primary: bool,
    /// Successful factory-reset effects applied to this rack/node pair.
    pub reset_generation: u64,
    /// Whether the last reset removed this switch's primary role. Retained
    /// across later elections so an observer need not race a status read.
    pub last_reset_cleared_primary: bool,
}

impl FabricState {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(FabricData::default()),
        }
    }

    /// Elect and record a fabric's primary: the requested switch when it is a
    /// candidate, otherwise the [`lowest`]. Returns `None` when there is
    /// nothing to elect.
    pub(crate) fn elect_primary<'a>(
        &self,
        rack_ids: impl IntoIterator<Item = &'a str>,
        candidates: &[Candidate<'a>],
        requested: Option<&'a str>,
    ) -> Option<&'a str> {
        let primary = requested
            .filter(|id| candidates.iter().any(|c| c.node_id == *id))
            .or_else(|| lowest(candidates.iter().copied()))?;
        let mut state = crate::lock(&self.state);
        for rack_id in rack_ids {
            state
                .primaries
                .insert(rack_id.to_owned(), primary.to_owned());
        }
        Some(primary)
    }

    /// Elect a primary for every rack in `nodes` that has none yet; racks
    /// with one are left alone. `nodes` yields `(rack_id, candidate)` pairs.
    pub(crate) fn ensure_primaries<'a>(
        &self,
        nodes: impl IntoIterator<Item = (&'a str, Candidate<'a>)>,
    ) {
        let mut state = crate::lock(&self.state);
        let primaries = &mut state.primaries;
        let mut by_rack: HashMap<&str, Vec<Candidate<'a>>> = HashMap::new();
        for (rack_id, candidate) in nodes {
            if !primaries.contains_key(rack_id) {
                by_rack.entry(rack_id).or_default().push(candidate);
            }
        }
        for (rack_id, candidates) in by_rack {
            if let Some(primary) = lowest(candidates) {
                primaries.insert(rack_id.to_owned(), primary.to_owned());
            }
        }
    }

    /// Whether a switch is its rack's elected primary, which is when it reads
    /// back as enabled.
    pub(crate) fn is_primary(&self, rack_id: &str, node_id: &str) -> bool {
        crate::lock(&self.state)
            .primaries
            .get(rack_id)
            .map(String::as_str)
            == Some(node_id)
    }

    /// Forget a switch's primary role, as a factory reset would; the rack
    /// re-elects the next time its fabric is configured or read.
    pub(crate) fn reset(&self, rack_id: &str, node_id: &str) {
        let mut state = crate::lock(&self.state);
        let cleared_primary = state.primaries.get(rack_id).map(String::as_str) == Some(node_id);
        if cleared_primary {
            state.primaries.remove(rack_id);
        }
        let reset = state
            .resets
            .entry((rack_id.to_owned(), node_id.to_owned()))
            .or_default();
        reset.generation += 1;
        reset.cleared_primary = cleared_primary;
    }

    pub(crate) fn snapshot(&self, rack_id: &str, node_id: &str) -> SwitchFabricSnapshot {
        let state = crate::lock(&self.state);
        let reset = state.resets.get(&(rack_id.to_owned(), node_id.to_owned()));
        SwitchFabricSnapshot {
            is_primary: state.primaries.get(rack_id).map(String::as_str) == Some(node_id),
            reset_generation: reset.map_or(0, |reset| reset.generation),
            last_reset_cleared_primary: reset.is_some_and(|reset| reset.cleared_primary),
        }
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::{Check, check_values};

    use super::{Candidate, FabricState, SwitchFabricSnapshot};

    fn c(node_id: &str, slot: Option<u32>) -> Candidate<'_> {
        Candidate { node_id, slot }
    }

    #[test]
    fn election_prefers_the_requested_switch_then_the_lowest_position() {
        let placed = [c("sw-3", Some(1)), c("sw-1", Some(2)), c("sw-2", None)];
        let unplaced = [c("sw-3", None), c("sw-1", None), c("sw-2", None)];
        check_values(
            [
                Check {
                    scenario: "a requested candidate wins",
                    input: (&placed[..], Some("sw-2")),
                    expect: Some("sw-2"),
                },
                Check {
                    scenario: "a requested non-candidate falls back to the lowest position",
                    input: (&placed[..], Some("not-in-rack")),
                    expect: Some("sw-3"),
                },
                Check {
                    scenario: "no request elects the lowest position",
                    input: (&placed[..], None),
                    expect: Some("sw-3"),
                },
                Check {
                    scenario: "without positions the lowest node id is elected",
                    input: (&unplaced[..], None),
                    expect: Some("sw-1"),
                },
                Check {
                    scenario: "nothing to elect",
                    input: (&[][..], None),
                    expect: None,
                },
            ],
            |(candidates, requested)| {
                FabricState::new().elect_primary(["rack-a"], candidates, requested)
            },
        );
    }

    #[test]
    fn reading_a_rack_without_a_primary_elects_one_and_keeps_existing_ones() {
        let fabric = FabricState::new();
        fabric.elect_primary(
            ["rack-a"],
            &[c("sw-1", None), c("sw-2", None)],
            Some("sw-2"),
        );

        fabric.ensure_primaries([
            ("rack-a", c("sw-1", None)),
            ("rack-a", c("sw-2", None)),
            ("rack-b", c("sw-9", Some(1))),
            ("rack-b", c("sw-3", Some(2))),
        ]);

        // rack-a keeps its requested primary; rack-b gets the lowest position,
        // which is not its lowest node id.
        assert!(fabric.is_primary("rack-a", "sw-2"));
        assert!(!fabric.is_primary("rack-a", "sw-1"));
        assert!(fabric.is_primary("rack-b", "sw-9"));
        assert!(!fabric.is_primary("rack-b", "sw-3"));
        assert!(!fabric.is_primary("rack-c", "sw-1"));
    }

    #[test]
    fn a_reset_switch_loses_its_primary_role_and_the_rack_re_elects() {
        let fabric = FabricState::new();
        fabric.elect_primary(
            ["rack-a"],
            &[c("sw-1", None), c("sw-2", None)],
            Some("sw-2"),
        );

        // Resetting a non-primary changes nothing.
        fabric.reset("rack-a", "sw-1");
        assert!(fabric.is_primary("rack-a", "sw-2"));

        // Resetting the primary leaves the rack to be re-elected on its next
        // read, with the usual rule.
        fabric.reset("rack-a", "sw-2");
        assert!(!fabric.is_primary("rack-a", "sw-2"));
        fabric.ensure_primaries([("rack-a", c("sw-2", None)), ("rack-a", c("sw-1", None))]);
        assert!(fabric.is_primary("rack-a", "sw-1"));
    }

    #[test]
    fn snapshots_preserve_reset_evidence_without_electing_a_primary() {
        let fabric = FabricState::new();
        assert_eq!(
            fabric.snapshot("rack-a", "sw-1"),
            SwitchFabricSnapshot::default()
        );
        fabric.elect_primary(
            ["rack-a"],
            &[c("sw-1", None), c("sw-2", None)],
            Some("sw-1"),
        );
        assert!(fabric.snapshot("rack-a", "sw-1").is_primary);
        fabric.reset("rack-a", "sw-1");
        let reset = SwitchFabricSnapshot {
            is_primary: false,
            reset_generation: 1,
            last_reset_cleared_primary: true,
        };
        assert_eq!(fabric.snapshot("rack-a", "sw-1"), reset);
        assert_eq!(fabric.snapshot("rack-a", "sw-1"), reset);
        assert!(!fabric.snapshot("rack-a", "sw-2").is_primary);

        fabric.ensure_primaries([("rack-a", c("sw-1", None)), ("rack-a", c("sw-2", None))]);
        assert_eq!(
            fabric.snapshot("rack-a", "sw-1"),
            SwitchFabricSnapshot {
                is_primary: true,
                ..reset
            }
        );
        fabric.reset("rack-a", "sw-2");
        assert_eq!(
            fabric.snapshot("rack-a", "sw-2"),
            SwitchFabricSnapshot {
                is_primary: false,
                reset_generation: 1,
                last_reset_cleared_primary: false,
            }
        );
        assert!(fabric.snapshot("rack-a", "sw-1").is_primary);
    }
}
