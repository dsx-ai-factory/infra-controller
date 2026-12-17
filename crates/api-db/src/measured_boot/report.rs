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

/*!
 *  Code for working the measuremment_reports and measurement_reports_values
 *  tables in the database, leveraging the report-specific record types.
 */

#[cfg(test)]
mod tests;

use std::collections::HashMap;

use carbide_uuid::machine::MachineId;
use carbide_uuid::measured_boot::{
    MeasurementBundleId, MeasurementReportId, MeasurementSystemProfileId, TrustedMachineId,
};
use measured_boot::bundle::MeasurementBundle;
use measured_boot::pcr::{PcrRegisterValue, PcrSet, parse_pcr_index_input};
use measured_boot::records::{
    MeasurementApprovedType, MeasurementBundleState, MeasurementMachineState,
    MeasurementReportRecord, MeasurementReportValueRecord,
};
use measured_boot::report::MeasurementReport;
use sqlx::PgConnection;

use crate::db_read::AsDbReader;
use crate::measured_boot::interface::common;
use crate::measured_boot::interface::common::pcr_register_values_to_map;
use crate::measured_boot::interface::report::{
    delete_report_for_id, delete_report_values_for_id, get_measurement_report_record_by_id,
    get_measurement_report_values_for_report_id, insert_measurement_report_record,
    insert_measurement_report_value_records, update_report_tstamp, update_report_values_tstamp,
};
use crate::measured_boot::interface::site::{
    get_approval_for_machine_id, get_approval_for_profile_id,
    remove_from_approved_machines_by_approval_id, remove_from_approved_profiles_by_approval_id,
};
use crate::measured_boot::machine::bundle_state_to_machine_state;
use crate::{DatabaseError, DatabaseResult};

pub async fn new(
    txn: &mut crate::Transaction<'_>,
    machine_id: MachineId,
    values: &[PcrRegisterValue],
) -> DatabaseResult<MeasurementReport> {
    create_measurement_report(txn, machine_id, values).await
}

/// Loads a report and its PCR values, or returns
/// [`DatabaseError::NotFoundError`] with kind `"MeasurementReport"` for an unknown ID.
/// Like [`get_all_for_machine_id`] and [`get_all`], this borrows the caller's reader
/// for each query. It does not open a transaction or guarantee a shared snapshot.
///
/// ```rust,no_run
/// use carbide_uuid::measured_boot::MeasurementReportId;
/// use db::db_read::AsDbReader;
/// use db::measured_boot::report::{from_id, get_all, get_all_for_machine_id};
///
/// async fn compare_counts(
///     db: &mut impl AsDbReader,
///     report_id: MeasurementReportId,
/// ) -> db::DatabaseResult<(usize, usize)> {
///     let report = from_id(db, report_id).await?;
///     let machine_reports = get_all_for_machine_id(db, report.machine_id).await?;
///     Ok((machine_reports.len(), get_all(db).await?.len()))
/// }
/// ```
pub async fn from_id<DB: AsDbReader>(
    conn: &mut DB,
    report_id: MeasurementReportId,
) -> DatabaseResult<MeasurementReport> {
    get_measurement_report_by_id(conn, report_id).await
}

/// delete_for_id deletes a MeasurementReport and associated
/// MeasurementReportValues, returning a fully populated instance of
/// MeasurementReport of the data that was deleted for `report_id`.
pub async fn delete_for_id(
    txn: &mut PgConnection,
    report_id: MeasurementReportId,
) -> DatabaseResult<MeasurementReport> {
    let values = delete_report_values_for_id(txn, report_id).await?;
    match delete_report_for_id(txn, report_id).await? {
        Some(info) => Ok(MeasurementReport {
            report_id: info.report_id,
            machine_id: info.machine_id,
            ts: info.ts,
            values,
        }),
        None => Err(DatabaseError::NotFoundError {
            kind: "MeasurementReport",
            id: report_id.to_string(),
        }),
    }
}

/// Loads the reports for this machine with their PCR values; returns an empty list if none exist.
pub async fn get_all_for_machine_id<DB: AsDbReader>(
    conn: &mut DB,
    machine_id: MachineId,
) -> DatabaseResult<Vec<MeasurementReport>> {
    get_measurement_reports_for_machine_id(conn, machine_id).await
}

/// Loads every report with its own PCR values, regardless of machine.
pub async fn get_all<DB: AsDbReader>(conn: &mut DB) -> DatabaseResult<Vec<MeasurementReport>> {
    get_all_measurement_reports(conn).await
}

pub async fn create_active_bundle(
    txn: &mut crate::Transaction<'_>,
    report: &MeasurementReport,
    pcr_set: &Option<PcrSet>,
) -> DatabaseResult<MeasurementBundle> {
    create_bundle_with_state(txn, report, MeasurementBundleState::Active, pcr_set).await
}

