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

//! Builds and stores each machine's last attestation event message.

use std::collections::HashMap;

use carbide_uuid::machine::MachineId;
use chrono::{DateTime, Utc};
use health_report::HealthProbeAlert;
use model::attestation::spdm::{
    SpdmAttestationState, SpdmCancellationTarget, SpdmDeviceAttestationDetails,
};
use model::attestation_message::{
    AttestationMessage, AttesterEntry, AttesterFailure, AttesterOutcome, AttesterResult,
    StatusInputs, UnfinishedJob, WhatChanged,
};
use model::attestation_scheduling::AttestationScheduling;
use sqlx::PgConnection;

use crate::DatabaseError;
use crate::attestation::{health, spdm};

/// Builds the machine's message from what is stored about it, and stores it as
/// its last message with the next revision. Returns the stored message.
///
/// Call it in the transaction that stored `health_alerts`, after
/// [`health::build_health_report`] locked the machine row. A `MachineRemoved`
/// message carries no other state. An `SpdmDisabled` message carries no
/// standing waiver.
pub async fn record(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    what_changed: WhatChanged,
    health_alerts: Vec<HealthProbeAlert>,
) -> Result<AttestationMessage, DatabaseError> {
    let query = "SELECT created FROM machines WHERE id = $1";
    let machine_created_at: DateTime<Utc> = sqlx::query_scalar(query)
        .bind(machine_id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    let query = "SELECT revision FROM attestation_last_messages \
                 WHERE machine_id = $1 AND machine_created_at = $2";
    let last_revision: Option<i64> = sqlx::query_scalar(query)
        .bind(machine_id)
        .bind(machine_created_at)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let revision = last_revision.unwrap_or(0) + 1;

    let machine_removed = what_changed == WhatChanged::MachineRemoved;
    let spdm_enabled = what_changed != WhatChanged::SpdmDisabled;
    let (standing_waiver, scheduling_decision, attesters) = if machine_removed {
        (None, None, Vec::new())
    } else {
        let scheduling = crate::machine::get_attestation_scheduling(&mut *txn, machine_id).await?;
        let standing_waiver = if spdm_enabled {
            crate::machine::get_attestation_standing_waiver(&mut *txn, machine_id).await?
        } else {
            None
        };
        let attesters = match &scheduling {
            Some(scheduling) => attester_entries(txn, machine_id, scheduling).await?,
            None => Vec::new(),
        };
        (standing_waiver, scheduling, attesters)
    };

    let (status, status_reason) = StatusInputs {
        spdm_enabled,
        machine_removed,
        standing_waiver: standing_waiver.is_some(),
        decision: scheduling_decision.as_ref().map(|s| s.decision.outcome),
        attesters: &attesters,
    }
    .status();

    let message = AttestationMessage {
        machine_id: *machine_id,
        machine_created_at,
        revision: revision.unsigned_abs(),
        updated_at: Utc::now(),
        what_changed,
        status,
        status_reason,
        standing_waiver,
        scheduling_decision,
        health_alerts,
        attesters,
    };

    let query = "INSERT INTO attestation_last_messages \
                 (machine_id, machine_created_at, revision, message) VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (machine_id, machine_created_at) \
                 DO UPDATE SET revision = EXCLUDED.revision, message = EXCLUDED.message";
    sqlx::query(query)
        .bind(machine_id)
        .bind(machine_created_at)
        .bind(revision)
        .bind(sqlx::types::Json(&message))
        .execute(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(message)
}

/// One entry for each attester the decision selects, ordered by attester ID.
async fn attester_entries(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    scheduling: &AttestationScheduling,
) -> Result<Vec<AttesterEntry>, DatabaseError> {
    let mut selected: Vec<String> = health::selected_attesters(&mut *txn, machine_id, scheduling)
        .await?
        .into_iter()
        .collect();
    selected.sort();

    let mut results: HashMap<String, AttesterResult> =
        spdm::get_newest_finished_attestations_for_machine_id(&mut *txn, machine_id)
            .await?
            .into_iter()
            .map(|details| (details.device_id.clone(), attester_result(details)))
            .collect();

    let query = r#"
        SELECT DISTINCT ON (device_id) device_id, job_id, started_at
        FROM spdm_machine_devices_attestation
        WHERE machine_id = $1
            AND (evidence_collection_locked
                OR NOT COALESCE(state IN ('"Passed"'::jsonb, '"Cancelled"'::jsonb, '"Waived"'::jsonb) OR state ? 'Failed', false))
        ORDER BY device_id, started_at DESC, job_id DESC
    "#;
    let mut unfinished: HashMap<String, UnfinishedJob> = sqlx::query_as::<
        _,
        (String, uuid::Uuid, DateTime<Utc>),
    >(query)
    .bind(machine_id)
    .fetch_all(&mut *txn)
    .await
    .map_err(|e| DatabaseError::query(query, e))?
    .into_iter()
    .map(|(device_id, job_id, started_at)| (device_id, UnfinishedJob { job_id, started_at }))
    .collect();

    let query = r#"
        SELECT DISTINCT ON (device_id) device_id, metadata->>'firmware_version'
        FROM spdm_machine_devices_attestation
        WHERE machine_id = $1 AND metadata->>'firmware_version' IS NOT NULL
        ORDER BY device_id, started_at DESC, job_id DESC
    "#;
    let mut firmware_versions: HashMap<String, String> = sqlx::query_as(query)
        .bind(machine_id)
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?
        .into_iter()
        .collect();

    Ok(selected
        .into_iter()
        .map(|attester_id| {
            let result = results.remove(&attester_id);
            let unfinished_job = unfinished.remove(&attester_id).filter(|job| {
                result
                    .as_ref()
                    .is_none_or(|result| job.started_at > result.started_at)
            });
            AttesterEntry {
                firmware_version: firmware_versions.remove(&attester_id),
                attester_id,
                result,
                unfinished_job,
            }
        })
        .collect())
}

fn attester_result(details: SpdmDeviceAttestationDetails) -> AttesterResult {
    let outcome = match details.failure() {
        Some(failure) => AttesterOutcome::Failed(AttesterFailure {
            category: failure.category(),
            reason: failure.reason,
            text: failure.text.clone(),
        }),
        None if details.state == SpdmAttestationState::Waived
            || details.cancellation_target == Some(SpdmCancellationTarget::Waive) =>
        {
            AttesterOutcome::Waived
        }
        None => AttesterOutcome::Passed,
    };
    AttesterResult {
        job_id: details.job_id,
        started_at: details.started_at,
        completed_at: details.completed_at,
        outcome,
        operator_request: details.cancellation_target,
    }
}

#[cfg(test)]
mod tests {
    use carbide_uuid::machine::{MachineIdSource, MachineType};
    use model::attestation::spdm::{
        SpdmAttestationStatus, SpdmFailure, SpdmFailureCategory, SpdmFailureReason,
    };
    use model::attestation_message::StatusReason;
    use model::attestation_scheduling::{SchedulingDecision, SchedulingOutcome};
    use uuid::Uuid;

    use super::*;
    use crate::TransactionVending as _;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_760_000_000 + seconds, 0).unwrap()
    }

    async fn insert_machine(txn: &mut PgConnection) -> Result<MachineId, sqlx::Error> {
        let machine_id = MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [7; 32],
            MachineType::Host,
        );
        sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
            .bind(machine_id)
            .execute(txn)
            .await?;
        Ok(machine_id)
    }

    /// Inserts one attester's job row. A terminal state completes when it starts.
    async fn insert_job(
        txn: &mut PgConnection,
        machine_id: &MachineId,
        device_id: &str,
        state: SpdmAttestationState,
        started_at: DateTime<Utc>,
        firmware_version: &str,
    ) -> Result<Uuid, sqlx::Error> {
        let job_id = Uuid::new_v4();
        let completed_at = state.is_terminal().then_some(started_at);
        sqlx::query(
            "INSERT INTO spdm_machine_devices_attestation \
             (machine_id, device_id, nonce, state, failure_reason, metadata, job_id, started_at, \
              completed_at) \
             VALUES ($1, $2, $3, $4, $5, jsonb_build_object('firmware_version', $6::text), $7, $8, $9)",
        )
        .bind(machine_id)
        .bind(device_id)
        .bind(Uuid::new_v4())
        .bind(sqlx::types::Json(&state))
        .bind(state.failure_reason().map(<&'static str>::from))
        .bind(firmware_version)
        .bind(job_id)
        .bind(started_at)
        .bind(completed_at)
        .execute(txn)
        .await?;
        Ok(job_id)
    }

    async fn schedule_override(
        txn: &mut PgConnection,
        machine_id: &MachineId,
        attester_ids: &[&str],
    ) -> Result<(), DatabaseError> {
        crate::machine::set_attestation_scheduling(
            txn,
            machine_id,
            &AttestationScheduling {
                decision: SchedulingDecision {
                    outcome: SchedulingOutcome::Scheduled,
                    hardware_class: None,
                    used_any_fallback: false,
                    profile_version: None,
                },
                unsatisfied: None,
                attester_override: Some(attester_ids.iter().map(|id| id.to_string()).collect()),
                job_id: None,
            },
        )
        .await
    }

    fn failed(text: &str) -> SpdmAttestationState {
        SpdmAttestationState::Failed(SpdmFailure::new(
            SpdmFailureReason::VerifierRejectedEvidence,
            text,
        ))
    }

    #[crate::sqlx_test]
    async fn a_message_has_each_selected_attesters_newest_result_and_newer_unfinished_job(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut()).await?;
        let gpu_0_job = insert_job(
            txn.as_mut(),
            &machine_id,
            "GPU_0",
            failed("bad"),
            at(0),
            "1.0",
        )
        .await?;
        let gpu_1_job = insert_job(
            txn.as_mut(),
            &machine_id,
            "GPU_1",
            SpdmAttestationState::Passed,
            at(0),
            "1.0",
        )
        .await?;
        let gpu_1_unfinished = insert_job(
            txn.as_mut(),
            &machine_id,
            "GPU_1",
            SpdmAttestationState::FetchMetadata,
            at(60),
            "2.0",
        )
        .await?;
        insert_job(
            txn.as_mut(),
            &machine_id,
            "GPU_2",
            failed("not selected"),
            at(0),
            "1.0",
        )
        .await?;
        schedule_override(txn.as_mut(), &machine_id, &["GPU_1", "GPU_0"]).await?;

        let what_changed = WhatChanged::DecisionRecorded { job_id: None };
        let message = record(txn.as_mut(), &machine_id, what_changed.clone(), Vec::new()).await?;

        let result = |job_id, outcome| AttesterResult {
            job_id,
            started_at: at(0),
            completed_at: Some(at(0)),
            outcome,
            operator_request: None,
        };
        assert_eq!(
            message.attesters,
            vec![
                AttesterEntry {
                    attester_id: "GPU_0".to_string(),
                    firmware_version: Some("1.0".to_string()),
                    result: Some(result(
                        gpu_0_job,
                        AttesterOutcome::Failed(AttesterFailure {
                            category: SpdmFailureCategory::Evidence,
                            reason: Some(SpdmFailureReason::VerifierRejectedEvidence),
                            text: "bad".to_string(),
                        })
                    )),
                    unfinished_job: None,
                },
                AttesterEntry {
                    attester_id: "GPU_1".to_string(),
                    firmware_version: Some("2.0".to_string()),
                    result: Some(result(gpu_1_job, AttesterOutcome::Passed)),
                    unfinished_job: Some(UnfinishedJob {
                        job_id: gpu_1_unfinished,
                        started_at: at(60),
                    }),
                },
            ],
            "GPU_2 is not selected, and GPU_1 keeps its result while it is attested again"
        );
        assert_eq!(message.status, SpdmAttestationStatus::InProgress);
        assert_eq!(message.revision, 1);

        let next = record(txn.as_mut(), &machine_id, what_changed, Vec::new()).await?;
        assert_eq!(next.revision, 2, "the stored revision goes up by one");

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn spdm_disabled_and_removal_messages_leave_out_state(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut()).await?;
        insert_job(
            txn.as_mut(),
            &machine_id,
            "GPU_0",
            failed("bad"),
            at(0),
            "1.0",
        )
        .await?;
        schedule_override(txn.as_mut(), &machine_id, &["GPU_0"]).await?;
        crate::machine::set_attestation_standing_waiver(
            txn.as_mut(),
            &machine_id,
            "admin",
            "known",
        )
        .await?;

        // Each case records the next message for the same machine.
        let cases = [
            (
                WhatChanged::StandingWaiverSet,
                SpdmAttestationStatus::Waived,
                vec![StatusReason::StandingWaiver],
                true,
                true,
            ),
            (
                WhatChanged::SpdmDisabled,
                SpdmAttestationStatus::SpdmDisabled,
                vec![],
                false,
                true,
            ),
            (
                WhatChanged::MachineRemoved,
                SpdmAttestationStatus::NotAttested,
                vec![StatusReason::MachineRemoved],
                false,
                false,
            ),
        ];
        for (revision, (what_changed, status, status_reason, has_waiver, has_results)) in
            (1..).zip(cases)
        {
            let message =
                record(txn.as_mut(), &machine_id, what_changed.clone(), Vec::new()).await?;
            assert_eq!(
                (
                    message.revision,
                    message.status,
                    message.status_reason,
                    message.standing_waiver.is_some(),
                    message.scheduling_decision.is_some(),
                    message.attesters.len(),
                ),
                (
                    revision,
                    status,
                    status_reason,
                    has_waiver,
                    has_results,
                    usize::from(has_results)
                ),
                "{what_changed:?}"
            );
        }

        txn.rollback().await?;
        Ok(())
    }
}
