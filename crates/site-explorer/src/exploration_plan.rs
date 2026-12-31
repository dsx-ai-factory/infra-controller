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

//! Selects periodic endpoint probes and allocates the iteration budget.

use std::collections::HashSet;
use std::net::IpAddr;

use mac_address::MacAddress;
use model::machine::MachineInterfaceSnapshot;
use model::site_explorer::{EndpointType, ExplorationTier};

use crate::explored_endpoint_candidates::Candidate;

/// What one iteration probes, in probe order. Operator requests sit outside
/// the `explorations_per_run` budget; the other three tiers share it.
#[derive(Debug, Default)]
pub(super) struct ExplorationPlan<'a> {
    /// `exploration_requested` endpoints, by address.
    pub(super) priority: Vec<Candidate<'a>>,
    /// Interfaces with no report yet, oldest interface first.
    pub(super) unexplored: Vec<(IpAddr, &'a MachineInterfaceSnapshot)>,
    /// Endpoints waiting on their next report: expected BMCs whose first few
    /// probes failed, endpoints preingestion parked with
    /// `waiting_for_explorer_refresh`, and BMCs with pending actions, which run
    /// with the next report; oldest report first.
    pub(super) refresh_waits: Vec<Candidate<'a>>,
    /// Everything else, oldest report first.
    pub(super) routine: Vec<Candidate<'a>>,
    unexplored_candidates: usize,
    refresh_wait_candidates: usize,
    routine_candidates: usize,
}

impl<'a> ExplorationPlan<'a> {
    /// Sorts the candidates into tiers and spends `budget` on them. A candidate
    /// without a successful report is a refresh wait only for its first few
    /// failed probes and only when its interface MAC is in `expected_bmc_macs`,
    /// the BMC MACs of the expected machines, switches and power shelves; an
    /// undeclared one, or one that keeps failing, stays routine. A BMC whose
    /// timeouts have not yet reached `timeouts_before_prevent_allocations` is a
    /// refresh wait too, as is an explored BMC whose MAC is in
    /// `pending_action_macs`. Each tier gets its share of the budget (the
    /// `*_SHARE_PERCENT` constants) oldest first:
    /// unexplored endpoints by interface creation, the other two by report time.
    /// Slots a tier cannot fill go to the other tiers in the same order,
    /// unexplored first, so no slot stays unused while any tier has candidates.
    /// From a budget of ten up every tier holds its share, so bring-up cannot
    /// starve parked BMCs and parked BMCs cannot starve the routine refresh. Below
    /// that the smaller shares round to zero and those tiers live on what the
    /// earlier tiers leave.
    pub(super) fn new(
        candidates: Vec<Candidate<'a>>,
        mut unexplored: Vec<(IpAddr, &'a MachineInterfaceSnapshot)>,
        budget: usize,
        expected_bmc_macs: &HashSet<MacAddress>,
        timeouts_before_prevent_allocations: u32,
        pending_action_macs: &HashSet<MacAddress>,
    ) -> Self {
        let mut priority = Vec::new();
        let mut refresh_waits = Vec::new();
        let mut routine = Vec::new();
        for candidate in candidates {
            let (_, iface, endpoint) = candidate;
            match endpoint.exploration_tier(
                expected_bmc_macs.contains(&iface.mac_address),
                timeouts_before_prevent_allocations,
            ) {
                ExplorationTier::Priority => priority.push(candidate),
                ExplorationTier::RefreshWait => refresh_waits.push(candidate),
                ExplorationTier::Routine
                    if endpoint.report.endpoint_type == EndpointType::Bmc
                        && pending_action_macs.contains(&iface.mac_address) =>
                {
                    refresh_waits.push(candidate)
                }
                ExplorationTier::Routine => routine.push(candidate),
            }
        }
        let oldest_report_first = |(address, _, endpoint): &Candidate<'a>| {
            (endpoint.report_version.timestamp(), *address)
        };
        priority.sort_by_key(|(address, _, _)| *address);
        unexplored.sort_by_key(|(address, iface)| (iface.created, *address));
        refresh_waits.sort_by_key(oldest_report_first);
        routine.sort_by_key(oldest_report_first);

        let unexplored_candidates = unexplored.len();
        let refresh_wait_candidates = refresh_waits.len();
        let routine_candidates = routine.len();
        let candidate_counts = TierCounts {
            unexplored: unexplored_candidates,
            refresh_waits: refresh_wait_candidates,
            routine: routine_candidates,
        };
        let take = candidate_counts.allocate(budget);
        unexplored.truncate(take.unexplored);
        refresh_waits.truncate(take.refresh_waits);
        routine.truncate(take.routine);
        Self {
            priority,
            unexplored,
            refresh_waits,
            routine,
            unexplored_candidates,
            refresh_wait_candidates,
            routine_candidates,
        }
    }

