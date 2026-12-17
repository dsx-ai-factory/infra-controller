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
pub(in crate::tests) mod tests {

    use std::str::FromStr;

    use carbide_uuid::machine::MachineId;
    use common::api_fixtures::{TestEnv, create_test_env};
    use db::attestation::{ek_cert_verification_status, tpm_ca_certs};
    use db::{ObjectColumnFilter, TransactionVending as _};
    use model::hardware_info::{HardwareInfo, TpmEkCertificate};
    use model::machine::machine_id::from_hardware_info;
    use model::network_segment;
    use sha2::{Digest, Sha256};

    use crate::attestation::tpm_ca_cert::match_update_existing_ek_cert_status_against_ca;
    use crate::attestation::{
        extract_ca_fields, get_ek_cert_by_machine_id, match_insert_new_ek_cert_status_against_ca,
    };
    use crate::test_support::tpm::{OTHER_TPM, TEST_TPM};
    use crate::tests::common;

    #[crate::sqlx_test]
    async fn test_get_ek_cert_by_machine_id_machine_not_found_returns_error(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let host_id =
            MachineId::from_str("fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530")
                .unwrap();

        let mut txn = env.pool.txn_begin().await.unwrap();

        match get_ek_cert_by_machine_id(&mut txn, &host_id).await {
            Err(e) => assert_eq!(
                e.to_string(),
                "internal error: machine with id fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530 not found"
            ),
            _ => panic!("Failed: should have returned an error"),
        }
        txn.rollback().await.unwrap();
    }

