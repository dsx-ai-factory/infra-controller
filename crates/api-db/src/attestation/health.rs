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

//! Builds the `attestation` health source from what is stored about a machine.

use std::collections::HashSet;

use carbide_uuid::machine::MachineId;
use health_report::{HealthProbeAlert, HealthReport};
use model::attestation::profile::{ProfileResolution, SelectionOutcome};
use model::attestation_message::{NotAttestedReason, WhatChanged};
use model::attestation_scheduling::AttestationScheduling;
use sqlx::PgConnection;

use crate::attestation::{message, spdm};
use crate::{DatabaseError, Transaction};

/// Builds the complete alert list for one machine's `attestation` source.
///
/// The list is the coverage alert the stored scheduling decision calls for,
/// plus one failure alert for each selected attester whose newest finished
/// result counts as a failure, which an operator waiver suppresses and an
/// operator failure creates. Under a standing waiver, each failure alert names
/// the waiver and does not prevent allocations. Callers store it with
/// [`crate::machine::update_attestation_health_report`], which deletes the
/// source when the list comes out empty.
///
/// The list is built in full every time, so it does not matter which caller
/// built the stored one or when. Locks the machine row until the caller's
/// transaction ends, so the caller must store the result in that transaction.
///
/// A project transaction is required; a bare connection is rejected:
///
/// ```compile_fail
/// use carbide_uuid::machine::MachineId;
///
/// async fn rebuild(connection: &mut sqlx::PgConnection, machine_id: &MachineId) {
///     db::attestation::health::build_health_report(connection, machine_id).await.unwrap();
/// }
/// ```
pub async fn build_health_report(
    txn: &mut Transaction<'_>,
    machine_id: &MachineId,
) -> Result<HealthReport, DatabaseError> {
    lock_machine(txn, machine_id).await?;
    let decision = current_decision(txn, machine_id).await?;
    report_for(txn, machine_id, decision.as_ref()).await
}

/// Rebuilds and stores the machine's `attestation` health report and, with
/// `what_changed`, records its message from the stored alerts. Both use one
/// read of the decision and its selection, so they cannot disagree.
pub async fn update_and_record(
    txn: &mut Transaction<'_>,
    machine_id: &MachineId,
    what_changed: Option<WhatChanged>,
) -> Result<(), DatabaseError> {
    lock_machine(txn, machine_id).await?;
    let decision = current_decision(txn, machine_id).await?;
    let report = report_for(txn, machine_id, decision.as_ref()).await?;
    let alerts = crate::machine::update_attestation_health_report(txn, machine_id, &report).await?;
    if let Some(what_changed) = what_changed {
        message::record_decided(txn, machine_id, what_changed, alerts, decision).await?;
    }
    Ok(())
}

/// [`update_and_record`] after an attester of `job_id` finished, recording the
/// job's end once none of its attesters is unfinished.
pub async fn update_and_record_job_end(
    txn: &mut Transaction<'_>,
    machine_id: &MachineId,
    job_id: &uuid::Uuid,
) -> Result<(), DatabaseError> {
    // Check under the machine lock. Without it, two attesters finishing at once
    // can each see the other unfinished, and neither records the job's end.
    lock_machine(txn, machine_id).await?;
    let what_changed = message::job_end(&mut *txn, machine_id, job_id).await?;
    update_and_record(txn, machine_id, what_changed).await
}

async fn lock_machine(txn: &mut PgConnection, machine_id: &MachineId) -> Result<(), DatabaseError> {
    // Serialize rebuilds per machine. The reads below take no lock of their own,
    // so under READ COMMITTED two devices finishing at once would each build a
    // list from a snapshot missing the other's result, and the second store
    // would drop the first one's alert. Holding the parent row makes the second
    // rebuild wait and then read the first one's committed result.
    //
    // The mode has to be `FOR NO KEY UPDATE`. A caller that inserted a device
    // row can already hold a key share of the machine row through its foreign
    // key. `FOR UPDATE` conflicts with that share, so two
    // devices of one machine finishing together each waited for the other's
    // share to be released, and deadlocked. This mode does not conflict with
    // it, and still conflicts with itself and with `FOR UPDATE`, which is what
    // serializes the rebuilds against each other and against scheduling.
    let lock = "SELECT 1 FROM machines WHERE id = $1 FOR NO KEY UPDATE";
    sqlx::query(lock)
        .bind(machine_id)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(lock, e))?;
    Ok(())
}