pub async fn create_revoked_bundle(
    txn: &mut crate::Transaction<'_>,
    report: &MeasurementReport,
    pcr_set: &Option<PcrSet>,
) -> DatabaseResult<MeasurementBundle> {
    create_bundle_with_state(txn, report, MeasurementBundleState::Revoked, pcr_set).await
}

/// create_measurement_report handles the work of creating a new
/// measurement report as well as all associated value records.
pub async fn create_measurement_report(
    txn: &mut crate::Transaction<'_>,
    machine_id: MachineId,
    values: &[PcrRegisterValue],
) -> DatabaseResult<MeasurementReport> {
    let profile_id = profile_for_machine(txn, machine_id).await?;
    crate::measured_boot::profile::BundleAccess::Evaluate
        .lock(txn, profile_id)
        .await?;

    // we check if a previous measurement report has the same values,
    // if true, we'll just update the timestamp on the previous report
    // otherwise, we'll create a new one
    let (info, report_values, new_report_created) =
        match same_as_previous_one(txn, machine_id, values).await? {
            SameOrNot::Same(report_id) => {
                // update the timestamps
                let now = chrono::Utc::now();

                let info = update_report_tstamp(txn, report_id, now).await?;
                let values = update_report_values_tstamp(txn, report_id, now).await?;
                (info, values, false)
            }
            SameOrNot::Different => {
                let info = insert_measurement_report_record(txn, machine_id).await?;
                let values =
                    insert_measurement_report_value_records(txn, info.report_id, values).await?;
                (info, values, true)
            }
        };

    let report = MeasurementReport {
        report_id: info.report_id,
        machine_id: info.machine_id,
        ts: info.ts,
        values: report_values,
    };

    // A concurrent submission of the same report may have approved a bundle
    // while we waited to update the report row.
    let journal_data = JournalData::new_from_values(txn, machine_id, profile_id, values).await?;

    let journal = if new_report_created {
        crate::measured_boot::journal::new(
            txn,
            report.machine_id,
            report.report_id,
            Some(journal_data.profile_id),
            journal_data.bundle_id,
            journal_data.state,
        )
        .await?
    } else {
        crate::measured_boot::journal::update_measurement_journal(
            txn,
            report.report_id,
            Some(journal_data.profile_id),
            journal_data.bundle_id,
            journal_data.state,
        )
        .await?
    };

    let profile_id = journal
        .profile_id
        .ok_or(DatabaseError::MissingArgument("journal.profile_id"))?;

    // And, finally, if there's no bundle_id associated with the journal entry,
    // see if any sort of auto-approve is configured for the current machine ID.
    // If it is, then convert the journal into an active bundle, and then create
    // a second journal entry backed by the new active bundle.
    //
    // Machine auto-approvals take priority over profile auto-approvals.
    if journal.bundle_id.is_none() && !maybe_auto_approve_machine(txn, &report, profile_id).await? {
        maybe_auto_approve_profile(txn, &report, profile_id).await?;
    }

    Ok(report)
}

/// Implements [`get_all`] by grouping PCR values by report ID.
pub async fn get_all_measurement_reports<DB: AsDbReader>(
    conn: &mut DB,
) -> DatabaseResult<Vec<MeasurementReport>> {
    let report_records: Vec<MeasurementReportRecord> =
        common::get_all_objects(conn.as_db_reader()).await?;
    let mut report_values: Vec<MeasurementReportValueRecord> =
        common::get_all_objects(conn.as_db_reader()).await?;

    let mut values_by_report_id: HashMap<MeasurementReportId, Vec<MeasurementReportValueRecord>> =
        HashMap::new();

    for report_value in report_values.drain(..) {
        values_by_report_id
            .entry(report_value.report_id)
            .or_default()
            .push(report_value);
    }

    let mut res = Vec::<MeasurementReport>::new();
    for report_record in report_records.iter() {
        let values = values_by_report_id
            .remove(&report_record.report_id)
            .unwrap_or_default();
        res.push(MeasurementReport {
            report_id: report_record.report_id,
            machine_id: report_record.machine_id,
            ts: report_record.ts,
            values: values.to_vec(),
        });
    }
    Ok(res)
}

/// Implements [`from_id`], loading values only when the report exists.
pub async fn get_measurement_report_by_id<DB: AsDbReader>(
    conn: &mut DB,
    report_id: MeasurementReportId,
) -> DatabaseResult<MeasurementReport> {
    match get_measurement_report_record_by_id(conn.as_db_reader(), report_id).await? {
        Some(info) => {
            let values =
                get_measurement_report_values_for_report_id(conn.as_db_reader(), info.report_id)
                    .await?;
            Ok(MeasurementReport {
                report_id: info.report_id,
                machine_id: info.machine_id,
                ts: info.ts,
                values,
            })
        }
        None => Err(DatabaseError::NotFoundError {
            kind: "MeasurementReport",
            id: report_id.to_string(),
        }),
    }
}