    pub(super) fn selected_total(&self) -> usize {
        self.priority.len() + self.unexplored.len() + self.refresh_waits.len() + self.routine.len()
    }

    /// Candidate and selected counts per tier, as recorded on the metrics.
    pub(super) fn counts(&self) -> [(&'static str, usize); 9] {
        [
            ("priority_update_candidates", self.priority.len()),
            ("unexplored_candidates", self.unexplored_candidates),
            ("refresh_wait_candidates", self.refresh_wait_candidates),
            ("routine_update_candidates", self.routine_candidates),
            ("selected_priority_updates", self.priority.len()),
            ("selected_unexplored", self.unexplored.len()),
            ("selected_refresh_waits", self.refresh_waits.len()),
            ("selected_routine_updates", self.routine.len()),
            ("selected_total", self.selected_total()),
        ]
    }
}

/// Shares of the `explorations_per_run` budget for the three tiers inside it.
const UNEXPLORED_SHARE_PERCENT: usize = 70;
const REFRESH_WAIT_SHARE_PERCENT: usize = 20;
const ROUTINE_SHARE_PERCENT: usize = 10;
const _: () =
    assert!(UNEXPLORED_SHARE_PERCENT + REFRESH_WAIT_SHARE_PERCENT + ROUTINE_SHARE_PERCENT == 100);

/// Endpoints per tier of the `explorations_per_run` budget: candidates or slots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TierCounts {
    unexplored: usize,
    refresh_waits: usize,
    routine: usize,
}

impl TierCounts {
    fn total(&self) -> usize {
        self.unexplored + self.refresh_waits + self.routine
    }

