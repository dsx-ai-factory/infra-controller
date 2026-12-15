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

//! tests/journal.rs
//!
//! Journal:
//! [ ] test_journal_crudl: Make sure basic CRUDL works as expected.

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use carbide_uuid::machine::MachineId;
    use carbide_uuid::measured_boot::{MeasurementReportId, MeasurementSystemProfileId};
    use db::TransactionVending as _;
    use measured_boot::records::MeasurementMachineState;

    #[crate::sqlx_test]
    async fn certificate_decision_uses_the_current_reports_identity(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use measured_boot::pcr::PcrRegisterValue;

        use crate::attestation::has_passed_attestation;
        use crate::measured_boot::tests::common::{create_test_machine, load_topology_json};

        let mut txn = pool.txn_begin().await?;
        let machine = create_test_machine(
            &mut txn,
            "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530",
            &load_topology_json("dell_r750.json"),
        )
        .await?;
        let id = machine.machine_id;
        db::attestation::ek_cert_verification_status::insert(
            txn.as_mut(),
            &[0xaa; 32],
            "test-ek",
            true,
            None,
            b"test-ca",
            "",
            id,
        )
        .await?;
        let mut values = vec![PcrRegisterValue {
            pcr_register: 0,
            sha_any: "aa".into(),
        }];
        let seed = db::measured_boot::report::new(&mut txn, id, &values).await?;
        let bundle =
            db::measured_boot::report::create_active_bundle(&mut txn, &seed, &None).await?;

        // PCR 0 matches the approved bundle. PCR 1 distinguishes the two reports.
        values.push(PcrRegisterValue {
            pcr_register: 1,
            sha_any: "bb".into(),
        });
        let first = db::measured_boot::report::new(&mut txn, id, &values).await?;
        let first_entry = db::measured_boot::journal::get_latest_for_machine_id(&mut txn, id)
            .await?
            .expect("first report has a journal entry");
        assert_eq!(first_entry.bundle_id, Some(bundle.bundle_id));
        assert!(has_passed_attestation(&mut txn, &id, &first.report_id).await?);

        values[1].sha_any = "cc".into();
        let second = db::measured_boot::report::new(&mut txn, id, &values).await?;
        let second_entry = db::measured_boot::journal::get_latest_for_machine_id(&mut txn, id)
            .await?
            .expect("second report has a journal entry");
        assert_eq!(second_entry.bundle_id, Some(bundle.bundle_id));
        assert_ne!(first.report_id, second.report_id);
        assert!(has_passed_attestation(&mut txn, &id, &second.report_id).await?);
        assert!(!has_passed_attestation(&mut txn, &id, &first.report_id).await?);

        let repeated = db::measured_boot::report::new(&mut txn, id, &values).await?;
        assert_eq!(repeated.report_id, second.report_id);
        assert!(has_passed_attestation(&mut txn, &id, &repeated.report_id).await?);

        db::attestation::ek_cert_verification_status::update_ca_verification_status(
            txn.as_mut(),
            &[0xaa; 32],
            false,
            None,
        )
        .await?;
        assert!(!has_passed_attestation(&mut txn, &id, &repeated.report_id).await?);
        Ok(())
    }

    // test_journal_crudl makes sure database constraints
    // are honored for inserting new journal entries.
    #[crate::sqlx_test]
    async fn test_journal_crudl(pool: sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id =
            MachineId::from_str("fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530")?;
        let report_id = MeasurementReportId::new();
        let profile_id = MeasurementSystemProfileId::new();
        let journal = db::measured_boot::journal::new(
            &mut txn,
            machine_id,
            report_id,
            Some(profile_id),
            None,
            MeasurementMachineState::Discovered,
        )
        .await;

        assert!(journal.is_err());
        Ok(())
    }
}