/// Implements [`get_all_for_machine_id`], loading PCR values for each selected report.
pub async fn get_measurement_reports_for_machine_id<DB: AsDbReader>(
    conn: &mut DB,
    machine_id: MachineId,
) -> DatabaseResult<Vec<MeasurementReport>> {
    let report_records: Vec<MeasurementReportRecord> =
        common::get_objects_where_id(conn.as_db_reader(), machine_id).await?;
    let mut res = Vec::<MeasurementReport>::new();
    for report_record in report_records.iter() {
        let values = get_measurement_report_values_for_report_id(
            conn.as_db_reader(),
            report_record.report_id,
        )
        .await?;
        res.push(MeasurementReport {
            report_id: report_record.report_id,
            machine_id: report_record.machine_id,
            ts: report_record.ts,
            values,
        });
    }
    Ok(res)
}

/// The bundle decision recorded in the journal for a report's hardware profile.
#[derive(Debug)]
struct JournalData {
    profile_id: MeasurementSystemProfileId,
    bundle_id: Option<MeasurementBundleId>,
    state: MeasurementMachineState,
}

impl JournalData {
    async fn new_from_values(
        txn: &mut crate::Transaction<'_>,
        machine_id: MachineId,
        profile_id: MeasurementSystemProfileId,
        values: &[PcrRegisterValue],
    ) -> DatabaseResult<Self> {
        // The report write can wait while discovery changes the machine's profile.
        // Only the original profile is locked in this transaction.
        check_report_profile(txn, machine_id, profile_id).await?;
        let (bundle_id, state) =
            match crate::measured_boot::bundle::match_from_values(txn, profile_id, values).await? {
                Some(bundle) => (
                    Some(bundle.bundle_id),
                    bundle_state_to_machine_state(&bundle.state),
                ),
                None => (None, MeasurementMachineState::PendingBundle),
            };

        Ok(Self {
            profile_id,
            bundle_id,
            state,
        })
    }
}

/// maybe_auto_approve_machine will check to see if an auto-approve config
/// exists for the current machine ID (or ANY machine ID, via "*"). If it
/// does, it will make a new measurement bundle using the selected report
/// registers per the auto approve config.
///
/// It's worth mentioning that this in and of itself will create an additional
/// journal entry, should a new bundle be created.
async fn maybe_auto_approve_machine(
    txn: &mut crate::Transaction<'_>,
    report: &MeasurementReport,
    profile_id: MeasurementSystemProfileId,
) -> DatabaseResult<bool> {
    let approval = match get_approval_for_machine_id(
        &mut *txn,
        TrustedMachineId::MachineId(report.machine_id),
    )
    .await?
    {
        Some(approval) => Some(approval),
        None => get_approval_for_machine_id(&mut *txn, TrustedMachineId::Any).await?,
    };
    let Some(approval) = approval else {
        return Ok(false);
    };

    // Existing approvals can contain an empty selector for all PCRs.
    let pcr_set = match approval
        .pcr_registers
        .filter(|selector| !selector.is_empty())
    {
        Some(pcr_registers) => Some(parse_pcr_index_input(pcr_registers.as_str())?),
        None => None,
    };
    create_enrollment_bundle(txn, report, profile_id, &pcr_set).await?;

    // Consume a oneshot approval only after its report was promoted.
    if approval.approval_type == MeasurementApprovedType::Oneshot {
        remove_from_approved_machines_by_approval_id(txn, approval.approval_id).await?;
    }
    Ok(true)
}

/// maybe_auto_approve_profile will check to see if an auto-approve config
/// exists for the current machine's system profile. If it does, it will make
/// a new measurement bundle using the selected report registers per the auto
/// approve config.
///
/// It's worth mentioning that this in and of itself will create an additional
/// journal entry, should a new bundle be created.
async fn maybe_auto_approve_profile(
    txn: &mut crate::Transaction<'_>,
    report: &MeasurementReport,
    profile_id: MeasurementSystemProfileId,
) -> DatabaseResult<bool> {
    match get_approval_for_profile_id(&mut *txn, profile_id).await? {
        Some(approval) => {
            let pcr_set = match approval.pcr_registers {
                Some(pcr_registers) => Some(parse_pcr_index_input(pcr_registers.as_str())?),
                None => None,
            };
            create_enrollment_bundle(txn, report, profile_id, &pcr_set).await?;

            // If this is a oneshot approval, then remove the approval
            // entry after this automatic journal promotion.
            if approval.approval_type == MeasurementApprovedType::Oneshot {
                remove_from_approved_profiles_by_approval_id(txn, approval.approval_id).await?;
            }
            Ok(true)
        }
        None => Ok(false),
    }
}

