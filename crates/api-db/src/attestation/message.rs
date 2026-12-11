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

use std::collections::{HashMap, HashSet};

use carbide_uuid::machine::MachineId;
use chrono::{DateTime, Utc};
use health_report::{HealthProbeAlert, HealthReport};
use model::attestation::spdm::{
    SpdmAttestationState, SpdmCancellationTarget, SpdmDeviceAttestationDetails,
};
use model::attestation_message::{
    AttestationMessage, AttesterEntry, AttesterFailure, AttesterOutcome, AttesterResult,
    MachineAttestationState, StatusInputs, UnfinishedJob, WhatChanged,
};
use sqlx::PgConnection;

use crate::DatabaseError;
use crate::attestation::health::{self, Decision, Selection};
use crate::attestation::spdm;
use crate::db_read::DbReader;

/// Builds the machine's message from what is stored about it, and stores it as
/// its last message with the next revision. Returns the stored message.
///
/// Call it in the transaction that stored `health_alerts`. Locks the machine
/// row the same way [`health::build_health_report`] does, so messages for one
/// machine are built one at a time. A `MachineRemoved` message carries no other
/// state. An `SpdmDisabled` message carries no standing waiver.
pub async fn record(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    what_changed: WhatChanged,
    health_alerts: Vec<HealthProbeAlert>,
) -> Result<AttestationMessage, DatabaseError> {
    let machine_created_at = lock_machine(txn, machine_id).await?;
    let decision = if what_changed == WhatChanged::MachineRemoved {
        None
    } else {
        health::current_decision(txn, machine_id).await?
    };
    store(
        txn,
        machine_id,
        machine_created_at,
        what_changed,
        health_alerts,
        decision,
    )
    .await
}

/// [`record`], with the decision the caller already read under the machine lock.
pub(crate) async fn record_decided(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    what_changed: WhatChanged,
    health_alerts: Vec<HealthProbeAlert>,
    decision: Option<Decision>,
) -> Result<AttestationMessage, DatabaseError> {
    let machine_created_at = lock_machine(txn, machine_id).await?;
    store(
        txn,
        machine_id,
        machine_created_at,
        what_changed,
        health_alerts,
        decision,
    )
    .await
}