/// The machine's latest scheduling decision and what it selects now.
pub(crate) struct Decision {
    pub scheduling: AttestationScheduling,
    pub selection: Selection,
}

/// What a decision selects now.
pub(crate) enum Selection {
    Attesters(HashSet<String>),
    /// The current profile selects no attester, for this reason.
    Nothing(NotAttestedReason),
}

impl Selection {
    fn contains(&self, attester_id: &str) -> bool {
        match self {
            Self::Attesters(attesters) => attesters.contains(attester_id),
            Self::Nothing(_) => false,
        }
    }
}

/// `None` when the machine has never been scheduled.
pub(crate) async fn current_decision(
    txn: &mut PgConnection,
    machine_id: &MachineId,
) -> Result<Option<Decision>, DatabaseError> {
    let Some(scheduling) =
        crate::machine::get_attestation_scheduling(&mut *txn, machine_id).await?
    else {
        return Ok(None);
    };
    let selection = selected_attesters(&mut *txn, machine_id, &scheduling).await?;
    Ok(Some(Decision {
        scheduling,
        selection,
    }))
}

async fn report_for(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    decision: Option<&Decision>,
) -> Result<HealthReport, DatabaseError> {
    let mut report = HealthReport::empty(HealthReport::ATTESTATION_SOURCE.to_string());

    // A machine that has never been scheduled has nothing to report.
    let Some(Decision {
        scheduling,
        selection: selected,
    }) = decision
    else {
        return Ok(report);
    };
    report.alerts.extend(scheduling.coverage_alert());

    let waiver = crate::machine::get_attestation_standing_waiver(&mut *txn, machine_id).await?;
    let newest = spdm::get_newest_finished_attestations_for_machine_id(txn, machine_id).await?;
    report.alerts.extend(newest.iter().filter_map(|details| {
        let failure = details.failure()?;
        selected.contains(&details.device_id).then(|| {
            let mut message = failure.alert_message(details.job_id);
            if let Some(waiver) = &waiver {
                message.push_str(&waiver.alert_suffix());
            }
            let mut alert =
                HealthProbeAlert::spdm_attestation_failed(details.device_id.clone(), message);
            if waiver.is_some() {
                alert.classifications.clear();
            }
            alert
        })
    }));

    Ok(report)
}

/// Returns the attesters the machine's latest decision selects, out of those it
/// has attestation records for.
///
/// Resolving the profile again is what lets a profile change drop an attester
/// out of the report. A class or profile that has gone away since scheduling
/// ran selects no attester.
///
/// The profile is applied to the attesters with results rather than to what
/// the BMC reported last, whatever the stored outcome. An attester the BMC
/// stops reporting keeps its failure, so a BMC that reports nothing cannot
/// reopen allocation.
async fn selected_attesters(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    scheduling: &AttestationScheduling,
) -> Result<Selection, DatabaseError> {
    // An override replaced the profile for the attempt that recorded it, so
    // what it selected stays in scope until a later decision replaces the
    // record, exactly as a profile's selection does. Only an override that
    // selected something is recorded, so there is no empty one to ignore.
    if let Some(overridden) = &scheduling.attester_override {
        return Ok(Selection::Attesters(overridden.iter().cloned().collect()));
    }

    let profile = match crate::attestation_profile::resolve(
        &mut *txn,
        scheduling.decision.hardware_class.as_deref(),
    )
    .await?
    {
        ProfileResolution::Resolved { profile, .. } => profile,
        ProfileResolution::ClassNotRecorded => {
            return Ok(Selection::Nothing(NotAttestedReason::ClassNotRecorded));
        }
        ProfileResolution::NoProfile => {
            return Ok(Selection::Nothing(NotAttestedReason::NoProfile));
        }
    };

    let device_ids = spdm::list_device_ids_for_machine_id(txn, machine_id).await?;
    let eligible: Vec<&str> = device_ids.iter().map(String::as_str).collect();
    Ok(
        match profile.policy_document.selection.evaluate(&eligible) {
            SelectionOutcome::Scheduled(selected)
            | SelectionOutcome::PartiallySatisfied { selected, .. } => {
                Selection::Attesters(selected.into_iter().collect())
            }
            SelectionOutcome::AttestationDisabled => {
                Selection::Nothing(NotAttestedReason::AttestationDisabled)
            }
            SelectionOutcome::NoAttestersFound => {
                Selection::Nothing(NotAttestedReason::NoAttestersFound)
            }
            SelectionOutcome::PolicyMatchedNothing(_) => {
                Selection::Nothing(NotAttestedReason::PolicyMatchedNothing)
            }
        },
    )
}