    /// How many of `budget` each tier gets: its share, capped by its candidates,
    /// then the unused rest tier by tier in order. Rounding leftovers go to the
    /// first tier, so a budget below ten still reaches the tiers in order.
    fn allocate(self, budget: usize) -> Self {
        let budget = budget.min(self.total());
        let mut quotas = Self {
            unexplored: budget * UNEXPLORED_SHARE_PERCENT / 100,
            refresh_waits: budget * REFRESH_WAIT_SHARE_PERCENT / 100,
            routine: budget * ROUTINE_SHARE_PERCENT / 100,
        };
        quotas.unexplored += budget - quotas.total();
        let mut take = Self {
            unexplored: quotas.unexplored.min(self.unexplored),
            refresh_waits: quotas.refresh_waits.min(self.refresh_waits),
            routine: quotas.routine.min(self.routine),
        };
        let mut spare = budget - take.total();
        for (taken, wanted) in [
            (&mut take.unexplored, self.unexplored),
            (&mut take.refresh_waits, self.refresh_waits),
            (&mut take.routine, self.routine),
        ] {
            let more = (wanted - *taken).min(spare);
            *taken += more;
            spare -= more;
        }
        take
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::{Check, check_values};
    use config_version::ConfigVersion;
    use model::firmware::FirmwareComponentType;
    use model::site_explorer::{
        EndpointExplorationError, EndpointExplorationReport, EndpointType, ExploredEndpoint,
        InitialBmcResetPhase, PreingestionState,
    };

    use super::*;
    use crate::test_support::explored_endpoint;

    /// A successfully explored endpoint at `address` whose report carries
    /// `version`, with the interface it is probed through.
    fn planned(
        address: &str,
        state: PreingestionState,
        waiting: bool,
        requested: bool,
        version: ConfigVersion,
    ) -> (ExploredEndpoint, MachineInterfaceSnapshot) {
        let mut endpoint = explored_endpoint(EndpointExplorationReport::default());
        endpoint.report.endpoint_type = EndpointType::Bmc;
        endpoint.address = address.parse().unwrap();
        endpoint.preingestion_state = state;
        endpoint.waiting_for_explorer_refresh = waiting;
        endpoint.exploration_requested = requested;
        endpoint.report_version = version;
        let iface = MachineInterfaceSnapshot::mock_with_mac(MacAddress::new([2, 0, 0, 0, 0, 1]));
        (endpoint, iface)
    }

    /// A `planned` candidate whose only report is a failed probe, reached
    /// through an interface whose MAC ends in `octet`.
    fn failed_probe(
        address: &str,
        state: PreingestionState,
        waiting: bool,
        octet: u8,
        version: ConfigVersion,
    ) -> (ExploredEndpoint, MachineInterfaceSnapshot) {
        let (mut endpoint, mut iface) = planned(address, state, waiting, false, version);
        endpoint.report =
            EndpointExplorationReport::new_with_error(EndpointExplorationError::Unreachable {
                details: None,
            });
        iface.mac_address = MacAddress::new([2, 0, 0, 0, 0, octet]);
        (endpoint, iface)
    }

    /// A report version whose timestamp is `micros` after the epoch.
    fn version_at(micros: i64) -> ConfigVersion {
        format!("V1-T{micros}").parse().unwrap()
    }

    fn addresses<T>(selected: &[T], address: impl Fn(&T) -> IpAddr) -> Vec<IpAddr> {
        selected.iter().map(address).collect()
    }

    #[test]
    fn allocate_gives_each_tier_its_share_and_passes_unused_slots_on() {
        let counts = |unexplored, refresh_waits, routine| TierCounts {
            unexplored,
            refresh_waits,
            routine,
        };
        // input: (budget, candidates per tier); expect: slots per tier
        check_values(
            [
                Check {
                    scenario: "every tier full: 70/20/10",
                    input: (10, counts(20, 20, 20)),
                    expect: counts(7, 2, 1),
                },
                Check {
                    scenario: "no unexplored: its share flows to refresh waits, then routine",
                    input: (10, counts(0, 5, 20)),
                    expect: counts(0, 5, 5),
                },
                Check {
                    scenario: "no candidates for the later tiers: unexplored takes everything",
                    input: (10, counts(20, 0, 0)),
                    expect: counts(10, 0, 0),
                },
                Check {
                    scenario: "the rounding leftover of a small budget goes to unexplored",
                    input: (1, counts(1, 1, 1)),
                    expect: counts(1, 0, 0),
                },
                Check {
                    scenario: "fewer candidates than budget: all of them",
                    input: (10, counts(1, 1, 1)),
                    expect: counts(1, 1, 1),
                },
            ],
            |(budget, candidates)| candidates.allocate(budget),
        );
    }

    #[test]
    fn plan_spends_the_budget_by_tier() {
        let parked = || PreingestionState::InitialBMCReset {
            phase: InitialBmcResetPhase::WaitForExplorerRefresh,
        };
        struct Case {
            name: &'static str,
            // (address, state, waiting, requested, report timestamp in micros)
            explored: Vec<(&'static str, PreingestionState, bool, bool, i64)>,
            // (address, interface creation time in seconds)
            unexplored: Vec<(&'static str, i64)>,
            budget: usize,
            priority: Vec<&'static str>,
            selected_unexplored: Vec<&'static str>,
            refresh_waits: Vec<&'static str>,
            routine: Vec<&'static str>,
        }
        let cases = [
            Case {
                name: "an operator request is served outside the budget even when parked",
                explored: vec![
                    ("10.0.0.1", parked(), true, true, 10),
                    ("10.0.0.2", PreingestionState::Complete, false, false, 20),
                ],
                unexplored: vec![],
                budget: 0,
                priority: vec!["10.0.0.1"],
                selected_unexplored: vec![],
                refresh_waits: vec![],
                routine: vec![],
            },
            Case {
                name: "during bring-up unexplored endpoints get 70 percent, oldest interface first, and the other tiers keep theirs",
                explored: vec![
                    ("10.0.0.1", parked(), true, false, 10),
                    ("10.0.0.2", parked(), true, false, 11),
                    ("10.0.0.3", parked(), true, false, 12),
                    ("10.0.0.4", PreingestionState::Complete, false, false, 13),
                    ("10.0.0.5", PreingestionState::Complete, false, false, 14),
                ],
                unexplored: vec![
                    ("10.0.1.1", 300),
                    ("10.0.1.2", 100),
                    ("10.0.1.3", 200),
                    ("10.0.1.4", 400),
                    ("10.0.1.5", 500),
                    ("10.0.1.6", 600),
                    ("10.0.1.7", 700),
                    ("10.0.1.8", 800),
                    ("10.0.1.9", 900),
                ],
                budget: 10,
                priority: vec![],
                selected_unexplored: vec![
                    "10.0.1.2", "10.0.1.3", "10.0.1.1", "10.0.1.4", "10.0.1.5", "10.0.1.6",
                    "10.0.1.7",
                ],
                refresh_waits: vec!["10.0.0.1", "10.0.0.2"],
                routine: vec!["10.0.0.4"],
            },
            Case {
                name: "slots unexplored endpoints cannot use flow to refresh waits, then routine",
                explored: vec![
                    ("10.0.0.1", parked(), true, false, 10),
                    ("10.0.0.2", parked(), true, false, 11),
                    ("10.0.0.3", parked(), true, false, 12),
                    ("10.0.0.4", PreingestionState::Complete, false, false, 13),
                    ("10.0.0.5", PreingestionState::Complete, false, false, 14),
                ],
                unexplored: vec![("10.0.1.1", 100)],
                budget: 5,
                priority: vec![],
                selected_unexplored: vec!["10.0.1.1"],
                refresh_waits: vec!["10.0.0.1", "10.0.0.2", "10.0.0.3"],
                routine: vec!["10.0.0.4"],
            },
            Case {
                name: "a refresh wait is served before an older routine report when the budget is one",
                explored: vec![
                    ("10.0.0.1", PreingestionState::Complete, false, false, 10),
                    ("10.0.0.2", parked(), true, false, 20),
                ],
                unexplored: vec![],
                budget: 1,
                priority: vec![],
                selected_unexplored: vec![],
                refresh_waits: vec!["10.0.0.2"],
                routine: vec![],
            },
            Case {
                name: "refresh waits are served oldest report first, so a failed probe rotates to the back",
                explored: vec![
                    ("10.0.0.1", parked(), true, false, 30),
                    ("10.0.0.2", parked(), true, false, 10),
                    ("10.0.0.3", parked(), true, false, 20),
                ],
                unexplored: vec![],
                budget: 2,
                priority: vec![],
                selected_unexplored: vec![],
                refresh_waits: vec!["10.0.0.2", "10.0.0.3"],
                routine: vec![],
            },
            Case {
                name: "a wave of parked BMCs leaves the routine refresh its 10 percent",
                explored: vec![
                    ("10.0.0.1", parked(), true, false, 10),
                    ("10.0.0.2", parked(), true, false, 11),
                    ("10.0.0.3", parked(), true, false, 12),
                    ("10.0.0.4", parked(), true, false, 13),
                    ("10.0.0.5", parked(), true, false, 14),
                    ("10.0.0.6", parked(), true, false, 15),
                    ("10.0.0.7", parked(), true, false, 16),
                    ("10.0.0.8", parked(), true, false, 17),
                    ("10.0.0.9", parked(), true, false, 18),
                    ("10.0.0.10", parked(), true, false, 19),
                    ("10.0.0.11", PreingestionState::Complete, false, false, 20),
                    ("10.0.0.12", PreingestionState::Complete, false, false, 21),
                ],
                unexplored: vec![],
                budget: 10,
                priority: vec![],
                selected_unexplored: vec![],
                refresh_waits: vec![
                    "10.0.0.1", "10.0.0.2", "10.0.0.3", "10.0.0.4", "10.0.0.5", "10.0.0.6",
                    "10.0.0.7", "10.0.0.8", "10.0.0.9",
                ],
                routine: vec!["10.0.0.11"],
            },
            Case {
                name: "only the states that read the next report are refresh waits",
                explored: vec![
                    (
                        "10.0.0.1",
                        PreingestionState::RecheckVersions,
                        true,
                        false,
                        10,
                    ),
                    (
                        "10.0.0.2",
                        PreingestionState::NewFirmwareReportedWait {
                            final_version: "1.0".to_string(),
                            upgrade_type: FirmwareComponentType::Bmc,
                            previous_reset_time: None,
                        },
                        true,
                        false,
                        11,
                    ),
                    (
                        "10.0.0.3",
                        PreingestionState::RecheckVersionsAfterFailure {
                            reason: "job failed".to_string(),
                        },
                        true,
                        false,
                        12,
                    ),
                    (
                        "10.0.0.4",
                        PreingestionState::InitialBMCReset {
                            phase: InitialBmcResetPhase::WaitForBmc,
                        },
                        true,
                        false,
                        13,
                    ),
                    ("10.0.0.5", PreingestionState::Initial, true, false, 14),
                    ("10.0.0.6", PreingestionState::Complete, true, false, 15),
                    (
                        "10.0.0.7",
                        PreingestionState::Failed {
                            reason: "bmc never answered".to_string(),
                        },
                        true,
                        false,
                        16,
                    ),
                ],
                unexplored: vec![],
                budget: 7,
                priority: vec![],
                selected_unexplored: vec![],
                refresh_waits: vec!["10.0.0.1", "10.0.0.2", "10.0.0.3"],
                routine: vec!["10.0.0.4", "10.0.0.5", "10.0.0.6", "10.0.0.7"],
            },
        ];
        for case in cases {
            let explored: Vec<_> = case
                .explored
                .iter()
                .map(|(address, state, waiting, requested, micros)| {
                    planned(
                        address,
                        state.clone(),
                        *waiting,
                        *requested,
                        version_at(*micros),
                    )
                })
                .collect();
            let unexplored_ifaces: Vec<(IpAddr, MachineInterfaceSnapshot)> = case
                .unexplored
                .iter()
                .map(|(address, created)| {
                    let mut iface = MachineInterfaceSnapshot::mock_with_mac(MacAddress::new([
                        2, 0, 0, 0, 0, 2,
                    ]));
                    iface.created = chrono::DateTime::from_timestamp(*created, 0).unwrap();
                    (address.parse().unwrap(), iface)
                })
                .collect();
            let plan = ExplorationPlan::new(
                explored
                    .iter()
                    .map(|(endpoint, iface)| (endpoint.address, iface, endpoint))
                    .collect(),
                unexplored_ifaces
                    .iter()
                    .map(|(address, iface)| (*address, iface))
                    .collect(),
                case.budget,
                &HashSet::new(),
                1,
                &HashSet::new(),
            );
            let ips = |list: &[&str]| -> Vec<IpAddr> {
                list.iter().map(|a| a.parse().unwrap()).collect()
            };
            assert_eq!(
                addresses(&plan.priority, |c| c.0),
                ips(&case.priority),
                "{}: priority",
                case.name
            );
            assert_eq!(
                addresses(&plan.unexplored, |c| c.0),
                ips(&case.selected_unexplored),
                "{}: unexplored",
                case.name
            );
            assert_eq!(
                addresses(&plan.refresh_waits, |c| c.0),
                ips(&case.refresh_waits),
                "{}: refresh waits",
                case.name
            );
            assert_eq!(
                addresses(&plan.routine, |c| c.0),
                ips(&case.routine),
                "{}: routine",
                case.name
            );
            assert_eq!(
                plan.selected_total(),
                case.priority.len()
                    + case.selected_unexplored.len()
                    + case.refresh_waits.len()
                    + case.routine.len(),
                "{}: total",
                case.name
            );
        }
    }

    /// An expected endpoint without a successful report is a refresh wait in
    /// any state. It takes its place among the parked BMCs by report time and
    /// ahead of every routine refresh, so a declared BMC whose first probe
    /// failed does not queue behind older complete rows.
    #[test]
    fn plan_serves_expected_never_explored_endpoints_as_refresh_waits() {
        let complete = planned(
            "10.0.0.1",
            PreingestionState::Complete,
            false,
            false,
            version_at(10),
        );
        let initial = failed_probe(
            "10.0.0.2",
            PreingestionState::Initial,
            true,
            2,
            version_at(30),
        );
        let manual = failed_probe(
            "10.0.0.3",
            PreingestionState::Complete,
            false,
            3,
            version_at(20),
        );
        let parked = planned(
            "10.0.0.4",
            PreingestionState::InitialBMCReset {
                phase: InitialBmcResetPhase::WaitForExplorerRefresh,
            },
            true,
            false,
            version_at(25),
        );
        // Declared, but every quick retry failed too: back to routine.
        let exhausted = failed_probe(
            "10.0.0.5",
            PreingestionState::Initial,
            true,
            5,
            "V4-T5".parse().unwrap(),
        );
        let explored = [complete, initial, manual, parked, exhausted];
        let expected = HashSet::from([
            MacAddress::new([2, 0, 0, 0, 0, 2]),
            MacAddress::new([2, 0, 0, 0, 0, 3]),
            MacAddress::new([2, 0, 0, 0, 0, 5]),
        ]);

        let plan = ExplorationPlan::new(
            explored
                .iter()
                .map(|(endpoint, iface)| (endpoint.address, iface, endpoint))
                .collect(),
            Vec::new(),
            3,
            &expected,
            1,
            &HashSet::new(),
        );

        let ips =
            |list: [&str; 3]| -> Vec<IpAddr> { list.iter().map(|a| a.parse().unwrap()).collect() };
        assert_eq!(
            addresses(&plan.refresh_waits, |c| c.0),
            ips(["10.0.0.3", "10.0.0.4", "10.0.0.2"])
        );
        assert!(plan.routine.is_empty());
        assert_eq!(
            (plan.refresh_wait_candidates, plan.routine_candidates),
            (3, 2)
        );
    }

    /// A BMC with pending actions is a refresh wait, so a failed action runs
    /// again with a prompt exploration that still counts against the budget.
    #[test]
    fn plan_serves_bmcs_with_pending_actions_as_refresh_waits() {
        let complete = |address: &str, octet: u8| {
            let (endpoint, _) = planned(
                address,
                PreingestionState::Complete,
                false,
                false,
                version_at(10),
            );
            let iface =
                MachineInterfaceSnapshot::mock_with_mac(MacAddress::new([2, 0, 0, 0, 0, octet]));
            (endpoint, iface)
        };
        let explored = [complete("10.0.0.1", 1), complete("10.0.0.2", 2)];

        let plan = ExplorationPlan::new(
            explored
                .iter()
                .map(|(endpoint, iface)| (endpoint.address, iface, endpoint))
                .collect(),
            Vec::new(),
            10,
            &HashSet::new(),
            1,
            &HashSet::from([MacAddress::new([2, 0, 0, 0, 0, 2])]),
        );

        let ip = |address: &str| -> Vec<IpAddr> { vec![address.parse().unwrap()] };
        assert_eq!(addresses(&plan.refresh_waits, |c| c.0), ip("10.0.0.2"));
        assert_eq!(addresses(&plan.routine, |c| c.0), ip("10.0.0.1"));
    }

    /// A never-explored row nobody declared is routine, so it neither takes a
    /// refresh-wait slot from the parked BMCs during bring-up nor the spare
    /// budget from the complete reports of a steady fleet, and it is retried
    /// in its turn by report time. A declared one competes with the parked
    /// BMCs.
    #[test]
    fn plan_keeps_undeclared_never_explored_endpoints_routine() {
        let complete = |address: &str, micros: i64| {
            planned(
                address,
                PreingestionState::Complete,
                false,
                false,
                version_at(micros),
            )
        };
        let parked = |address: &str, micros: i64| {
            planned(
                address,
                PreingestionState::InitialBMCReset {
                    phase: InitialBmcResetPhase::WaitForExplorerRefresh,
                },
                true,
                false,
                version_at(micros),
            )
        };
        let failed = |address: &str, octet: u8, micros: i64| {
            failed_probe(
                address,
                PreingestionState::Initial,
                true,
                octet,
                version_at(micros),
            )
        };
        let explored = vec![
            complete("10.0.0.1", 20),
            complete("10.0.0.2", 21),
            complete("10.0.0.3", 22),
            complete("10.0.0.4", 23),
            complete("10.0.0.5", 24),
            complete("10.0.0.6", 25),
            parked("10.0.0.7", 40),
            parked("10.0.0.8", 41),
            failed("10.0.0.9", 9, 45),
            failed("10.0.0.10", 10, 30),
            failed("10.0.0.11", 11, 31),
            failed("10.0.0.12", 12, 32),
        ]
        .into_boxed_slice();
        let expected = HashSet::from([MacAddress::new([2, 0, 0, 0, 0, 9])]);
        let unexplored_ifaces: Vec<(IpAddr, MachineInterfaceSnapshot)> = (1..=7)
            .map(|octet| {
                (
                    format!("10.0.1.{octet}").parse().unwrap(),
                    MachineInterfaceSnapshot::mock_with_mac(MacAddress::new([
                        2, 0, 0, 0, 1, octet,
                    ])),
                )
            })
            .collect();
        struct Case {
            name: &'static str,
            unexplored: usize,
            refresh_waits: Vec<&'static str>,
            routine: Vec<&'static str>,
        }
        let cases = [
            Case {
                name: "bring-up: the parked BMCs keep the refresh-wait share",
                unexplored: 7,
                refresh_waits: vec!["10.0.0.7", "10.0.0.8"],
                routine: vec!["10.0.0.1"],
            },
            Case {
                name: "steady state: the spare budget refreshes complete reports before the undeclared row",
                unexplored: 0,
                refresh_waits: vec!["10.0.0.7", "10.0.0.8", "10.0.0.9"],
                routine: vec![
                    "10.0.0.1",
                    "10.0.0.2",
                    "10.0.0.3",
                    "10.0.0.4",
                    "10.0.0.5",
                    "10.0.0.6",
                    "10.0.0.10",
                ],
            },
        ];
        let ips =
            |list: &[&str]| -> Vec<IpAddr> { list.iter().map(|a| a.parse().unwrap()).collect() };
        for case in cases {
            let plan = ExplorationPlan::new(
                explored
                    .iter()
                    .map(|(endpoint, iface)| (endpoint.address, iface, endpoint))
                    .collect(),
                unexplored_ifaces[..case.unexplored]
                    .iter()
                    .map(|(address, iface)| (*address, iface))
                    .collect(),
                10,
                &expected,
                1,
                &HashSet::new(),
            );
            assert_eq!(
                plan.unexplored.len(),
                case.unexplored,
                "{}: unexplored",
                case.name
            );
            assert_eq!(
                addresses(&plan.refresh_waits, |c| c.0),
                ips(&case.refresh_waits),
                "{}: refresh waits",
                case.name
            );
            assert_eq!(
                addresses(&plan.routine, |c| c.0),
                ips(&case.routine),
                "{}: routine",
                case.name
            );
            assert_eq!(
                (plan.refresh_wait_candidates, plan.routine_candidates),
                (3, 9),
                "{}: candidates",
                case.name
            );
        }
    }
}
