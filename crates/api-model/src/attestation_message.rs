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

//! A machine's attestation event message: its full attestation state, what
//! changed, and a revision.

use carbide_uuid::machine::MachineId;
use chrono::{DateTime, Utc};
use health_report::HealthProbeAlert;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::attestation::spdm::{
    AttestationStandingWaiver, SpdmAttestationStatus, SpdmCancellationTarget, SpdmFailureCategory,
    SpdmFailureReason,
};
use crate::attestation_scheduling::{AttestationScheduling, SchedulingOutcome};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttestationMessage {
    pub machine_id: MachineId,
    /// A machine that is removed and found again gets a new value, and its
    /// revision starts over.
    pub machine_created_at: DateTime<Utc>,
    /// Goes up by one with each message for the machine.
    pub revision: u64,
    pub updated_at: DateTime<Utc>,
    pub what_changed: WhatChanged,
    #[serde(flatten)]
    pub state: MachineAttestationState,
}

/// A machine's full attestation state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineAttestationState {
    pub status: SpdmAttestationStatus,
    /// Set only when `status` is `NotAttested`.
    pub not_attested_reason: Option<NotAttestedReason>,
    pub standing_waiver: Option<AttestationStandingWaiver>,
    pub scheduling_decision: Option<AttestationScheduling>,
    /// The machine's `attestation` health alerts.
    pub health_alerts: Vec<HealthProbeAlert>,
    /// One entry for each selected attester.
    pub attesters: Vec<AttesterEntry>,
}

/// The change behind a message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum WhatChanged {
    /// Scheduling created a job.
    JobStarted {
        job_id: Uuid,
    },
    /// Scheduling created no job. The scheduling decision's outcome says why.
    NotScheduled,
    /// Every attester in the job finished.
    JobFinished {
        job_id: Uuid,
    },
    JobWaived {
        job_id: Uuid,
    },
    OperatorFailed {
        job_id: Uuid,
    },
    StandingWaiverSet,
    StandingWaiverCleared,
    SpdmDisabled,
    SpdmEnabled,
    MachineRemoved,
}

/// Why a machine is not attested. The list can grow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotAttestedReason {
    MachineRemoved,
    NoDecision,
    NoProfile,
    ClassNotRecorded,
    AttestationDisabled,
    NoAttestersFound,
    PolicyMatchedNothing,
    PartiallySatisfied,
    /// A selected attester has no result.
    NoResult,
}