/// Run at startup with SPDM off. Records each affected machine's final
/// `SpdmDisabled` message, then deletes all attestation history and those
/// machines' attestation results, and clears their standing waivers,
/// scheduling decisions, and `attestation` health alerts. Returns the machines
/// it cleared.
pub async fn clear_when_spdm_disabled(
    txn: &mut PgConnection,
) -> Result<Vec<MachineId>, DatabaseError> {
    message::lock_startup_check(txn).await?;

    // Lock the results before any machine row. A replica with SPDM on locks a
    // result and then its machine, so the opposite order here can deadlock.
    let query = "SELECT 1 FROM spdm_machine_devices_attestation \
                 ORDER BY machine_id, device_id, job_id FOR UPDATE";
    sqlx::query(query)
        .execute(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    // A machine whose last message is not `SpdmDisabled` gets one, even with
    // nothing to clear, such as after `SpdmEnabled`. The lock skips a machine
    // deleted since the query started.
    let query = "SELECT id FROM machines m \
                 WHERE id IN (SELECT machine_id FROM spdm_machine_devices_attestation) \
                 OR attestation_standing_waiver_set_at IS NOT NULL \
                 OR attestation_scheduling IS NOT NULL \
                 OR health_reports->'merges' ? 'attestation' \
                 OR EXISTS (SELECT 1 FROM attestation_last_messages l \
                            WHERE l.machine_id = m.id AND l.machine_created_at = m.created \
                            AND l.message->'what_changed'->>'kind' <> 'SpdmDisabled') \
                 ORDER BY id FOR NO KEY UPDATE OF m";
    let affected: Vec<MachineId> = sqlx::query_scalar(query)
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    for machine_id in &affected {
        message::record(txn, machine_id, WhatChanged::SpdmDisabled, Vec::new()).await?;
    }

    let query = "DELETE FROM spdm_device_attestation_history";
    sqlx::query(query)
        .execute(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    // Only the machines that got `SpdmDisabled` above. A job started since by a
    // replica with SPDM on is left for the next startup with SPDM off.
    let query = "WITH results AS (DELETE FROM spdm_machine_devices_attestation \
                 WHERE machine_id = ANY($1) RETURNING machine_id) \
                 UPDATE machines SET attestation_standing_waiver_set_by=NULL, \
                 attestation_standing_waiver_set_at=NULL, attestation_standing_waiver_reason=NULL, \
                 attestation_scheduling=NULL, \
                 health_reports = health_reports #- '{merges,attestation}' \
                 WHERE id = ANY($1) AND (id IN (SELECT machine_id FROM results) \
                 OR attestation_standing_waiver_set_at IS NOT NULL \
                 OR attestation_scheduling IS NOT NULL \
                 OR health_reports->'merges' ? 'attestation') \
                 RETURNING id";
    sqlx::query_scalar::<_, MachineId>(query)
        .bind(&affected)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

#[cfg(test)]
mod tests {
    use carbide_uuid::machine::{MachineIdSource, MachineType};
    use model::attestation::profile::{
        AttestationPolicyDocument, AttesterSelection, AttesterSelectionMode, ComponentIdMatch,
        UnsatisfiedRequirement,
    };
    use model::attestation::spdm::{SpdmAttestationState, SpdmCancellationTarget, SpdmFailure};
    use model::attestation_scheduling::{SchedulingDecision, SchedulingOutcome};

    use super::*;
    use crate::TransactionVending as _;

    async fn insert_machine(
        txn: &mut PgConnection,
        seed: u8,
    ) -> Result<MachineId, Box<dyn std::error::Error>> {
        let machine_id = MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [seed; 32],
            MachineType::Host,
        );
        sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
            .bind(machine_id)
            .execute(txn)
            .await?;
        Ok(machine_id)
    }

    async fn insert_attestation(
        txn: &mut PgConnection,
        machine_id: &MachineId,
        device_id: &str,
        state: SpdmAttestationState,
        cancellation_target: Option<SpdmCancellationTarget>,
    ) -> Result<uuid::Uuid, Box<dyn std::error::Error>> {
        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO spdm_machine_devices_attestation \
             (machine_id, device_id, nonce, state, job_id, started_at, \
              cancelled_at, cancellation_target) \
             VALUES ($1, $2, $3, $4, $5, now(), \
                     CASE WHEN $6::TEXT IS NULL THEN NULL ELSE now() END, $6)",
        )
        .bind(machine_id)
        .bind(device_id)
        .bind(uuid::Uuid::new_v4())
        .bind(sqlx::types::Json(state))
        .bind(job_id)
        .bind(cancellation_target)
        .execute(txn)
        .await?;
        Ok(job_id)
    }

    #[crate::sqlx_test]
    async fn only_selected_attesters_are_reported_as_failed(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut(), 1).await?;

        // The current profile attests GPU_0, GPU_1 and GPU_3 but not GPU_2.
        crate::attestation_profile::create(
            txn.as_mut(),
            "nvidia_dgx-h100",
            &AttestationPolicyDocument::new(AttesterSelection {
                mode: AttesterSelectionMode::Allowlist,
                component_ids: vec![
                    ComponentIdMatch::Exact("GPU_0".to_string()),
                    ComponentIdMatch::Exact("GPU_1".to_string()),
                    ComponentIdMatch::Exact("GPU_3".to_string()),
                ],
            }),
            "test",
        )
        .await?;

        let mut gpu_0_job = None;
        for (device_id, state, cancellation_target) in [
            (
                "GPU_0",
                SpdmAttestationState::Failed(SpdmFailure::unknown("bad GPU_0")),
                None,
            ),
            ("GPU_1", SpdmAttestationState::Passed, None),
            (
                "GPU_2",
                SpdmAttestationState::Failed(SpdmFailure::unknown("bad GPU_2")),
                None,
            ),
            (
                "GPU_3",
                SpdmAttestationState::Failed(SpdmFailure::unknown("bad GPU_3")),
                Some(SpdmCancellationTarget::Waive),
            ),
        ] {
            let job_id = insert_attestation(
                txn.as_mut(),
                &machine_id,
                device_id,
                state,
                cancellation_target,
            )
            .await?;
            if device_id == "GPU_0" {
                gpu_0_job = Some(job_id);
            }
        }

        // The stored decision predates the profile above, which is the usual
        // reason the two disagree, and is what the coverage alert reports.
        crate::machine::set_attestation_scheduling(
            txn.as_mut(),
            &machine_id,
            &AttestationScheduling {
                decision: SchedulingDecision {
                    outcome: SchedulingOutcome::PartiallySatisfied,
                    hardware_class: Some("nvidia_dgx-h100".to_string()),
                    used_any_fallback: false,
                    profile_version: Some("V7-T1760631000000000".to_string()),
                },
                unsatisfied: Some(UnsatisfiedRequirement::AllowlistPatterns(vec![
                    ComponentIdMatch::Exact("GPU_9".to_string()),
                ])),
                attester_override: None,
                job_id: None,
            },
        )
        .await?;

        let report = build_health_report(&mut txn, &machine_id).await?;

        let alerts: Vec<(&str, Option<&str>)> = report
            .alerts
            .iter()
            .map(|alert| (alert.id.as_str(), alert.target.as_deref()))
            .collect();
        assert_eq!(
            alerts,
            vec![
                ("AttestationPolicyUnsatisfied", Some("nvidia_dgx-h100")),
                ("SpdmAttestationFailed", Some("GPU_0")),
            ],
            "the coverage alert and the failure of a selected attester are both \
             reported, GPU_2's failure is not because the profile excludes it, \
             and GPU_3's is not because an operator waived it"
        );
        assert_eq!(
            report.alerts[1].message,
            format!(
                "bad GPU_0 (job {}, category Unknown)",
                gpu_0_job.expect("GPU_0 was inserted")
            ),
            "the failure alert names the job that produced the result"
        );
        assert_eq!(report.source, HealthReport::ATTESTATION_SOURCE);

        txn.rollback().await?;
        Ok(())
    }

    /// An override replaces the profile for the attempt that recorded it, so
    /// its failures are reported like any other and keep blocking allocation
    /// after the job ends. The profile decides again only once a later
    /// decision replaces the record.
    #[crate::sqlx_test]
    async fn an_overrides_attesters_are_reported_in_place_of_the_profiles(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut(), 4).await?;

        // The profile selects GPU_1, which the override did not ask for.
        crate::attestation_profile::create(
            txn.as_mut(),
            "nvidia_dgx-h100",
            &AttestationPolicyDocument::new(AttesterSelection {
                mode: AttesterSelectionMode::Allowlist,
                component_ids: vec![ComponentIdMatch::Exact("GPU_1".to_string())],
            }),
            "test",
        )
        .await?;

        for device_id in ["GPU_0", "GPU_1", "GPU_2"] {
            insert_attestation(
                txn.as_mut(),
                &machine_id,
                device_id,
                SpdmAttestationState::Failed(SpdmFailure::unknown(format!("bad {device_id}"))),
                None,
            )
            .await?;
        }

        crate::machine::set_attestation_scheduling(
            txn.as_mut(),
            &machine_id,
            &AttestationScheduling {
                decision: SchedulingDecision {
                    outcome: SchedulingOutcome::AttesterOverrideScheduled,
                    hardware_class: Some("nvidia_dgx-h100".to_string()),
                    used_any_fallback: false,
                    profile_version: None,
                },
                unsatisfied: None,
                attester_override: Some(vec!["GPU_0".to_string(), "GPU_2".to_string()]),
                job_id: None,
            },
        )
        .await?;

        let report = build_health_report(&mut txn, &machine_id).await?;

        assert_eq!(
            report
                .alerts
                .iter()
                .map(|alert| (alert.id.as_str(), alert.target.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("SpdmAttestationFailed", Some("GPU_0")),
                ("SpdmAttestationFailed", Some("GPU_2")),
            ],
            "the override's attesters are reported and the profile's GPU_1 is not"
        );

        txn.rollback().await?;
        Ok(())
    }

    /// The row lock's contract, which no single-transaction test can show. A
    /// rebuild has to wait for another rebuild of the same machine, or both
    /// build their list from the same snapshot and the later write drops the
    /// other's alert. It has to do that while another transaction is writing
    /// the same machine's device rows.
    #[crate::sqlx_test]
    async fn a_rebuild_waits_for_another_rebuild_of_the_same_machine(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut setup = pool.txn_begin().await?;
        let machine_id = insert_machine(setup.as_mut(), 3).await?;
        for device_id in ["GPU_0", "GPU_1"] {
            insert_attestation(
                setup.as_mut(),
                &machine_id,
                device_id,
                SpdmAttestationState::Passed,
                None,
            )
            .await?;
        }
        // Finish both devices here. The job-cleanup trigger takes a per-machine
        // advisory lock the first time a device's `completed_at` appears, which
        // would serialize the two transactions below before either reached the
        // lock under test.
        sqlx::query(
            "UPDATE spdm_machine_devices_attestation SET completed_at = now() \
             WHERE machine_id = $1",
        )
        .bind(machine_id)
        .execute(setup.as_mut())
        .await?;
        setup.commit().await?;

        let mut first = pool.txn_begin().await?;
        let mut second = pool.txn_begin().await?;
        // Bound every statement below, so an unexpected wait fails the test
        // with the statement that waited instead of hanging it. The first
        // transaction is given room to be slow, since it must not wait at all.
        sqlx::query("SET LOCAL lock_timeout = '10s'")
            .execute(&mut *first)
            .await?;
        sqlx::query("SET LOCAL lock_timeout = '250ms'")
            .execute(&mut *second)
            .await?;

        // Hold each transaction's own device row, the way a caller does by
        // writing the result it just settled, before either asks for the
        // machine row. This update changes no foreign key, so explicitly take
        // the key share a device insert can already hold.
        for (txn, device_id) in [(&mut first, "GPU_0"), (&mut second, "GPU_1")] {
            sqlx::query(
                "UPDATE spdm_machine_devices_attestation SET nonce = gen_random_uuid() \
                 WHERE machine_id = $1 AND device_id = $2",
            )
            .bind(machine_id)
            .bind(device_id)
            .execute(&mut **txn)
            .await?;
            sqlx::query("SELECT 1 FROM machines WHERE id = $1 FOR KEY SHARE")
                .bind(machine_id)
                .execute(&mut **txn)
                .await?;
        }

        build_health_report(&mut first, &machine_id).await?;

        let error = build_health_report(&mut second, &machine_id)
            .await
            .expect_err("a second rebuild must wait for the first");
        let DatabaseError::Sqlx(annotated) = &error else {
            panic!("expected a query failure: {error:?}");
        };
        // 55P03 is the timeout waiting for the first rebuild. 40P01 would mean
        // the two rebuilds deadlocked on the machine row instead of queueing.
        assert_eq!(
            annotated
                .source
                .as_database_error()
                .and_then(|database| database.code())
                .as_deref(),
            Some("55P03"),
            "{error:?}"
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn a_standing_waiver_stops_failures_blocking_allocation_until_cleared(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut(), 5).await?;
        let job_id = insert_attestation(
            txn.as_mut(),
            &machine_id,
            "GPU_0",
            SpdmAttestationState::Failed(SpdmFailure::unknown("bad GPU_0")),
            None,
        )
        .await?;
        crate::machine::set_attestation_scheduling(
            txn.as_mut(),
            &machine_id,
            &AttestationScheduling {
                decision: SchedulingDecision {
                    outcome: SchedulingOutcome::AttesterOverrideScheduled,
                    hardware_class: None,
                    used_any_fallback: false,
                    profile_version: None,
                },
                unsatisfied: None,
                attester_override: Some(vec!["GPU_0".to_string()]),
                job_id: None,
            },
        )
        .await?;

        let waiver = crate::machine::set_attestation_standing_waiver(
            txn.as_mut(),
            &machine_id,
            "admin@example.com",
            "Known GPU firmware issue",
        )
        .await?;
        let report = build_health_report(&mut txn, &machine_id).await?;
        let [alert] = report.alerts.as_slice() else {
            panic!("expected one alert: {:?}", report.alerts);
        };
        assert_eq!(
            alert.message,
            format!(
                "bad GPU_0 (job {job_id}, category Unknown). Waived by admin@example.com at {}: Known GPU firmware issue",
                waiver
                    .set_at
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            )
        );
        assert!(alert.classifications.is_empty());

        crate::machine::clear_attestation_standing_waiver(txn.as_mut(), &machine_id).await?;
        let report = build_health_report(&mut txn, &machine_id).await?;
        let [alert] = report.alerts.as_slice() else {
            panic!("expected one alert: {:?}", report.alerts);
        };
        assert_eq!(
            alert.message,
            format!("bad GPU_0 (job {job_id}, category Unknown)")
        );
        assert_eq!(
            alert.classifications,
            vec![health_report::HealthAlertClassification::prevent_allocations()]
        );

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn standing_waiver_of_an_unknown_machine_is_not_found(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [6; 32],
            MachineType::Host,
        );

        let set =
            crate::machine::set_attestation_standing_waiver(txn.as_mut(), &machine_id, "a", "b")
                .await;
        assert!(
            matches!(set, Err(DatabaseError::NotFoundError { .. })),
            "{set:?}"
        );
        let clear =
            crate::machine::clear_attestation_standing_waiver(txn.as_mut(), &machine_id).await;
        assert!(
            matches!(clear, Err(DatabaseError::NotFoundError { .. })),
            "{clear:?}"
        );

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn clearing_with_spdm_disabled_leaves_no_attestation_state(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut(), 7).await?;
        insert_machine(txn.as_mut(), 8).await?;
        insert_attestation(
            txn.as_mut(),
            &machine_id,
            "GPU_0",
            SpdmAttestationState::Failed(SpdmFailure::unknown("bad GPU_0")),
            None,
        )
        .await?;
        sqlx::query(
            "INSERT INTO spdm_device_attestation_history \
             (machine_id, device_id, state_snapshot) VALUES ($1, 'GPU_0', '{}'::jsonb)",
        )
        .bind(machine_id)
        .execute(txn.as_mut())
        .await?;
        crate::machine::set_attestation_scheduling(
            txn.as_mut(),
            &machine_id,
            &AttestationScheduling {
                decision: SchedulingDecision {
                    outcome: SchedulingOutcome::AttesterOverrideScheduled,
                    hardware_class: None,
                    used_any_fallback: false,
                    profile_version: None,
                },
                unsatisfied: None,
                attester_override: Some(vec!["GPU_0".to_string()]),
                job_id: None,
            },
        )
        .await?;
        crate::machine::set_attestation_standing_waiver(txn.as_mut(), &machine_id, "a", "b")
            .await?;
        let report = build_health_report(&mut txn, &machine_id).await?;
        assert_eq!(report.alerts.len(), 1);
        crate::machine::update_attestation_health_report(txn.as_mut(), &machine_id, &report)
            .await?;

        assert_eq!(
            clear_when_spdm_disabled(txn.as_mut()).await?,
            vec![machine_id]
        );

        let (results, history): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM spdm_machine_devices_attestation), \
                    (SELECT count(*) FROM spdm_device_attestation_history)",
        )
        .fetch_one(txn.as_mut())
        .await?;
        assert_eq!((results, history), (0, 0));
        assert_eq!(
            crate::machine::get_attestation_standing_waiver(txn.as_mut(), &machine_id).await?,
            None
        );
        assert_eq!(
            crate::machine::get_attestation_scheduling(txn.as_mut(), &machine_id).await?,
            None
        );
        let alerts: Option<serde_json::Value> = sqlx::query_scalar(
            "SELECT health_reports->'merges'->'attestation' FROM machines WHERE id=$1",
        )
        .bind(machine_id)
        .fetch_one(txn.as_mut())
        .await?;
        assert_eq!(alerts, None);

        assert_eq!(clear_when_spdm_disabled(txn.as_mut()).await?, vec![]);

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn a_machine_that_was_never_scheduled_reports_nothing(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = insert_machine(txn.as_mut(), 2).await?;
        insert_attestation(
            txn.as_mut(),
            &machine_id,
            "GPU_0",
            SpdmAttestationState::Failed(SpdmFailure::unknown("bad GPU_0")),
            None,
        )
        .await?;

        let report = build_health_report(&mut txn, &machine_id).await?;

        assert!(
            report.alerts.is_empty(),
            "without a stored decision there is no selection to report against"
        );

        txn.rollback().await?;
        Ok(())
    }
}