async fn lock_machine(
    txn: &mut PgConnection,
    machine_id: &MachineId,
) -> Result<DateTime<Utc>, DatabaseError> {
    let query = "SELECT created FROM machines WHERE id = $1 FOR NO KEY UPDATE";
    sqlx::query_scalar(query)
        .bind(machine_id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

async fn store(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    machine_created_at: DateTime<Utc>,
    what_changed: WhatChanged,
    health_alerts: Vec<HealthProbeAlert>,
    decision: Option<Decision>,
) -> Result<AttestationMessage, DatabaseError> {
    let query = "SELECT revision FROM attestation_last_messages \
                 WHERE machine_id = $1 AND machine_created_at = $2";
    let last_revision: Option<i64> = sqlx::query_scalar(query)
        .bind(machine_id)
        .bind(machine_created_at)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let revision = last_revision.unwrap_or(0) + 1;

    let state = build_state(
        txn,
        machine_id,
        what_changed != WhatChanged::SpdmDisabled,
        what_changed == WhatChanged::MachineRemoved,
        health_alerts,
        decision,
    )
    .await?;
    let message = AttestationMessage {
        machine_id: *machine_id,
        machine_created_at,
        revision: revision.unsigned_abs(),
        updated_at: Utc::now(),
        what_changed,
        state,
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

async fn build_state(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    spdm_enabled: bool,
    machine_removed: bool,
    health_alerts: Vec<HealthProbeAlert>,
    decision: Option<Decision>,
) -> Result<MachineAttestationState, DatabaseError> {
    let standing_waiver = if spdm_enabled && !machine_removed {
        crate::machine::get_attestation_standing_waiver(&mut *txn, machine_id).await?
    } else {
        None
    };
    let (scheduling_decision, empty_selection, attesters) =
        match decision.filter(|_| !machine_removed) {
            None => (None, None, Vec::new()),
            Some(Decision {
                scheduling,
                selection: Selection::Attesters(selected),
            }) => (
                Some(scheduling),
                None,
                attester_entries(txn, machine_id, selected).await?,
            ),
            Some(Decision {
                scheduling,
                selection: Selection::Nothing(reason),
            }) => (Some(scheduling), Some(reason), Vec::new()),
        };

    let (status, not_attested_reason) = StatusInputs {
        spdm_enabled,
        machine_removed,
        standing_waiver: standing_waiver.is_some(),
        decision: scheduling_decision.as_ref().map(|s| s.decision.outcome),
        empty_selection,
        attesters: &attesters,
    }
    .status();

    Ok(MachineAttestationState {
        status,
        not_attested_reason,
        standing_waiver,
        scheduling_decision,
        health_alerts,
        attesters,
    })
}

/// The change to record for a job once every attester in it has finished:
/// `JobWaived` or `OperatorFailed` if an operator asked for it, else
/// `JobFinished`. `None` while any attester is unfinished.
pub async fn job_end(
    conn: impl DbReader<'_>,
    machine_id: &MachineId,
    job_id: &uuid::Uuid,
) -> Result<Option<WhatChanged>, DatabaseError> {
    let query = const_format::formatcp!(
        r#"
        SELECT
            COALESCE(bool_and({0}), false),
            max(CASE WHEN cancelled_at IS NOT NULL THEN COALESCE(cancellation_target, 'waive') END)
        FROM spdm_machine_devices_attestation
        WHERE machine_id = $1 AND job_id = $2
    "#,
        FINISHED
    );
    let (finished, operator_request): (bool, Option<SpdmCancellationTarget>) =
        sqlx::query_as(query)
            .bind(machine_id)
            .bind(job_id)
            .fetch_one(conn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?;

    let job_id = *job_id;
    Ok(finished.then_some(match operator_request {
        None => WhatChanged::JobFinished { job_id },
        Some(SpdmCancellationTarget::Waive) => WhatChanged::JobWaived { job_id },
        Some(SpdmCancellationTarget::Fail) => WhatChanged::OperatorFailed { job_id },
    }))
}

/// Run at startup with SPDM on. Records `SpdmEnabled` for each machine whose
/// last message is `SpdmDisabled`, and returns those machines.
pub async fn record_when_spdm_enabled(
    txn: &mut PgConnection,
) -> Result<Vec<MachineId>, DatabaseError> {
    lock_startup_check(txn).await?;

    // The lock skips a machine deleted since the query started.
    let query = "SELECT m.id FROM machines m \
                 JOIN attestation_last_messages l \
                 ON l.machine_id = m.id AND l.machine_created_at = m.created \
                 WHERE l.message->'what_changed'->>'kind' = 'SpdmDisabled' \
                 ORDER BY m.id FOR NO KEY UPDATE OF m";
    let machine_ids: Vec<MachineId> = sqlx::query_scalar(query)
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    for machine_id in &machine_ids {
        record(txn, machine_id, WhatChanged::SpdmEnabled, Vec::new()).await?;
    }
    Ok(machine_ids)
}

/// The machine's creation time and its last message, which is `None` when it
/// has none yet. `None` for a machine that does not exist.
pub async fn find_last(
    conn: impl DbReader<'_>,
    machine_id: &MachineId,
) -> Result<Option<(DateTime<Utc>, Option<AttestationMessage>)>, DatabaseError> {
    let query = "SELECT m.created, l.message FROM machines m \
                 LEFT JOIN attestation_last_messages l \
                 ON l.machine_id = m.id AND l.machine_created_at = m.created \
                 WHERE m.id = $1";
    let row: Option<(DateTime<Utc>, Option<sqlx::types::Json<AttestationMessage>>)> =
        sqlx::query_as(query)
            .bind(machine_id)
            .fetch_optional(conn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?;
    Ok(row.map(|(created, message)| (created, message.map(|m| m.0))))
}

/// Up to `limit` last messages whose revision has not been published, after
/// the message `after` names, in machine ID then machine created at order.
pub async fn find_unpublished(
    conn: impl DbReader<'_>,
    after: Option<(&MachineId, DateTime<Utc>)>,
    limit: i64,
) -> Result<Vec<AttestationMessage>, DatabaseError> {
    let query = "SELECT message FROM attestation_last_messages \
                 WHERE published_revision IS DISTINCT FROM revision \
                 AND ($1::text IS NULL OR (machine_id, machine_created_at) > ($1, $2)) \
                 ORDER BY machine_id, machine_created_at LIMIT $3";
    let messages: Vec<sqlx::types::Json<AttestationMessage>> = sqlx::query_scalar(query)
        .bind(after.map(|(machine_id, _)| machine_id))
        .bind(after.map(|(_, machine_created_at)| machine_created_at))
        .bind(limit)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(messages.into_iter().map(|m| m.0).collect())
}

/// Up to `limit` last messages of machines that still exist, after the machine
/// `after` names, in machine ID order.
pub async fn find_current(
    conn: impl DbReader<'_>,
    after: Option<&MachineId>,
    limit: i64,
) -> Result<Vec<AttestationMessage>, DatabaseError> {
    let query = "SELECT l.message FROM attestation_last_messages l \
                 JOIN machines m ON m.id = l.machine_id AND m.created = l.machine_created_at \
                 WHERE $1::text IS NULL OR l.machine_id > $1 \
                 ORDER BY l.machine_id LIMIT $2";
    let messages: Vec<sqlx::types::Json<AttestationMessage>> = sqlx::query_scalar(query)
        .bind(after)
        .bind(limit)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(messages.into_iter().map(|m| m.0).collect())
}

/// Records that `message` was published. A `MachineRemoved` message is the
/// machine's last, so its row is deleted instead. Does nothing when the row
/// has a newer revision, which is published on its own.
pub async fn mark_published(
    txn: &mut PgConnection,
    message: &AttestationMessage,
) -> Result<(), DatabaseError> {
    let query = if message.what_changed == WhatChanged::MachineRemoved {
        "DELETE FROM attestation_last_messages \
         WHERE machine_id = $1 AND machine_created_at = $2 AND revision = $3"
    } else {
        "UPDATE attestation_last_messages SET published_revision = $3 \
         WHERE machine_id = $1 AND machine_created_at = $2 AND revision = $3"
    };
    sqlx::query(query)
        .bind(message.machine_id)
        .bind(message.machine_created_at)
        .bind(i64::try_from(message.revision).map_err(|e| DatabaseError::internal(e.to_string()))?)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// Builds the machine's state from what is stored about it, without storing
/// it, for a machine that has no message yet.
pub async fn current_state(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    spdm_enabled: bool,
) -> Result<MachineAttestationState, DatabaseError> {
    let query = "SELECT health_reports->'merges'->'attestation' FROM machines WHERE id = $1";
    let report: Option<sqlx::types::Json<HealthReport>> = sqlx::query_scalar(query)
        .bind(machine_id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let health_alerts = report.map(|report| report.0.alerts).unwrap_or_default();
    let decision = health::current_decision(txn, machine_id).await?;
    build_state(
        txn,
        machine_id,
        spdm_enabled,
        false,
        health_alerts,
        decision,
    )
    .await
}

/// Held by the startup checks with SPDM off and on, so API replicas that start
/// together do not both run them.
pub(crate) async fn lock_startup_check(txn: &mut PgConnection) -> Result<(), DatabaseError> {
    let query = "SELECT pg_advisory_xact_lock(hashtextextended('attestation:startup_check', 0))";
    sqlx::query(query)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// A job row that has finished: passed, failed, or waived, and no longer
/// holding an evidence collection claim.
const FINISHED: &str = r#"(NOT evidence_collection_locked
    AND COALESCE(state IN ('"Passed"'::jsonb, '"Cancelled"'::jsonb, '"Waived"'::jsonb) OR state ? 'Failed', false))"#;

/// One entry for each attester the decision selects, ordered by attester ID.
async fn attester_entries(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    selected: HashSet<String>,
) -> Result<Vec<AttesterEntry>, DatabaseError> {
    let mut selected: Vec<String> = selected.into_iter().collect();
    selected.sort();

    // Older versions recorded an unsupported firmware version as Passed, with no evidence.
    let query = r#"
        SELECT device_id, job_id
        FROM spdm_machine_devices_attestation
        WHERE machine_id = $1 AND state = '"Passed"'::jsonb AND evidence IS NULL
    "#;
    let unverified_passes: HashSet<(String, uuid::Uuid)> = sqlx::query_as(query)
        .bind(machine_id)
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?
        .into_iter()
        .collect();
    let mut results: HashMap<String, AttesterResult> =
        spdm::get_newest_finished_attestations_for_machine_id(&mut *txn, machine_id)
            .await?
            .into_iter()
            .map(|details| (details.device_id.clone(), attester_result(details)))
            .filter(|(device_id, result)| {
                !(matches!(result.outcome, AttesterOutcome::Passed)
                    && unverified_passes.contains(&(device_id.clone(), result.job_id)))
            })
            .collect();

    let query = const_format::formatcp!(
        r#"
        SELECT DISTINCT ON (device_id) device_id, job_id, started_at
        FROM spdm_machine_devices_attestation
        WHERE machine_id = $1 AND NOT {0}
        ORDER BY device_id, started_at DESC, job_id DESC
    "#,
        FINISHED
    );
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
                result.as_ref().is_none_or(|result| {
                    (job.started_at, job.job_id) > (result.started_at, result.job_id)
                })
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
            text_truncated: false,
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
    use model::attestation_message::NotAttestedReason;
    use model::attestation_scheduling::{
        AttestationScheduling, SchedulingDecision, SchedulingOutcome,
    };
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
    /// A `Passed` row has evidence, as a verified pass does.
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
              completed_at, evidence) \
             VALUES ($1, $2, $3, $4, $5, jsonb_build_object('firmware_version', $6::text), $7, $8, $9, \
              CASE WHEN $4 = '\"Passed\"'::jsonb THEN '{}'::jsonb END)",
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

        let what_changed = WhatChanged::NotScheduled;
        let message = record(txn.as_mut(), &machine_id, what_changed.clone(), Vec::new()).await?;

        let result = |job_id, outcome| AttesterResult {
            job_id,
            started_at: at(0),
            completed_at: Some(at(0)),
            outcome,
            operator_request: None,
        };
        assert_eq!(
            message.state.attesters,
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
                            text_truncated: false,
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
        assert_eq!(message.state.status, SpdmAttestationStatus::InProgress);
        assert_eq!(message.revision, 1);

        let next = record(txn.as_mut(), &machine_id, what_changed, Vec::new()).await?;
        assert_eq!(next.revision, 2, "the stored revision goes up by one");

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn a_pass_without_evidence_is_no_result(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut()).await?;
        insert_job(
            txn.as_mut(),
            &machine_id,
            "GPU_0",
            SpdmAttestationState::Passed,
            at(0),
            "1.0",
        )
        .await?;
        sqlx::query("UPDATE spdm_machine_devices_attestation SET evidence = NULL")
            .execute(txn.as_mut())
            .await?;
        schedule_override(txn.as_mut(), &machine_id, &["GPU_0"]).await?;

        let message = record(
            txn.as_mut(),
            &machine_id,
            WhatChanged::NotScheduled,
            Vec::new(),
        )
        .await?;
        assert_eq!(
            (
                message.state.status,
                message.state.not_attested_reason,
                message.state.attesters
            ),
            (
                SpdmAttestationStatus::NotAttested,
                Some(NotAttestedReason::NoResult),
                vec![AttesterEntry {
                    attester_id: "GPU_0".to_string(),
                    firmware_version: Some("1.0".to_string()),
                    result: None,
                    unfinished_job: None,
                }]
            ),
            "a pass recorded without evidence was never verified"
        );

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn a_scheduled_decision_whose_profile_is_gone_is_not_attested(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut()).await?;
        insert_job(
            txn.as_mut(),
            &machine_id,
            "GPU_0",
            SpdmAttestationState::Passed,
            at(0),
            "1.0",
        )
        .await?;
        crate::machine::set_attestation_scheduling(
            txn.as_mut(),
            &machine_id,
            &AttestationScheduling {
                decision: SchedulingDecision {
                    outcome: SchedulingOutcome::Scheduled,
                    hardware_class: Some("nvidia_dgx-h100".to_string()),
                    used_any_fallback: false,
                    profile_version: None,
                },
                unsatisfied: None,
                attester_override: None,
                job_id: None,
            },
        )
        .await?;

        let message = record(
            txn.as_mut(),
            &machine_id,
            WhatChanged::StandingWaiverCleared,
            Vec::new(),
        )
        .await?;
        assert_eq!(
            (
                message.state.status,
                message.state.not_attested_reason,
                message.state.attesters
            ),
            (
                SpdmAttestationStatus::NotAttested,
                Some(NotAttestedReason::NoProfile),
                Vec::new()
            ),
            "no profile selects GPU_0 any more, so its pass does not count"
        );

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn a_continuing_alert_keeps_its_start_time_in_messages(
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

        let mut started = Vec::new();
        for what_changed in [
            WhatChanged::NotScheduled,
            WhatChanged::StandingWaiverCleared,
        ] {
            health::update_and_record(&mut txn, &machine_id, Some(what_changed)).await?;
            let (_, message) = find_last(txn.as_mut(), &machine_id).await?.unwrap();
            let alerts = message.unwrap().state.health_alerts;
            assert_eq!(alerts.len(), 1);
            started.push(alerts[0].in_alert_since);
        }
        assert_eq!(
            started[0], started[1],
            "the second message keeps the first start time"
        );

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn a_job_ends_when_its_last_attester_finishes(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut()).await?;
        let job_id = insert_job(
            txn.as_mut(),
            &machine_id,
            "GPU_0",
            SpdmAttestationState::Passed,
            at(0),
            "1.0",
        )
        .await?;
        let gpu_1_job = insert_job(
            txn.as_mut(),
            &machine_id,
            "GPU_1",
            SpdmAttestationState::FetchMetadata,
            at(0),
            "1.0",
        )
        .await?;
        sqlx::query("UPDATE spdm_machine_devices_attestation SET job_id = $1 WHERE job_id = $2")
            .bind(job_id)
            .bind(gpu_1_job)
            .execute(txn.as_mut())
            .await?;
        assert_eq!(
            job_end(txn.as_mut(), &machine_id, &job_id).await?,
            None,
            "GPU_1 is unfinished"
        );

        sqlx::query(
            "UPDATE spdm_machine_devices_attestation SET state = $1 WHERE device_id = 'GPU_1'",
        )
        .bind(sqlx::types::Json(SpdmAttestationState::Passed))
        .execute(txn.as_mut())
        .await?;
        for (target, expected) in [
            (None, WhatChanged::JobFinished { job_id }),
            (Some("waive"), WhatChanged::JobWaived { job_id }),
            (Some("fail"), WhatChanged::OperatorFailed { job_id }),
        ] {
            sqlx::query(
                "UPDATE spdm_machine_devices_attestation SET cancellation_target = $1, \
                 cancelled_at = CASE WHEN $1::text IS NULL THEN NULL ELSE now() END",
            )
            .bind(target)
            .execute(txn.as_mut())
            .await?;
            assert_eq!(
                job_end(txn.as_mut(), &machine_id, &job_id).await?,
                Some(expected),
                "{target:?}"
            );
        }

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn startup_checks_record_spdm_disabled_then_spdm_enabled_once(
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

        async fn last(
            txn: &mut PgConnection,
            machine_id: &MachineId,
        ) -> Result<AttestationMessage, sqlx::Error> {
            let message: sqlx::types::Json<AttestationMessage> = sqlx::query_scalar(
                "SELECT message FROM attestation_last_messages WHERE machine_id = $1",
            )
            .bind(machine_id)
            .fetch_one(txn)
            .await?;
            Ok(message.0)
        }

        assert_eq!(
            health::clear_when_spdm_disabled(txn.as_mut()).await?,
            vec![machine_id]
        );
        let disabled = last(txn.as_mut(), &machine_id).await?;
        assert_eq!(
            (
                disabled.revision,
                disabled.what_changed,
                disabled.state.attesters.len()
            ),
            (1, WhatChanged::SpdmDisabled, 1),
            "the final message keeps the result that is then deleted"
        );
        assert!(
            health::clear_when_spdm_disabled(txn.as_mut())
                .await?
                .is_empty()
        );

        assert_eq!(
            record_when_spdm_enabled(txn.as_mut()).await?,
            vec![machine_id]
        );
        let enabled = last(txn.as_mut(), &machine_id).await?;
        assert_eq!(
            (
                enabled.revision,
                enabled.what_changed,
                enabled.state.status,
                enabled.state.not_attested_reason
            ),
            (
                2,
                WhatChanged::SpdmEnabled,
                SpdmAttestationStatus::NotAttested,
                Some(NotAttestedReason::NoDecision)
            )
        );
        assert!(record_when_spdm_enabled(txn.as_mut()).await?.is_empty());

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn disabling_spdm_with_nothing_to_clear_records_spdm_disabled_once(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut()).await?;
        record(
            txn.as_mut(),
            &machine_id,
            WhatChanged::SpdmEnabled,
            Vec::new(),
        )
        .await?;

        for startup in ["first", "second"] {
            health::clear_when_spdm_disabled(txn.as_mut()).await?;
            let (_, message) = find_last(txn.as_mut(), &machine_id).await?.unwrap();
            let message = message.unwrap();
            assert_eq!(
                (message.revision, message.what_changed),
                (2, WhatChanged::SpdmDisabled),
                "{startup} startup with SPDM off"
            );
        }

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn an_unfinished_job_started_with_a_result_wins_by_job_id(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut()).await?;
        for (state, job_id) in [
            (SpdmAttestationState::Passed, Uuid::nil()),
            (SpdmAttestationState::FetchMetadata, Uuid::max()),
        ] {
            let inserted =
                insert_job(txn.as_mut(), &machine_id, "GPU_0", state, at(0), "1.0").await?;
            sqlx::query(
                "UPDATE spdm_machine_devices_attestation SET job_id = $1 WHERE job_id = $2",
            )
            .bind(job_id)
            .bind(inserted)
            .execute(txn.as_mut())
            .await?;
        }
        schedule_override(txn.as_mut(), &machine_id, &["GPU_0"]).await?;

        let message = record(
            txn.as_mut(),
            &machine_id,
            WhatChanged::NotScheduled,
            Vec::new(),
        )
        .await?;
        assert_eq!(
            (
                message.state.status,
                message.state.attesters[0]
                    .unfinished_job
                    .as_ref()
                    .map(|job| job.job_id)
            ),
            (SpdmAttestationStatus::InProgress, Some(Uuid::max())),
            "the higher job ID is newer when both started at once"
        );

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
                None,
                true,
                true,
            ),
            (
                WhatChanged::SpdmDisabled,
                SpdmAttestationStatus::SpdmDisabled,
                None,
                false,
                true,
            ),
            (
                WhatChanged::MachineRemoved,
                SpdmAttestationStatus::NotAttested,
                Some(NotAttestedReason::MachineRemoved),
                false,
                false,
            ),
        ];
        for (revision, (what_changed, status, not_attested_reason, has_waiver, has_results)) in
            (1..).zip(cases)
        {
            let message =
                record(txn.as_mut(), &machine_id, what_changed.clone(), Vec::new()).await?;
            assert_eq!(
                (
                    message.revision,
                    message.state.status,
                    message.state.not_attested_reason,
                    message.state.standing_waiver.is_some(),
                    message.state.scheduling_decision.is_some(),
                    message.state.attesters.len(),
                ),
                (
                    revision,
                    status,
                    not_attested_reason,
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

    #[crate::sqlx_test]
    async fn published_revisions(pool: sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut()).await?;
        fn revisions(messages: Vec<AttestationMessage>) -> Vec<u64> {
            messages.into_iter().map(|m| m.revision).collect()
        }

        let first = record(
            txn.as_mut(),
            &machine_id,
            WhatChanged::SpdmEnabled,
            Vec::new(),
        )
        .await?;
        let created_at = first.machine_created_at;
        let second = record(
            txn.as_mut(),
            &machine_id,
            WhatChanged::SpdmEnabled,
            Vec::new(),
        )
        .await?;
        mark_published(txn.as_mut(), &first).await?;
        assert_eq!(
            revisions(find_unpublished(txn.as_mut(), None, 10).await?),
            vec![2],
            "publishing an older revision leaves the newer one unpublished"
        );
        assert!(
            find_unpublished(txn.as_mut(), Some((&machine_id, created_at)), 10)
                .await?
                .is_empty()
        );
        mark_published(txn.as_mut(), &second).await?;
        assert!(find_unpublished(txn.as_mut(), None, 10).await?.is_empty());
        assert_eq!(
            revisions(find_current(txn.as_mut(), None, 10).await?),
            vec![2]
        );
        assert!(
            find_current(txn.as_mut(), Some(&machine_id), 10)
                .await?
                .is_empty()
        );

        let removed = record(
            txn.as_mut(),
            &machine_id,
            WhatChanged::MachineRemoved,
            Vec::new(),
        )
        .await?;
        assert_eq!(
            revisions(find_unpublished(txn.as_mut(), None, 10).await?),
            vec![3]
        );
        mark_published(txn.as_mut(), &removed).await?;
        assert!(
            find_last(txn.as_mut(), &machine_id)
                .await?
                .unwrap()
                .1
                .is_none(),
            "publishing a removal deletes the last message"
        );

        txn.rollback().await?;
        Ok(())
    }
}
