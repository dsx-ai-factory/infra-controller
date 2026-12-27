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

//! tests/report.rs
//!
//! Reports:
//! [x] test_report_crudl: Make sure basic CRUDL works as expected.
//! [x] test_report_journal: Make sure journal is updated on reports.
//! [x] test_report_to_active_bundle: Make sure active bundle promotion works.
//! [x] test_revoked_bundle_blocks_later_approval: Preserve revocation across later reports and promotions.

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::fmt::Write;

    use carbide_uuid::measured_boot::{MeasurementReportId, TrustedMachineId};
    use db::TransactionVending as _;
    use db::db_read::PgPoolReader;
    use db::measured_boot::interface::common::pcr_register_values_to_map;
    use db::measured_boot::interface::report::{
        get_all_measurement_report_records, get_all_measurement_report_value_records,
    };
    use db::measured_boot::interface::site::{
        get_approval_for_machine_id, insert_into_approved_machines,
    };
    use measured_boot::pcr::{PcrRegisterValue, parse_pcr_index_input};
    use measured_boot::records::{
        MeasurementApprovedType, MeasurementBundleState, MeasurementMachineState,
    };
    use rand::prelude::*;
    use rpc::forge::forge_server::Forge;

    use crate::measured_boot::tests::common::{create_test_machine, load_topology_json};
    use crate::tests::create_test_env;

    // Repeated PCR values refresh a report; different values produce a distinct report.
    #[crate::sqlx_test]
    async fn test_report_crudl(pool: sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine = create_test_machine(
            &mut txn,
            "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530",
            &load_topology_json("dell_r750.json"),
        )
        .await?;

        let values: Vec<PcrRegisterValue> = vec![
            PcrRegisterValue {
                pcr_register: 0,
                sha_any: "aa".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 1,
                sha_any: "bb".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 2,
                sha_any: "cc".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 3,
                sha_any: "dd".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 4,
                sha_any: "ee".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 5,
                sha_any: "ff".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 6,
                sha_any: "gg".to_string(),
            },
        ];
        let input_value_map = pcr_register_values_to_map(&values)?;
        assert_eq!(input_value_map.len(), 7);

        // Make a report and make sure it looks good.
        let mut report =
            db::measured_boot::report::new(&mut txn, machine.machine_id, &values).await?;
        assert_eq!(report.machine_id, machine.machine_id);
        assert_eq!(report.pcr_values().len(), 7);
        let report_value_map = pcr_register_values_to_map(&report.pcr_values())?;

        // Get the same report and make sure its the same as the report we made.
        let mut same_report =
            db::measured_boot::report::from_id(&mut txn, report.report_id).await?;
        assert_eq!(report.report_id, same_report.report_id);
        assert_eq!(report.ts, same_report.ts);
        assert_eq!(same_report.machine_id, machine.machine_id);
        assert_eq!(same_report.pcr_values().len(), 7);
        let same_report_value_map = pcr_register_values_to_map(&same_report.pcr_values())?;

        // Now make another report with the same values. This will simply update the timestamp of
        // the previous report.
        // Verify that the timestamp has been updated.

        // get journal first
        let journal =
            db::measured_boot::journal::get_journal_for_report_id(&mut txn, report.report_id)
                .await?;

        let report2 = db::measured_boot::report::new(&mut txn, machine.machine_id, &values).await?;
        assert_eq!(report2.machine_id, machine.machine_id);
        assert_eq!(report2.report_id, report.report_id);
        assert_eq!(report2.pcr_values().len(), 7);

        // check journal too
        let journal2 =
            db::measured_boot::journal::get_journal_for_report_id(&mut txn, report.report_id)
                .await?;
        assert_eq!(journal.journal_id, journal2.journal_id);
        assert_eq!(journal.report_id, journal2.report_id);
        assert_eq!(journal.machine_id, journal2.machine_id);
        assert_eq!(journal.profile_id, journal2.profile_id);
        assert_ne!(journal.ts, journal2.ts);

        assert_eq!(report2.report_id, report.report_id);
        assert_ne!(report.ts, report2.ts);
        let report2_value_map = pcr_register_values_to_map(&report2.pcr_values())?;

        // Double check values against the input values.
        for (pcr_register, input_value) in input_value_map.iter() {
            let report_value = report_value_map.get(pcr_register);
            assert!(report_value.is_some());
            assert_eq!(report_value.unwrap().sha_any, input_value.sha_any);
            let same_report_value = same_report_value_map.get(pcr_register);
            assert!(same_report_value.is_some());
            assert_eq!(same_report_value.unwrap().sha_any, input_value.sha_any);
            let report2_value = report2_value_map.get(pcr_register);
            assert!(report2_value.is_some());
            assert_eq!(report2_value.unwrap().sha_any, input_value.sha_any);
        }

        report.values.sort_by_key(|value| value.pcr_register);
        same_report.values.sort_by_key(|value| value.pcr_register);
        assert_eq!(
            serde_json::to_value(&report)?,
            serde_json::to_value(&same_report)?
        );

        // And then a third report.
        let values3: Vec<PcrRegisterValue> = vec![
            PcrRegisterValue {
                pcr_register: 0,
                sha_any: "xx".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 1,
                sha_any: "yy".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 2,
                sha_any: "zz".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 3,
                sha_any: "dd".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 4,
                sha_any: "ee".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 5,
                sha_any: "ff".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 6,
                sha_any: "pp".to_string(),
            },
        ];
        let input3_value_map = pcr_register_values_to_map(&values3)?;
        assert_eq!(input3_value_map.len(), 7);

        // Make a report and make sure it looks good.
        let report3 =
            db::measured_boot::report::new(&mut txn, machine.machine_id, &values3).await?;
        assert_eq!(report3.machine_id, machine.machine_id);
        assert_eq!(report3.pcr_values().len(), 7);
        let report3_value_map = pcr_register_values_to_map(&report3.pcr_values())?;

        // Get the same report and make sure its the same as the report we made.
        let same_report3 = db::measured_boot::report::from_id(&mut txn, report3.report_id).await?;
        assert_eq!(report3.report_id, same_report3.report_id);
        assert_eq!(report3.ts, same_report3.ts);
        assert_eq!(same_report3.machine_id, machine.machine_id);
        assert_eq!(same_report3.pcr_values().len(), 7);
        let same_report3_value_map = pcr_register_values_to_map(&same_report3.pcr_values())?;

        // Double check values against the input values.
        for (pcr_register, input_value) in input3_value_map.iter() {
            let report3_value = report3_value_map.get(pcr_register);
            assert!(report3_value.is_some());
            assert_eq!(report3_value.unwrap().sha_any, input_value.sha_any);
            let same_report3_value = same_report3_value_map.get(pcr_register);
            assert!(same_report3_value.is_some());
            assert_eq!(same_report3_value.unwrap().sha_any, input_value.sha_any);
        }

        // Neither report has committed. Both list paths must return each report's own values.
        let expected = HashMap::from([
            (report.report_id, input_value_map),
            (report3.report_id, input3_value_map),
        ]);
        for reports in [
            db::measured_boot::report::get_all(&mut txn).await?,
            db::measured_boot::report::get_all_for_machine_id(&mut txn, machine.machine_id).await?,
        ] {
            assert_eq!(reports.len(), expected.len());
            let mut actual = HashMap::new();
            for report in reports {
                assert!(
                    report
                        .values
                        .iter()
                        .all(|value| value.report_id == report.report_id)
                );
                actual.insert(
                    report.report_id,
                    pcr_register_values_to_map(&report.pcr_values())?,
                );
            }
            assert_eq!(actual, expected);
        }
        let other_machine =
            "fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30".parse()?;
        assert!(
            db::measured_boot::report::get_all_for_machine_id(&mut txn, other_machine)
                .await?
                .is_empty()
        );
        let missing = MeasurementReportId::new();
        assert!(matches!(
            db::measured_boot::report::from_id(&mut txn, missing).await,
            Err(db::DatabaseError::NotFoundError { kind: "MeasurementReport", id }) if id == missing.to_string()
        ));

        // And now lets do some database record checks.
        let report_records = get_all_measurement_report_records(&mut txn).await?;
        assert_eq!(report_records.len(), 2);

        let report_value_records = get_all_measurement_report_value_records(&mut txn).await?;
        assert_eq!(report_value_records.len(), 14);

        Ok(())
    }

    // test_report_journal creates a new profile and makes
    // sure the journal gets updated.
    #[crate::sqlx_test]
    async fn test_report_journal(pool: sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine = create_test_machine(
            &mut txn,
            "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530",
            &load_topology_json("dell_r750.json"),
        )
        .await?;

        // There should be no profiles yet, so just check
        // to make sure.
        let attrs: HashMap<String, String> = vec![
            ("sys_vendor".to_string(), "Dell, Inc.".to_string()),
            ("product_name".to_string(), "PowerEdge R750".to_string()),
            ("bios_version".to_string(), "1.8.2".to_string()),
        ]
        .into_iter()
        .collect();

        let optional_profile =
            db::measured_boot::profile::load_from_attrs(&mut txn, &attrs).await?;
        assert!(optional_profile.is_none());

        let values: Vec<PcrRegisterValue> = vec![
            PcrRegisterValue {
                pcr_register: 0,
                sha_any: "aa".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 1,
                sha_any: "bb".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 2,
                sha_any: "cc".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 3,
                sha_any: "dd".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 4,
                sha_any: "ee".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 5,
                sha_any: "ff".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 6,
                sha_any: "gg".to_string(),
            },
        ];
        let input_value_map = pcr_register_values_to_map(&values)?;
        assert_eq!(input_value_map.len(), 7);

        // Make a report and make sure the records themselves are correct.
        let report = db::measured_boot::report::new(&mut txn, machine.machine_id, &values).await?;

        txn.commit().await?;

        // And NOW there should be a profile.
        let optional_profile = db::measured_boot::profile::load_from_attrs(
            &mut PgPoolReader::from(pool.clone()),
            &attrs,
        )
        .await?;
        assert!(optional_profile.is_some());
        let profile = optional_profile.unwrap();

        let journals =
            db::measured_boot::journal::get_all_for_machine_id(&pool, report.machine_id).await?;
        assert_eq!(journals.len(), 1);

        let journal = &journals[0];
        assert_eq!(journal.machine_id, report.machine_id);
        assert_eq!(journal.report_id, report.report_id);
        assert_eq!(journal.profile_id, Some(profile.profile_id));
        assert_eq!(journal.bundle_id, None);
        assert_eq!(journal.state, MeasurementMachineState::PendingBundle);

        Ok(())
    }

    // test_report_to_active_bundle promotes a report to an active
    // bundle and makes sure all is well.
    #[crate::sqlx_test]
    async fn test_report_to_active_bundle(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine = create_test_machine(
            &mut txn,
            "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530",
            &load_topology_json("dell_r750.json"),
        )
        .await?;

        let values: Vec<PcrRegisterValue> = vec![
            PcrRegisterValue {
                pcr_register: 0,
                sha_any: "aa".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 1,
                sha_any: "bb".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 2,
                sha_any: "cc".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 3,
                sha_any: "dd".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 4,
                sha_any: "ee".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 5,
                sha_any: "ff".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 6,
                sha_any: "gg".to_string(),
            },
        ];

        // And then make a report. At this point, we should have a:
        // - machine_id
        // - report_id
        // - profile_id
        //
        // ...which means we have what we need to promote a new bundle,
        // which will result in a second journal entry.
        let report = db::measured_boot::report::new(&mut txn, machine.machine_id, &values).await?;
        let journals =
            db::measured_boot::journal::get_all_for_machine_id(&mut txn, report.machine_id).await?;
        assert_eq!(journals.len(), 1);
        let is_latest_journal =
            db::measured_boot::journal::get_latest_for_machine_id(&mut txn, report.machine_id)
                .await?;
        assert!(is_latest_journal.is_some());
        let latest_journal = is_latest_journal.unwrap();
        assert_eq!(latest_journal.state, MeasurementMachineState::PendingBundle);
        assert_eq!(latest_journal.bundle_id, None);

        // Make a bundle with all of the values from the report,
        // and make sure everything gets updated accordingly.
        let bundle_full =
            db::measured_boot::report::create_active_bundle(&mut txn, &report, &None).await?;
        let bundles = db::measured_boot::bundle::get_all(txn.as_mut()).await?;
        assert_eq!(bundles.len(), 1);
        let journals =
            db::measured_boot::journal::get_all_for_machine_id(&mut txn, report.machine_id).await?;
        assert_eq!(journals.len(), 2);
        let first_bundle =
            db::measured_boot::bundle::from_id(&mut txn, bundle_full.bundle_id).await?;
        assert_eq!(first_bundle.pcr_values().len(), 7);
        let is_latest_journal =
            db::measured_boot::journal::get_latest_for_machine_id(&mut txn, report.machine_id)
                .await?;
        assert!(is_latest_journal.is_some());
        let latest_journal = is_latest_journal.unwrap();
        assert_eq!(latest_journal.bundle_id, Some(first_bundle.bundle_id));
        assert_eq!(latest_journal.state, MeasurementMachineState::Measured);

        // Create a new bundle with SOME of the bundles from the report,
        // and make sure it all looks good.
        let pcr_set = parse_pcr_index_input("0-3")?;
        let bundle_partial =
            db::measured_boot::report::create_active_bundle(&mut txn, &report, &Some(pcr_set))
                .await?;
        let bundles = db::measured_boot::bundle::get_all(txn.as_mut()).await?;
        assert_eq!(bundles.len(), 2);
        let journals =
            db::measured_boot::journal::get_all_for_machine_id(&mut txn, report.machine_id).await?;
        assert_eq!(journals.len(), 3);
        let second_bundle =
            db::measured_boot::bundle::from_id(&mut txn, bundle_partial.bundle_id).await?;
        assert_eq!(second_bundle.pcr_values().len(), 4);

        let is_latest_journal =
            db::measured_boot::journal::get_latest_for_machine_id(&mut txn, report.machine_id)
                .await?;
        assert!(is_latest_journal.is_some());
        let latest_journal = is_latest_journal.unwrap();
        assert_eq!(latest_journal.bundle_id, Some(second_bundle.bundle_id));
        assert_eq!(latest_journal.state, MeasurementMachineState::Measured);

        // And then create a bundle that won't match, and make
        // sure that it all works.

        let values: Vec<PcrRegisterValue> = vec![
            PcrRegisterValue {
                pcr_register: 0,
                sha_any: "aa".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 1,
                sha_any: "bb".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 2,
                sha_any: "cc".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 3,
                sha_any: "dd".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 4,
                sha_any: "ee".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 5,
                sha_any: "ff".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 6,
                sha_any: "gg".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 7,
                sha_any: "hh".to_string(),
            },
        ];

        let other_bundle = db::measured_boot::bundle::new(
            &mut txn,
            bundle_partial.profile_id,
            None,
            &values,
            Some(MeasurementBundleState::Active),
        )
        .await?;

        let bundles = db::measured_boot::bundle::get_all(txn.as_mut()).await?;
        assert_eq!(bundles.len(), 3);
        let journals =
            db::measured_boot::journal::get_all_for_machine_id(&mut txn, report.machine_id).await?;
        assert_eq!(journals.len(), 3);
        let third_bundle =
            db::measured_boot::bundle::from_id(&mut txn, other_bundle.bundle_id).await?;
        assert_eq!(third_bundle.pcr_values().len(), 8);

        let is_latest_journal =
            db::measured_boot::journal::get_latest_for_machine_id(&mut txn, report.machine_id)
                .await?;
        assert!(is_latest_journal.is_some());
        let latest_journal = is_latest_journal.unwrap();
        assert_eq!(latest_journal.bundle_id, Some(second_bundle.bundle_id));
        assert_eq!(latest_journal.state, MeasurementMachineState::Measured);

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_revoked_bundle_blocks_later_approval(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine = create_test_machine(
            &mut txn,
            "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530",
            &load_topology_json("dell_r750.json"),
        )
        .await?;

        let values: Vec<PcrRegisterValue> = vec![
            PcrRegisterValue {
                pcr_register: 0,
                sha_any: "aa".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 1,
                sha_any: "bb".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 2,
                sha_any: "cc".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 3,
                sha_any: "dd".to_string(),
            },
            PcrRegisterValue {
                pcr_register: 4,
                sha_any: "ee".to_string(),
            },
        ];

        let trusted_machine = TrustedMachineId::MachineId(machine.machine_id);
        insert_into_approved_machines(
            &mut txn,
            trusted_machine,
            MeasurementApprovedType::Oneshot,
            Some("0-2".to_string()),
            None,
        )
        .await?;
        let report = db::measured_boot::report::new(&mut txn, machine.machine_id, &values).await?;
        let latest_journal =
            db::measured_boot::journal::get_latest_for_machine_id(&mut txn, report.machine_id)
                .await?
                .unwrap();
        assert_eq!(latest_journal.state, MeasurementMachineState::Measured);
        let first_bundle =
            db::measured_boot::bundle::from_id(&mut txn, latest_journal.bundle_id.unwrap()).await?;
        assert_eq!(first_bundle.pcr_values().len(), 3);
        assert_eq!(first_bundle.state, MeasurementBundleState::Active);

        txn.commit().await?;

        // A report can finish while an operator is revoking the enrolled bundle.
        // The revocation then reconciles the committed report.
        let mut reporting = pool.txn_begin().await?;
        let mut new_values = values.clone();
        new_values[4].sha_any = "ff".into();
        let in_flight =
            db::measured_boot::report::new(&mut reporting, machine.machine_id, &new_values).await?;
        assert_ne!(in_flight.report_id, report.report_id);
        let reporting_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(reporting.as_mut())
            .await?;
        let mut revoking = pool.txn_begin().await?;
        let revoke = async {
            db::measured_boot::bundle::set_state_for_id(
                &mut revoking,
                first_bundle.bundle_id,
                MeasurementBundleState::Revoked,
            )
            .await?;
            revoking.commit().await
        };
        let finish_report = async {
            crate::tests::wait_for_blocked_query(&pool, reporting_pid, "FOR NO KEY UPDATE").await;
            reporting.commit().await
        };
        tokio::try_join!(revoke, finish_report)?;
        let mut txn = pool.txn_begin().await?;
        let after_revocation =
            db::measured_boot::journal::get_latest_for_machine_id(&mut txn, machine.machine_id)
                .await?
                .unwrap();
        assert_eq!(after_revocation.report_id, in_flight.report_id);
        assert_eq!(after_revocation.profile_id, Some(first_bundle.profile_id));
        assert_eq!(after_revocation.bundle_id, Some(first_bundle.bundle_id));
        assert_eq!(
            after_revocation.state,
            MeasurementMachineState::MeasuringFailed
        );

        let approval = insert_into_approved_machines(
            &mut txn,
            trusted_machine,
            MeasurementApprovedType::Oneshot,
            None,
            None,
        )
        .await?;

        // Provisioning approval cannot override the operator's revocation.
        let later_report =
            db::measured_boot::report::new(&mut txn, machine.machine_id, &values).await?;
        let latest_journal =
            db::measured_boot::journal::get_latest_for_machine_id(&mut txn, machine.machine_id)
                .await?
                .unwrap();
        assert_eq!(latest_journal.report_id, later_report.report_id);
        assert_eq!(latest_journal.bundle_id, Some(first_bundle.bundle_id));
        assert_eq!(
            latest_journal.state,
            MeasurementMachineState::MeasuringFailed
        );
        assert_eq!(
            db::measured_boot::bundle::get_all(txn.as_mut())
                .await?
                .len(),
            1
        );
        assert_eq!(
            get_approval_for_machine_id(&mut *txn, trusted_machine)
                .await?
                .unwrap()
                .approval_id,
            approval.approval_id
        );

        let before_promotion = latest_journal.journal_id;

        // A more specific Active bundle must also preserve the revoked decision
        // when its creation updates journals for matching reports.
        let more_specific =
            db::measured_boot::report::create_active_bundle(&mut txn, &later_report, &None).await?;
        assert_eq!(more_specific.state, MeasurementBundleState::Active);
        assert_eq!(more_specific.values.len(), 5);
        let duplicate = db::measured_boot::bundle::exact_from_values(
            &mut txn,
            first_bundle.profile_id,
            &values,
        )
        .await?
        .expect("the five-value active bundle is an exact duplicate");
        assert_eq!(duplicate.bundle_id, more_specific.bundle_id);
        let latest_journal =
            db::measured_boot::journal::get_latest_for_machine_id(&mut txn, machine.machine_id)
                .await?
                .unwrap();
        assert_ne!(latest_journal.journal_id, before_promotion);
        assert_eq!(latest_journal.report_id, later_report.report_id);
        assert_eq!(latest_journal.bundle_id, Some(first_bundle.bundle_id));
        assert_eq!(
            latest_journal.state,
            MeasurementMachineState::MeasuringFailed
        );

        txn.commit().await?;

        // Submit a distinct report that contains both the five-value approved
        // bundle and the three-value revocation.
        let mut txn = pool.txn_begin().await?;
        let mut both = values.clone();
        both.push(PcrRegisterValue {
            pcr_register: 5,
            sha_any: "11".into(),
        });
        let contested = db::measured_boot::report::new(&mut txn, machine.machine_id, &both).await?;
        txn.commit().await?;
        let mut txn = pool.txn_begin().await?;
        let persisted =
            db::measured_boot::journal::get_latest_for_machine_id(&mut txn, machine.machine_id)
                .await?
                .unwrap();
        assert_eq!(persisted.report_id, contested.report_id);
        assert_eq!(persisted.bundle_id, Some(first_bundle.bundle_id));
        assert_eq!(persisted.state, MeasurementMachineState::MeasuringFailed);
        assert_eq!(
            get_approval_for_machine_id(&mut *txn, trusted_machine)
                .await?
                .unwrap()
                .approval_id,
            approval.approval_id
        );

        // Two of the three revoked register/digest pairs still match. The new
        // collection can use the outstanding enrollment approval.
        let mut partial_values = values.clone();
        partial_values[0].sha_any = "hh".to_string();
        let partial_report =
            db::measured_boot::report::new(&mut txn, machine.machine_id, &partial_values).await?;
        let latest_journal =
            db::measured_boot::journal::get_latest_for_machine_id(&mut txn, machine.machine_id)
                .await?
                .unwrap();
        assert_eq!(latest_journal.report_id, partial_report.report_id);
        assert_eq!(latest_journal.state, MeasurementMachineState::Measured);
        let approved_bundle =
            db::measured_boot::bundle::from_id(&mut txn, latest_journal.bundle_id.unwrap()).await?;
        assert_eq!(approved_bundle.state, MeasurementBundleState::Active);
        assert_eq!(
            pcr_register_values_to_map(&approved_bundle.pcr_values())?,
            pcr_register_values_to_map(&partial_values)?
        );
        assert!(
            get_approval_for_machine_id(&mut *txn, trusted_machine)
                .await?
                .is_none()
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn discovery_waits_for_the_evaluated_report_to_commit(
        pool: sqlx::PgPool,
    ) -> eyre::Result<()> {
        let mut setup = pool.txn_begin().await?;
        let machine = create_test_machine(
            &mut setup,
            "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530",
            &load_topology_json("dell_r750.json"),
        )
        .await?;
        setup.commit().await?;

        let id = machine.machine_id;
        let mut reporting = pool.txn_begin().await?;
        db::measured_boot::report::new(
            &mut reporting,
            id,
            &[PcrRegisterValue {
                pcr_register: 0,
                sha_any: "aa".into(),
            }],
        )
        .await?;
        let blocker = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(reporting.as_mut())
            .await?;
        let mut discovery = pool.txn_begin().await?;
        {
            let update = db::machine_topology::update_firmware_version_by_machine_id(
                discovery.as_mut(),
                &id,
                "updated-bmc",
                "updated-bios",
            );
            tokio::pin!(update);
            tokio::select! {
                result = &mut update => panic!("discovery finished before report commit: {result:?}"),
                _ = crate::tests::wait_for_blocked_query(&pool, blocker, "UPDATE machine_topologies") => {}
            }
            reporting.commit().await?;
            update.await?;
        }
        discovery.commit().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn overlapping_submissions_record_the_same_approved_bundle(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut setup = pool.txn_begin().await?;
        let machine = create_test_machine(
            &mut setup,
            "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530",
            &load_topology_json("dell_r750.json"),
        )
        .await?;
        let id = machine.machine_id;
        let trusted = TrustedMachineId::MachineId(id);
        let values = [PcrRegisterValue {
            pcr_register: 0,
            sha_any: "aa".into(),
        }];
        let pending = db::measured_boot::report::new(&mut setup, id, &values).await?;
        insert_into_approved_machines(
            &mut setup,
            trusted,
            MeasurementApprovedType::Oneshot,
            None,
            None,
        )
        .await?;
        setup.commit().await?;

        let mut first = pool.txn_begin().await?;
        db::measured_boot::report::new(&mut first, id, &values).await?;
        let approved = db::measured_boot::journal::get_latest_for_machine_id(&mut first, id)
            .await?
            .unwrap()
            .bundle_id
            .unwrap();
        let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(first.as_mut())
            .await?;
        let mut second = pool.txn_begin().await?;
        let second_report = {
            let submit = db::measured_boot::report::new(&mut second, id, &values);
            tokio::pin!(submit);
            tokio::select! {
                result = &mut submit => panic!("second submission finished before the first committed: {result:?}"),
                _ = crate::tests::wait_for_blocked_query(&pool, blocker_pid, "UPDATE measurement_reports") => {}
            }
            first.commit().await?;
            submit.await?
        };
        second.commit().await?;

        let mut reader = PgPoolReader::from(pool);
        let current = db::measured_boot::journal::get_latest_for_machine_id(&mut reader, id)
            .await?
            .unwrap();
        assert_eq!(second_report.report_id, pending.report_id);
        assert_eq!(current.report_id, pending.report_id);
        assert_eq!(current.bundle_id, Some(approved));
        assert_eq!(current.state, MeasurementMachineState::Measured);
        assert!(
            get_approval_for_machine_id(&mut reader, trusted)
                .await?
                .is_none()
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_reports_share_a_profile_and_wait_for_its_revocation(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut setup = pool.txn_begin().await?;
        let topology = load_topology_json("dell_r750.json");
        let first = create_test_machine(
            &mut setup,
            "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530",
            &topology,
        )
        .await?;
        let second = create_test_machine(
            &mut setup,
            "fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30",
            &topology,
        )
        .await?;
        let values = [PcrRegisterValue {
            pcr_register: 0,
            sha_any: "aa".into(),
        }];
        let report = db::measured_boot::report::new(&mut setup, first.machine_id, &values).await?;
        let bundle =
            db::measured_boot::report::create_active_bundle(&mut setup, &report, &None).await?;
        setup.commit().await?;

        let mut first_report = pool.txn_begin().await?;
        db::measured_boot::report::new(&mut first_report, first.machine_id, &values).await?;
        let mut second_report = pool.txn_begin().await?;
        // The other machine can finish a report while the first holds its profile lock.
        sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(second_report.as_mut())
            .await?;
        db::measured_boot::report::new(&mut second_report, second.machine_id, &values).await?;
        let before = db::measured_boot::journal::get_latest_for_machine_id(
            &mut second_report,
            second.machine_id,
        )
        .await?
        .unwrap();
        assert_eq!(before.profile_id, Some(bundle.profile_id));
        assert_eq!(before.state, MeasurementMachineState::Measured);
        second_report.commit().await?;
        first_report.commit().await?;

        let mut revoking = pool.txn_begin().await?;
        db::measured_boot::bundle::set_state_for_id(
            &mut revoking,
            bundle.bundle_id,
            MeasurementBundleState::Revoked,
        )
        .await?;
        let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(revoking.as_mut())
            .await?;
        let mut reporting = pool.txn_begin().await?;
        let updated = [
            values[0].clone(),
            PcrRegisterValue {
                pcr_register: 1,
                sha_any: "bb".into(),
            },
        ];
        let submitted = {
            let submit =
                db::measured_boot::report::new(&mut reporting, second.machine_id, &updated);
            tokio::pin!(submit);
            tokio::select! {
                result = &mut submit => panic!("report finished before revocation committed: {result:?}"),
                _ = crate::tests::wait_for_blocked_query(&pool, blocker_pid, "FOR SHARE") => {}
            }
            revoking.commit().await?;
            submit.await?
        };
        reporting.commit().await?;
        let latest = db::measured_boot::journal::get_latest_for_machine_id(
            &mut PgPoolReader::from(pool.clone()),
            second.machine_id,
        )
        .await?
        .unwrap();
        assert_ne!(submitted.report_id, before.report_id);
        assert_eq!(latest.report_id, submitted.report_id);
        assert_eq!(latest.bundle_id, Some(bundle.bundle_id));
        assert_eq!(latest.state, MeasurementMachineState::MeasuringFailed);
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_max_reports_limit(pool: sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let env = create_test_env(pool.clone()).await;
        let machine_1 = create_test_machine(
            &mut txn,
            "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530",
            &load_topology_json("dell_r750.json"),
        )
        .await?;

        let machine_2 = create_test_machine(
            &mut txn,
            "fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30",
            &load_topology_json("dell_r750.json"),
        )
        .await?;

        let mut inserted_report_ids = Vec::<MeasurementReportId>::new();
        // create 260*2 reports, saving their report_ids in a vector
        for i in 0..260 {
            // generate random values to count as separate reports
            let rng = rand::rng();

            let mut random_str: String = rng
                .sample_iter(&rand::distr::Alphanumeric)
                .take(7)
                .map(char::from)
                .collect();

            write!(random_str, "{i}").unwrap();

            let values: Vec<PcrRegisterValue> = vec![
                PcrRegisterValue {
                    pcr_register: 0,
                    sha_any: random_str,
                },
                PcrRegisterValue {
                    pcr_register: 1,
                    sha_any: "bb".to_string(),
                },
                PcrRegisterValue {
                    pcr_register: 2,
                    sha_any: "cc".to_string(),
                },
                PcrRegisterValue {
                    pcr_register: 3,
                    sha_any: "dd".to_string(),
                },
                PcrRegisterValue {
                    pcr_register: 4,
                    sha_any: "ee".to_string(),
                },
                PcrRegisterValue {
                    pcr_register: 5,
                    sha_any: "ff".to_string(),
                },
                PcrRegisterValue {
                    pcr_register: 6,
                    sha_any: "gg".to_string(),
                },
            ];

            let report =
                db::measured_boot::report::new(&mut txn, machine_1.machine_id, &values).await?;
            inserted_report_ids.push(report.report_id);
            let report =
                db::measured_boot::report::new(&mut txn, machine_2.machine_id, &values).await?;
            inserted_report_ids.push(report.report_id);
        }

        // make sure 520 reports have been stored
        let inserted_reports = db::measured_boot::report::get_all(txn.as_mut()).await?;
        assert_eq!(inserted_reports.len(), 520);

        // since the trim operation happens in a separate transaction, we need to commit
        // the current transaction
        txn.commit().await.ok();

        // now trim the table and verify that it has been trimmed down to 500
        let request = tonic::Request::new(rpc::forge::TrimTableRequest {
            target: rpc::forge::TrimTableTarget::MeasuredBoot as i32,
            keep_entries: 250,
        });

        let response = env.api.trim_table(request).await?;
        assert_eq!(response.into_inner().total_deleted, 20.to_string());

        // make sure 500 are remaining
        let remaining_reports =
            db::measured_boot::report::get_all(&mut PgPoolReader::from(pool)).await?;
        assert_eq!(remaining_reports.len(), 500);

        // now make sure the first 20 reports are already gone and the rest are still in
        let remaining_reports_as_set: HashSet<MeasurementReportId> =
            remaining_reports.iter().map(|e| e.report_id).collect();
        // the first 20 report_ids will not be in the all_reports, the rest will be
        for report_id in inserted_report_ids.iter().take(20) {
            assert!(!remaining_reports_as_set.contains(report_id));
        }

        for report_id in inserted_report_ids.iter().skip(20) {
            assert!(remaining_reports_as_set.contains(report_id));
        }

        Ok(())
    }
}