impl NotAttestedReason {
    /// The reason a scheduling outcome gives. `None` for the outcomes that
    /// scheduled every selected attester.
    fn from_outcome(outcome: SchedulingOutcome) -> Option<Self> {
        match outcome {
            SchedulingOutcome::Scheduled | SchedulingOutcome::AttesterOverrideScheduled => None,
            SchedulingOutcome::NoProfile => Some(Self::NoProfile),
            SchedulingOutcome::ClassNotRecorded => Some(Self::ClassNotRecorded),
            SchedulingOutcome::AttestationDisabled => Some(Self::AttestationDisabled),
            SchedulingOutcome::NoAttestersFound => Some(Self::NoAttestersFound),
            // An attester-override that matches nothing is never recorded.
            SchedulingOutcome::PolicyMatchedNothing
            | SchedulingOutcome::AttesterOverrideMatchedNothing => Some(Self::PolicyMatchedNothing),
            SchedulingOutcome::PartiallySatisfied => Some(Self::PartiallySatisfied),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttesterEntry {
    pub attester_id: String,
    pub firmware_version: Option<String>,
    /// The attester's newest result that counts. `None` when it has none.
    pub result: Option<AttesterResult>,
    /// A job newer than `result` that has not finished this attester.
    pub unfinished_job: Option<UnfinishedJob>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttesterResult {
    pub job_id: Uuid,
    pub started_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub outcome: AttesterOutcome,
    /// The operator's waive or fail request on this job.
    pub operator_request: Option<SpdmCancellationTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttesterOutcome {
    Passed,
    Failed(AttesterFailure),
    Waived,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttesterFailure {
    pub category: SpdmFailureCategory,
    pub reason: Option<SpdmFailureReason>,
    pub text: String,
    /// Set only when publishing cut `text`. Stored messages keep the full text.
    #[serde(default)]
    pub text_truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnfinishedJob {
    pub job_id: Uuid,
    pub started_at: DateTime<Utc>,
}

/// What the status of a message is worked out from.
pub struct StatusInputs<'a> {
    pub spdm_enabled: bool,
    pub machine_removed: bool,
    pub standing_waiver: bool,
    /// The outcome of the latest scheduling decision. `None` when there is none.
    pub decision: Option<SchedulingOutcome>,
    /// Why the current profile selects no attester. `None` when it selects some.
    pub empty_selection: Option<NotAttestedReason>,
    pub attesters: &'a [AttesterEntry],
}

impl StatusInputs<'_> {
    /// The first rule that matches wins.
    pub fn status(&self) -> (SpdmAttestationStatus, Option<NotAttestedReason>) {
        if !self.spdm_enabled && !self.machine_removed {
            return (SpdmAttestationStatus::SpdmDisabled, None);
        }
        if self.attesters.iter().any(|a| a.unfinished_job.is_some()) {
            return (SpdmAttestationStatus::InProgress, None);
        }

        let outcomes = || {
            self.attesters
                .iter()
                .filter_map(|a| a.result.as_ref().map(|r| &r.outcome))
        };
        if outcomes().any(|outcome| matches!(outcome, AttesterOutcome::Failed(_))) {
            let status = if self.standing_waiver {
                SpdmAttestationStatus::Waived
            } else {
                SpdmAttestationStatus::Failed
            };
            return (status, None);
        }
        if outcomes().any(|outcome| *outcome == AttesterOutcome::Waived) {
            return (SpdmAttestationStatus::Waived, None);
        }

        let not_attested = if self.machine_removed {
            Some(NotAttestedReason::MachineRemoved)
        } else {
            match self.decision {
                None => Some(NotAttestedReason::NoDecision),
                Some(outcome) => self
                    .empty_selection
                    .or(NotAttestedReason::from_outcome(outcome))
                    .or_else(|| {
                        self.attesters
                            .iter()
                            .any(|a| a.result.is_none())
                            .then_some(NotAttestedReason::NoResult)
                    }),
            }
        };
        match not_attested {
            Some(reason) => (SpdmAttestationStatus::NotAttested, Some(reason)),
            None => (SpdmAttestationStatus::Passed, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;

    fn attester(result: Option<AttesterOutcome>, unfinished: bool) -> AttesterEntry {
        let started_at = DateTime::<Utc>::UNIX_EPOCH;
        AttesterEntry {
            attester_id: "GPU_0".to_string(),
            firmware_version: None,
            result: result.map(|outcome| AttesterResult {
                job_id: Uuid::nil(),
                started_at,
                completed_at: Some(started_at),
                outcome,
                operator_request: None,
            }),
            unfinished_job: unfinished.then_some(UnfinishedJob {
                job_id: Uuid::max(),
                started_at,
            }),
        }
    }

    fn failed(category: SpdmFailureCategory) -> Option<AttesterOutcome> {
        Some(AttesterOutcome::Failed(AttesterFailure {
            category,
            reason: None,
            text: "failed".to_string(),
            text_truncated: false,
        }))
    }

    const PASSED: Option<AttesterOutcome> = Some(AttesterOutcome::Passed);
    const WAIVED: Option<AttesterOutcome> = Some(AttesterOutcome::Waived);
    const SCHEDULED: Option<SchedulingOutcome> = Some(SchedulingOutcome::Scheduled);

    struct Case {
        spdm_enabled: bool,
        machine_removed: bool,
        standing_waiver: bool,
        decision: Option<SchedulingOutcome>,
        empty_selection: Option<NotAttestedReason>,
        attesters: Vec<AttesterEntry>,
    }

    impl Case {
        fn new(decision: Option<SchedulingOutcome>, attesters: Vec<AttesterEntry>) -> Self {
            Self {
                spdm_enabled: true,
                machine_removed: false,
                standing_waiver: false,
                decision,
                empty_selection: None,
                attesters,
            }
        }
    }

    #[test]
    fn the_first_matching_status_rule_wins() {
        use NotAttestedReason as R;
        use SpdmAttestationStatus::*;
        use SpdmFailureCategory::Evidence;

        value_scenarios!(run = |case: Case| StatusInputs {
                spdm_enabled: case.spdm_enabled,
                machine_removed: case.machine_removed,
                standing_waiver: case.standing_waiver,
                decision: case.decision,
                empty_selection: case.empty_selection,
                attesters: &case.attesters,
            }
            .status();
            "SPDM disabled" {
                Case { spdm_enabled: false, ..Case::new(SCHEDULED, vec![attester(failed(Evidence), true)]) }
                    => (SpdmDisabled, None),
            }
            "a removed machine is not attested, even with SPDM disabled" {
                Case { spdm_enabled: false, machine_removed: true, ..Case::new(None, vec![]) }
                    => (NotAttested, Some(R::MachineRemoved)),
            }
            "an unfinished attempt is in progress, even over a failure" {
                Case::new(SCHEDULED, vec![attester(failed(Evidence), false), attester(None, true)])
                    => (InProgress, None),
            }
            "a failure wins over a job waiver and a decision that is not Scheduled" {
                Case::new(Some(SchedulingOutcome::PartiallySatisfied), vec![
                    attester(failed(Evidence), false),
                    attester(WAIVED, false),
                ]) => (Failed, None),
            }
            "a standing waiver covers a failure" {
                Case { standing_waiver: true, ..Case::new(SCHEDULED, vec![attester(failed(Evidence), false)]) }
                    => (Waived, None),
            }
            "a job waiver" {
                Case::new(SCHEDULED, vec![attester(WAIVED, false), attester(PASSED, false)])
                    => (Waived, None),
            }
            "a standing waiver without a failure changes nothing" {
                Case { standing_waiver: true, ..Case::new(SCHEDULED, vec![attester(PASSED, false)]) }
                    => (Passed, None),
            }
            "no decision" {
                Case::new(None, vec![]) => (NotAttested, Some(R::NoDecision)),
            }
            "a decision that is not Scheduled names its outcome" {
                Case::new(Some(SchedulingOutcome::PartiallySatisfied), vec![attester(PASSED, false)])
                    => (NotAttested, Some(R::PartiallySatisfied)),
            }
            "a Scheduled decision whose profile now selects nothing is not attested" {
                Case { empty_selection: Some(R::NoProfile), ..Case::new(SCHEDULED, vec![]) }
                    => (NotAttested, Some(R::NoProfile)),
            }
            "the current profile's reason wins over the saved decision's reason" {
                Case {
                    empty_selection: Some(R::AttestationDisabled),
                    ..Case::new(Some(SchedulingOutcome::PartiallySatisfied), vec![])
                } => (NotAttested, Some(R::AttestationDisabled)),
            }
            "an attester without a result" {
                Case::new(SCHEDULED, vec![attester(PASSED, false), attester(None, false)])
                    => (NotAttested, Some(R::NoResult)),
            }
            "every attester passed" {
                Case::new(SCHEDULED, vec![attester(PASSED, false), attester(PASSED, false)])
                    => (Passed, None),
            }
            "an attester override that scheduled counts as scheduled" {
                Case::new(Some(SchedulingOutcome::AttesterOverrideScheduled), vec![attester(PASSED, false)])
                    => (Passed, None),
            }
        );
    }
}