////////////////////////////////////////////////////////////
/// create_bundle_with_state creates a new measurement bundle
/// out of a measurement report with the given state, with
/// the option to provide a range of PCR register values to
/// specifically select from the report's bundle (e.g. maybe
/// the report has registers 0-12, but we only want to
/// create a new bundle with registers 0-6).
////////////////////////////////////////////////////////////
pub async fn create_bundle_with_state(
    txn: &mut crate::Transaction<'_>,
    report: &MeasurementReport,
    state: MeasurementBundleState,
    pcr_set: &Option<PcrSet>,
) -> DatabaseResult<MeasurementBundle> {
    let profile_id = profile_for_machine(txn, report.machine_id).await?;
    create_bundle_for_profile(txn, report, profile_id, state, pcr_set).await
}

async fn profile_for_machine(
    txn: &mut crate::Transaction<'_>,
    machine_id: MachineId,
) -> DatabaseResult<MeasurementSystemProfileId> {
    let machine = crate::measured_boot::machine::from_id(txn, machine_id).await?;
    let discovery_attributes = crate::measured_boot::machine::discovery_attributes(&machine)?;
    let profile =
        crate::measured_boot::profile::match_from_attrs_or_new(txn, &discovery_attributes).await?;
    Ok(profile.profile_id)
}

async fn check_report_profile(
    txn: &mut crate::Transaction<'_>,
    machine_id: MachineId,
    evaluated_profile: MeasurementSystemProfileId,
) -> DatabaseResult<()> {
    let topology = super::interface::machine::try_lock_report_topology(txn, machine_id).await?;
    let current = super::profile::match_topology(txn, topology).await?;
    if current != Some(evaluated_profile) {
        return Err(DatabaseError::UnconfirmedMeasurementProfile {
            machine_id,
            expected: evaluated_profile,
            current,
        });
    }
    Ok(())
}

async fn create_enrollment_bundle(
    txn: &mut crate::Transaction<'_>,
    report: &MeasurementReport,
    evaluated_profile: MeasurementSystemProfileId,
    pcr_set: &Option<PcrSet>,
) -> DatabaseResult<MeasurementBundle> {
    check_report_profile(txn, report.machine_id, evaluated_profile).await?;
    create_bundle_for_profile(
        txn,
        report,
        evaluated_profile,
        MeasurementBundleState::Active,
        pcr_set,
    )
    .await
}

async fn create_bundle_for_profile(
    txn: &mut crate::Transaction<'_>,
    report: &MeasurementReport,
    profile_id: MeasurementSystemProfileId,
    state: MeasurementBundleState,
    pcr_set: &Option<PcrSet>,
) -> DatabaseResult<MeasurementBundle> {
    // Convert the input MeasurementReportValueRecord entries
    // into a list of PcrRegisterValue entries for the purpose
    // of creating a new bundle.
    let register_map = pcr_register_values_to_map(&report.pcr_values())?;

    let values: Vec<PcrRegisterValue> = match pcr_set {
        // If a pcr_range is provided, make sure its a valid range,
        // and then attempt to pluck out a pcr_register value from
        // the register_map for each index in the range.
        Some(pcr_set) => {
            let filtered: DatabaseResult<Vec<PcrRegisterValue>> = pcr_set
                .iter()
                .map(|pcr_register| match register_map.get(pcr_register) {
                    Some(register_val) => Ok(register_val.clone()),
                    None => Err(DatabaseError::NotFoundError {
                        kind: "PcrRegisterValue",
                        id: pcr_register.to_string(),
                    }),
                })
                .collect();
            filtered?
        }
        // If no pcr_range is provided, then just take all measurement
        // journal values from here and turn them into a new bundle.
        None => report.pcr_values(),
    };

    crate::measured_boot::bundle::new(txn, profile_id, None, &values, Some(state)).await
}

enum SameOrNot {
    Same(MeasurementReportId),
    Different,
}

async fn same_as_previous_one(
    txn: &mut PgConnection,
    machine_id: MachineId,
    values: &[PcrRegisterValue],
) -> DatabaseResult<SameOrNot> {
    let latest_journal =
        match crate::measured_boot::journal::get_latest_journal_for_id(&mut *txn, machine_id)
            .await?
        {
            Some(journal) => journal,
            None => return Ok(SameOrNot::Different),
        };

    let latest_report = get_measurement_report_by_id(txn, latest_journal.report_id).await?;

    let mut incoming_values = values.to_vec();
    incoming_values.sort_by_key(|e| e.pcr_register);

    let mut previous_values = latest_report.pcr_values();
    previous_values.sort_by_key(|e| e.pcr_register);

    if incoming_values == previous_values {
        Ok(SameOrNot::Same(latest_journal.report_id))
    } else {
        Ok(SameOrNot::Different)
    }
}