    #[crate::sqlx_test]
    async fn test_get_ek_cert_by_machine_hw_info_not_found_returns_error(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // We can't use the fixture created Machine here, since it already has a topology attached
        // therefore we create a new one
        let env = create_test_env(pool).await;
        let host_config = env.managed_host_config();
        let dpu = host_config.get_and_assert_single_dpu();

        let mut txn = env.pool.txn_begin().await?;

        let segment = db::network_segment::find_by(
            txn.as_mut(),
            ObjectColumnFilter::One(db::network_segment::IdColumn, env.admin_segment_ref()),
            network_segment::NetworkSegmentSearchConfig::default(),
        )
        .await
        .unwrap()
        .remove(0);

        let iface = db::machine_interface::create(
            &mut txn,
            std::slice::from_ref(&segment),
            &dpu.host_mac_address,
            true,
            model::address_selection_strategy::AddressSelectionStrategy::NextAvailableIp,
            None,
        )
        .await
        .unwrap();

        // hardware_info is never inserted via db::machine_topology::create_or_update thus triggering an error
        let hardware_info = HardwareInfo::from(&host_config);
        let machine_id = from_hardware_info(&hardware_info).unwrap();
        let _machine = db::machine::get_or_create(&mut txn, None, &machine_id, &iface)
            .await
            .unwrap();

        txn.commit().await?;

        let mut txn: db::Transaction<'_> = env.pool.txn_begin().await?;

        match get_ek_cert_by_machine_id(&mut txn, &machine_id).await {
            Err(e) => assert_eq!(e.to_string(), "internal error: hardware info not found"),
            _ => panic!("Failed: should have returned an error"),
        }

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_get_ek_cert_by_machine_tpm_ek_cert_not_found_returns_error(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // We can't use the fixture created Machine here, since it already has a topology attached
        // therefore we create a new one
        let env = create_test_env(pool).await;
        let host_config = env.managed_host_config();
        let dpu = host_config.get_and_assert_single_dpu();

        let mut txn = env.pool.txn_begin().await?;

        let segment = db::network_segment::find_by(
            txn.as_mut(),
            ObjectColumnFilter::One(db::network_segment::IdColumn, env.admin_segment_ref()),
            network_segment::NetworkSegmentSearchConfig::default(),
        )
        .await
        .unwrap()
        .remove(0);

        let iface = db::machine_interface::create(
            &mut txn,
            std::slice::from_ref(&segment),
            &dpu.host_mac_address,
            true,
            model::address_selection_strategy::AddressSelectionStrategy::NextAvailableIp,
            None,
        )
        .await
        .unwrap();
        let mut hardware_info = HardwareInfo::from(&host_config);
        let machine_id = from_hardware_info(&hardware_info).unwrap();
        let machine = db::machine::get_or_create(&mut txn, None, &machine_id, &iface)
            .await
            .unwrap();

        txn.commit().await?;

        let mut txn: db::Transaction<'_> = env.pool.txn_begin().await?;

        // set ek cert to None to trigger an error
        hardware_info.tpm_ek_certificate = None;
        db::machine_topology::create_or_update(&mut txn, &machine.id, &hardware_info).await?;

        txn.commit().await?;

        let mut txn: db::Transaction<'_> = env.pool.txn_begin().await?;

        match get_ek_cert_by_machine_id(&mut txn, &machine_id).await {
            Err(e) => assert_eq!(
                e.to_string(),
                "internal error: TPM EK certificate not found"
            ),
            _ => panic!("Failed: should have returned an error"),
        }

        txn.rollback().await?;
        Ok(())
    }

    #[test]
    fn test_extract_ca_fields_invalid_cert_returns_error() {
        let random_bytes: &[u8] = &[12, 34, 45];
        match extract_ca_fields(random_bytes) {
            Err(e) => assert_eq!(
                e.to_string(),
                "argument is invalid: could not parse CA cert: Parsing Error: NomError(Eof)"
            ),
            _ => panic!("Failed: expected an error to be returned!"),
        }
    }

    #[crate::sqlx_test]
    async fn test_match_insert_new_ek_cert_status_against_ca_invalid_ek_cert_returns_error(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = create_test_env(pool).await;
        let host_id =
            MachineId::from_str("fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530")
                .unwrap();

        let mut txn = env.pool.txn_begin().await.unwrap();

        // corrupt certificate
        let ek_cert_corrupted = truncated_der(TEST_TPM.ek_cert());

        let ek_cert = TpmEkCertificate::from(ek_cert_corrupted.to_vec());

        match match_insert_new_ek_cert_status_against_ca(&mut txn, &ek_cert, &host_id).await {
            Err(e) => assert_eq!(
                e.to_string(),
                "argument is invalid: could not parse EK cert: Parsing Error: NomError(Eof)"
            ),
            _ => panic!("Failed: should have rertuned an error"),
        }

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_match_insert_new_ek_cert_status_against_ca_invalid_ca_cert_returns_error(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = create_test_env(pool).await;
        let host_id =
            MachineId::from_str("fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530")
                .unwrap();

        let mut txn = env.pool.txn_begin().await.unwrap();

        seed_ca_for_test_ek(&mut txn, truncated_der(TEST_TPM.ca_cert())).await?;

        let ek_cert = TpmEkCertificate::from(TEST_TPM.ek_cert().to_vec());

        match match_insert_new_ek_cert_status_against_ca(&mut txn, &ek_cert, &host_id).await {
            Err(e) => assert_eq!(
                e.to_string(),
                "argument is invalid: could not parse CA cert: Parsing Error: NomError(Eof)"
            ),
            _ => panic!("Failed: should have rertuned an error"),
        }

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_match_insert_new_ek_cert_status_against_ca_wrong_ca_cert_should_not_match_ek(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = create_test_env(pool).await;
        let host_id =
            MachineId::from_str("fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530")
                .unwrap();

        let mut txn = env.pool.txn_begin().await.unwrap();

        seed_ca_for_test_ek(&mut txn, OTHER_TPM.ca_cert()).await?;

        let ek_cert = TpmEkCertificate::from(TEST_TPM.ek_cert().to_vec());

        if match_insert_new_ek_cert_status_against_ca(&mut txn, &ek_cert, &host_id)
            .await
            .is_err()
        {
            panic!("Failed: should not have rertuned an error");
        }

        txn.commit().await?;

        let ek_cert_status = ek_cert_verification_status::get_by_machine_id(&env.pool, host_id)
            .await
            .expect("Failed: could not make a look up for EkCertVerificationStatus in DB")
            .expect("Failed: could not find EkCertVerificationStatus for given machine in DB");

        assert!(!ek_cert_status.signing_ca_found);

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_match_insert_new_ek_cert_status_against_ca_no_ca_found_should_not_match_ek(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = create_test_env(pool).await;
        let host_id =
            MachineId::from_str("fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530")
                .unwrap();

        let mut txn: db::Transaction<'_> = env.pool.txn_begin().await.unwrap();

        let ek_cert = TpmEkCertificate::from(TEST_TPM.ek_cert().to_vec());

        if match_insert_new_ek_cert_status_against_ca(&mut txn, &ek_cert, &host_id)
            .await
            .is_err()
        {
            panic!("Failed: should not have rertuned an error");
        }

        txn.commit().await?;

        let ek_cert_status = ek_cert_verification_status::get_by_machine_id(&env.pool, host_id)
            .await
            .expect("Failed: could not make a look up for EkCertVerificationStatus in DB")
            .expect("Failed: could not find EkCertVerificationStatus for given machine in DB");

        assert!(!ek_cert_status.signing_ca_found);

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_match_update_existing_ek_cert_against_ca_machine_id_not_found_returns_error(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // set up
        let env = create_test_env(pool).await;

        let machine_id =
            MachineId::from_str("fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530")
                .unwrap();

        let mut hasher = Sha256::new();
        hasher.update(TEST_TPM.ek_cert());
        let tpm_ek_cert_sha256 = hasher.finalize();

        let mut txn: db::Transaction<'_> = env.pool.txn_begin().await.unwrap();

        // execute and verify
        match match_update_existing_ek_cert_status_against_ca(
            &mut txn,
            23,
            OTHER_TPM.ca_cert(),
            &machine_id,
            &tpm_ek_cert_sha256,
        )
        .await
        {
            Ok(_) => panic!("Failed: should have returned an error!"),
            Err(e) => assert_eq!(
                e.to_string(),
                "internal error: machine with id fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530 not found"
            ),
        }

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_match_update_existing_ek_cert_against_ca_ek_cert_invalid_returns_error(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // set up
        let env = create_test_env(pool).await;
        // corrupt certificate
        let ek_cert_corrupted = truncated_der(TEST_TPM.ek_cert());

        let machine_id = create_machine_with_ek_cert(ek_cert_corrupted, &env).await?;

        let mut hasher = Sha256::new();
        hasher.update(TEST_TPM.ek_cert());
        let tpm_ek_cert_sha256 = hasher.finalize();

        let mut txn: db::Transaction<'_> = env.pool.txn_begin().await.unwrap();

        // execute and verify
        match match_update_existing_ek_cert_status_against_ca(
            &mut txn,
            23,
            OTHER_TPM.ca_cert(),
            &machine_id,
            &tpm_ek_cert_sha256,
        )
        .await
        {
            Ok(_) => panic!("Failed: should have returned an error!"),
            Err(e) => assert_eq!(
                e.to_string(),
                "internal error: could not parse EK cert: Parsing Error: NomError(Eof)"
            ),
        }

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_match_update_existing_ek_cert_against_ca_ca_cert_invalid_returns_error(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // set up
        let env = create_test_env(pool).await;
        // corrupt certificate
        let mut ca_cert_corrupted = OTHER_TPM.ca_cert().to_vec();
        ca_cert_corrupted[0] = 29;

        let machine_id = create_machine_with_ek_cert(TEST_TPM.ek_cert(), &env).await?;

        let mut hasher = Sha256::new();
        hasher.update(TEST_TPM.ek_cert());
        let tpm_ek_cert_sha256 = hasher.finalize();

        let mut txn: db::Transaction<'_> = env.pool.txn_begin().await.unwrap();

        // execute and verify
        match match_update_existing_ek_cert_status_against_ca(
            &mut txn,
            23,
            &ca_cert_corrupted,
            &machine_id,
            &tpm_ek_cert_sha256,
        )
        .await
        {
            Ok(_) => panic!("Failed: should have returned an error!"),
            Err(e) => assert_eq!(
                e.to_string(),
                "internal error: could not parse CA cert: Parsing Error: Der(UnexpectedTag { expected: Some(Tag(16)), actual: Tag(29) })"
            ),
        }

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_match_update_existing_ek_cert_status_against_ca_signature_not_verified_should_not_change_record(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // set up - create a machine with ek cert
        //        - call match_insert to add the cert status
        let env = create_test_env(pool).await;

        let machine_id = create_machine_with_ek_cert(TEST_TPM.ek_cert(), &env).await?;

        let ek_cert = TpmEkCertificate::from(TEST_TPM.ek_cert().to_vec());

        let mut txn: db::Transaction<'_> = env.pool.txn_begin().await.unwrap();

        if match_insert_new_ek_cert_status_against_ca(&mut txn, &ek_cert, &machine_id)
            .await
            .is_err()
        {
            panic!("Failed: should not have rertuned an error");
        }

        txn.commit().await?;

        // execute - call with unmatching ek
        let mut txn: db::Transaction<'_> = env.pool.txn_begin().await.unwrap();

        let mut hasher = Sha256::new();
        hasher.update(TEST_TPM.ek_cert());
        let tpm_ek_cert_sha256 = hasher.finalize();

        match_update_existing_ek_cert_status_against_ca(
            &mut txn,
            23,
            OTHER_TPM.ca_cert(),
            &machine_id,
            &tpm_ek_cert_sha256,
        )
        .await?;

        txn.commit().await?;

        // verify - make sql query, ek status should remain unmatched
        let mut txn: db::Transaction<'_> = env.pool.txn_begin().await.unwrap();
        let query = "SELECT * from ek_cert_verification_status;";
        let all_ek_cert_statuses =
            sqlx::query_as::<_, model::attestation::EkCertVerificationStatus>(query)
                .fetch_all(&mut *txn)
                .await?;

        txn.rollback().await?;

        assert_eq!(all_ek_cert_statuses.len(), 1);
        assert!(!all_ek_cert_statuses[0].signing_ca_found);

        Ok(())
    }

    fn truncated_der(der: &[u8]) -> &[u8] {
        &der[..der.len() - 1]
    }

    async fn seed_ca_for_test_ek(
        txn: &mut db::Transaction<'_>,
        ca_der: &[u8],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (not_before, not_after, issuer) = extract_ca_fields(TEST_TPM.ca_cert())?;
        // The CA lookup must find the row before rejecting its DER or signature.
        tpm_ca_certs::insert(txn, &not_before, &not_after, ca_der, &issuer).await?;
        Ok(())
    }

    async fn create_machine_with_ek_cert(
        ek_cert: &[u8],
        env: &TestEnv,
    ) -> Result<MachineId, Box<dyn std::error::Error>> {
        let mut host_config = env.managed_host_config();
        host_config.tpm_ek_cert = TpmEkCertificate::from(ek_cert.to_vec());
        let dpu = host_config.get_and_assert_single_dpu();

        let mut txn = env.pool.txn_begin().await?;

        let segment = db::network_segment::find_by(
            txn.as_mut(),
            ObjectColumnFilter::One(db::network_segment::IdColumn, env.admin_segment_ref()),
            network_segment::NetworkSegmentSearchConfig::default(),
        )
        .await
        .unwrap()
        .remove(0);

        let iface = db::machine_interface::create(
            &mut txn,
            std::slice::from_ref(&segment),
            &dpu.host_mac_address,
            true,
            model::address_selection_strategy::AddressSelectionStrategy::NextAvailableIp,
            None,
        )
        .await
        .unwrap();
        let hardware_info = HardwareInfo::from(&host_config);
        let machine_id = from_hardware_info(&hardware_info).unwrap();
        let machine = db::machine::get_or_create(&mut txn, None, &machine_id, &iface)
            .await
            .unwrap();

        txn.commit().await?;

        let mut txn = env.pool.txn_begin().await?;

        db::machine_topology::create_or_update(&mut txn, &machine.id, &hardware_info).await?;

        txn.commit().await?;

        Ok(machine_id)
    }
}
