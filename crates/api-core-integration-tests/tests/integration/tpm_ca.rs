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

mod synthetic;

use carbide_api_core::test_support::fixture_config::FixtureDefault as _;
use carbide_api_core::test_support::tpm::{OTHER_TPM, TEST_TPM};
use carbide_test_harness::prelude::*;
use carbide_uuid::machine::MachineId;
use db::attestation::ek_cert_verification_status;
use model::attestation::EkCertVerificationStatus;
use model::hardware_info::TpmEkCertificate;
use model::test_support::ManagedHostConfig;
use rpc::forge::{MachineDiscoveryInfo, TpmCaCert, TpmCaCertId};

use self::synthetic::{CHAIN_A, CHAIN_B};
use super::tpm_common::DiscoveryNetwork;

#[sqlx_test]
async fn test_tpm_add_ca_cert_no_ek_present_should_insert_ca_in_db(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // set up
    // The stored CA subject must match the issuer encoded in the EK certificate.
    let (_, ek) = x509_parser::parse_x509_certificate(CHAIN_A.ek.der())?;
    let ca_cert_subject_expected = ek.issuer().as_raw();

    let env = TestHarness::builder(pool).build().await;

    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: CHAIN_A.ca.der().to_vec(),
    });

    // execute
    env.api()
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert");

    // verify
    let mut txn = env.db_txn().await;
    let all_ca_certs =
        sqlx::query_as::<_, model::attestation::TpmCaCert>("SELECT * FROM tpm_ca_certs")
            .fetch_all(&mut *txn)
            .await?;
    txn.rollback().await?;

    assert_eq!(all_ca_certs.len(), 1);

    assert_eq!(all_ca_certs[0].cert_subject, ca_cert_subject_expected);
    assert_eq!(all_ca_certs[0].ca_cert_der, CHAIN_A.ca.der().as_ref());
    assert_eq!(all_ca_certs[0].not_valid_after.timestamp(), 2_191_723_506);
    assert_eq!(all_ca_certs[0].not_valid_before.timestamp(), 1_582_963_750);

    Ok(())
}

#[sqlx_test]
async fn test_tpm_add_ca_cert_with_two_eks_present_should_update_one_ek(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // set up - create machine and insert to ek statuses into db
    let env = TestHarness::builder(pool).build().await;

    let network = DiscoveryNetwork::new(&env).await;
    let matched_host = discover_ek(&env, &network, TEST_TPM.ek_cert()).await?;
    let unmatched_host = discover_ek(&env, &network, OTHER_TPM.ek_cert()).await?;

    // execute
    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: TEST_TPM.ca_cert().to_vec(),
    });

    env.api()
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert");

    // verify
    let all_ek_cert_statuses = ek_statuses(&env).await?;

    assert_eq!(all_ek_cert_statuses.len(), 2);

    for (host, signing_ca_found) in [(unmatched_host, false), (matched_host, true)] {
        let status = all_ek_cert_statuses
            .iter()
            .find(|status| status.machine_id == host)
            .expect("discovered machine has an EK status");
        assert_eq!(status.signing_ca_found, signing_ca_found);
    }

    Ok(())
}

#[sqlx_test]
async fn test_tpm_show_ca_certs_returns_two_ca_certs_from_db(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // set up - insert two ca certs
    let env = TestHarness::builder(pool).build().await;

    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: CHAIN_A.ca.der().to_vec(),
    });

    env.api()
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert");

    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: CHAIN_B.ca.der().to_vec(),
    });

    env.api()
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert");

    // execute - try to get those two certs back

    let show_ca_certs_request = tonic::Request::new(());
    let ca_certs = env
        .api()
        .tpm_show_ca_certs(show_ca_certs_request)
        .await?
        .into_inner();

    // verify
    let mut roots = ca_certs.tpm_ca_cert_details;
    roots.sort_by(|a, b| a.ca_cert_subject.cmp(&b.ca_cert_subject));
    let [root_a, root_b] = roots.as_slice() else {
        panic!("expected both test roots");
    };
    assert_eq!(
        root_a.ca_cert_subject,
        "CN=Test Root A, O=Example Lab, C=US"
    );
    assert_eq!(root_a.not_valid_before, "Sat, 29 Feb 2020 08:09:10 +0000");
    assert_eq!(root_a.not_valid_after, "Wed, 15 Jun 2039 04:05:06 +0000");

    assert_eq!(
        root_b.ca_cert_subject,
        "CN=Test Root B, O=Example Lab, C=US"
    );
    assert_eq!(root_b.not_valid_before, "Tue, 12 Jan 2021 00:00:00 +0000");
    assert_eq!(root_b.not_valid_after, "Thu, 29 Feb 2052 00:00:00 +0000");

    Ok(())
}

#[sqlx_test]
async fn tpm_show_ca_certs_preserves_a_multi_valued_rdn(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // rcgen emits one attribute per RDN. Seed the stored subject directly to
    // exercise the RPC's formatting of two attributes in a single RDN.
    let subject = synthetic::grouped_subject();
    let env = TestHarness::builder(pool).build().await;
    let valid_from = chrono::DateTime::from_timestamp(1_582_963_750, 0).unwrap();
    let valid_until = chrono::DateTime::from_timestamp(2_191_723_506, 0).unwrap();
    let mut txn = env.db_txn().await;
    db::attestation::tpm_ca_certs::insert(
        &mut txn,
        &valid_from,
        &valid_until,
        CHAIN_A.ca.der(),
        &subject,
    )
    .await?;
    txn.commit().await?;

    let response = env
        .api()
        .tpm_show_ca_certs(tonic::Request::new(()))
        .await?
        .into_inner();
    assert_eq!(response.tpm_ca_cert_details.len(), 1);
    assert_eq!(
        response.tpm_ca_cert_details[0].ca_cert_subject,
        "CN=Grouped CA + O=Example Lab"
    );
    Ok(())
}

#[sqlx_test]
async fn test_tpm_show_ca_certs_returns_zero_ca_certs_from_db(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool).build().await;

    let show_ca_certs_request = tonic::Request::new(());
    let ca_certs = env
        .api()
        .tpm_show_ca_certs(show_ca_certs_request)
        .await?
        .into_inner();

    // verify
    assert_eq!(ca_certs.tpm_ca_cert_details.len(), 0);

    Ok(())
}

#[sqlx_test]
async fn test_tpm_show_unmatched_ek_cert_with_two_unmatched_present_returns_two_eks(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // set up - create machine and insert to ek statuses into db
    let env = TestHarness::builder(pool).build().await;

    let network = DiscoveryNetwork::new(&env).await;
    discover_ek(&env, &network, CHAIN_A.ek.der()).await?;
    discover_ek(&env, &network, CHAIN_B.ek.der()).await?;

    // execute
    let show_ek_certs_request = tonic::Request::new(());
    let ek_certs = env
        .api()
        .tpm_show_unmatched_ek_certs(show_ek_certs_request)
        .await?
        .into_inner();

    // verify
    assert_eq!(ek_certs.tpm_ek_cert_statuses.len(), 2);

    let statuses = &ek_certs.tpm_ek_cert_statuses;
    let find = |serial: &str| {
        statuses
            .iter()
            .find(|ek| ek.serial_num == serial)
            .expect("expected EK serial")
    };
    let ek_a = find("12:34");
    let ek_b = find("00:f8:90");

    assert_eq!(ek_a.issuer, "CN=Test Root A, O=Example Lab, C=US");
    assert_eq!(ek_b.issuer, "CN=Test Root B, O=Example Lab, C=US");

    assert_eq!(
        ek_a.issuer_ca_url(),
        "https://pki.example.test/Test Root A.cer"
    );
    assert_eq!(
        ek_b.issuer_ca_url(),
        "https://pki.example.test/Test Root B.cer"
    );

    Ok(())
}

#[sqlx_test]
async fn test_tpm_show_unmatched_ek_cert_one_matched_one_unmatched_return_unmatched(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // set up - create machine and insert to ek statuses into db, then add CA cert
    let env = TestHarness::builder(pool).build().await;

    let network = DiscoveryNetwork::new(&env).await;
    discover_ek(&env, &network, CHAIN_A.ek.der()).await?;
    discover_ek(&env, &network, CHAIN_B.ek.der()).await?;

    // execute - before making a match
    let show_ek_certs_request = tonic::Request::new(());
    let ek_statuses = env
        .api()
        .tpm_show_unmatched_ek_certs(show_ek_certs_request)
        .await?
        .into_inner();

    assert_eq!(ek_statuses.tpm_ek_cert_statuses.len(), 2);

    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: CHAIN_A.ca.der().to_vec(),
    });

    // this will match one of the ek certs, so that there will be only one unmatched ek left
    env.api()
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert");

    let show_ek_certs_request = tonic::Request::new(());
    let ek_statuses = env
        .api()
        .tpm_show_unmatched_ek_certs(show_ek_certs_request)
        .await?
        .into_inner();

    // verify
    assert_eq!(ek_statuses.tpm_ek_cert_statuses.len(), 1);

    let unmatched_ek = &ek_statuses.tpm_ek_cert_statuses[0];

    assert_eq!(unmatched_ek.serial_num, "00:f8:90");

    assert_eq!(unmatched_ek.issuer, "CN=Test Root B, O=Example Lab, C=US");

    assert_eq!(
        unmatched_ek.issuer_ca_url(),
        "https://pki.example.test/Test Root B.cer"
    );

    Ok(())
}

#[sqlx_test]
async fn test_tpm_delete_ca_cert_two_ca_present_should_delete_one_ca_only(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // set up - insert two ca certs
    let env = TestHarness::builder(pool).build().await;

    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: TEST_TPM.ca_cert().to_vec(),
    });

    env.api()
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert");

    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: OTHER_TPM.ca_cert().to_vec(),
    });

    env.api()
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert");

    // get the list of ca certs and extract their ids
    let show_ca_certs_request = tonic::Request::new(());
    let ca_certs = env
        .api()
        .tpm_show_ca_certs(show_ca_certs_request)
        .await?
        .into_inner();

    assert_eq!(ca_certs.tpm_ca_cert_details.len(), 2);

    let ca_cert_id_to_delete = ca_certs.tpm_ca_cert_details[0].ca_cert_id;
    let ca_cert_id_to_keep = ca_certs.tpm_ca_cert_details[1].ca_cert_id;

    // execute - remove ca cert
    let delete_ca_certs_request = tonic::Request::new(TpmCaCertId {
        ca_cert_id: ca_cert_id_to_delete,
    });
    env.api()
        .tpm_delete_ca_cert(delete_ca_certs_request)
        .await?;

    // verify - show should return one remaining ca cert
    let show_ca_certs_request = tonic::Request::new(());
    let ca_certs = env
        .api()
        .tpm_show_ca_certs(show_ca_certs_request)
        .await?
        .into_inner();
    assert_eq!(ca_certs.tpm_ca_cert_details.len(), 1);
    assert_eq!(
        ca_certs.tpm_ca_cert_details[0].ca_cert_id,
        ca_cert_id_to_keep
    );

    Ok(())
}

#[sqlx_test]
async fn test_tpm_delete_ca_cert_one_ek_matched_one_unmatched_should_unmatch_one_ek(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // set up - insert ca, two eks, one ek is matched
    //          show ca to get its id
    // set up - create machine and insert to ek statuses into db, then add CA cert
    let env = TestHarness::builder(pool).build().await;

    let network = DiscoveryNetwork::new(&env).await;
    discover_ek(&env, &network, TEST_TPM.ek_cert()).await?;
    discover_ek(&env, &network, OTHER_TPM.ek_cert()).await?;

    // make sure we have two unmatched eks
    let show_unmatched_ek_certs_request = tonic::Request::new(());
    let ek_statuses = env
        .api()
        .tpm_show_unmatched_ek_certs(show_unmatched_ek_certs_request)
        .await?
        .into_inner();

    assert_eq!(ek_statuses.tpm_ek_cert_statuses.len(), 2);

    // add a ca cert - one of the eks should be matched now
    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: TEST_TPM.ca_cert().to_vec(),
    });

    env.api()
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert");

    // make sure we have only one unmatched ek
    let show_unmatched_ek_certs_request = tonic::Request::new(());
    let ek_statuses = env
        .api()
        .tpm_show_unmatched_ek_certs(show_unmatched_ek_certs_request)
        .await?
        .into_inner();

    assert_eq!(ek_statuses.tpm_ek_cert_statuses.len(), 1);

    // execute - delete that ca (first find out its ID)
    let show_ca_certs_request = tonic::Request::new(());
    let ca_certs = env
        .api()
        .tpm_show_ca_certs(show_ca_certs_request)
        .await?
        .into_inner();

    assert_eq!(ca_certs.tpm_ca_cert_details.len(), 1);

    let ca_cert_id_to_delete = ca_certs.tpm_ca_cert_details[0].ca_cert_id;

    let delete_ca_certs_request = tonic::Request::new(TpmCaCertId {
        ca_cert_id: ca_cert_id_to_delete,
    });
    env.api()
        .tpm_delete_ca_cert(delete_ca_certs_request)
        .await?;

    // verify - the delete must be successful and the matched ek should become unmatched
    // make sure we have two unmatched eks
    let show_unmatched_ek_certs_request = tonic::Request::new(());
    let ek_statuses = env
        .api()
        .tpm_show_unmatched_ek_certs(show_unmatched_ek_certs_request)
        .await?
        .into_inner();

    assert_eq!(ek_statuses.tpm_ek_cert_statuses.len(), 2);

    // make sure there are no more ca certs
    let show_ca_certs_request = tonic::Request::new(());
    let ca_certs = env
        .api()
        .tpm_show_ca_certs(show_ca_certs_request)
        .await?
        .into_inner();

    assert_eq!(ca_certs.tpm_ca_cert_details.len(), 0);

    Ok(())
}

#[sqlx_test]
async fn test_discover_machine_ca_present_should_insert_and_match_new_ek(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // set up - create dpu and hw info
    //          insert ca
    let env = TestHarness::builder(pool).build().await;
    let network = DiscoveryNetwork::new(&env).await;
    let discovery = host_discovery_request(&network, TEST_TPM.ek_cert()).await;

    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: TEST_TPM.ca_cert().to_vec(),
    });

    env.api()
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert");

    // execute
    let response = env
        .api()
        .discover_machine(tonic::Request::new(discovery))
        .await;

    // verify
    response.expect("Expected discover_machine to return Ok");

    let all_ek_cert_statuses = ek_statuses(&env).await?;

    assert_eq!(all_ek_cert_statuses.len(), 1);

    assert!(all_ek_cert_statuses[0].signing_ca_found);

    Ok(())
}

#[sqlx_test]
async fn test_discover_machine_ca_not_present_should_insert_new_unmatched_ek(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // set up - create dpu and hw info
    let env = TestHarness::builder(pool).build().await;
    let network = DiscoveryNetwork::new(&env).await;
    let discovery = host_discovery_request(&network, TEST_TPM.ek_cert()).await;

    // execute
    let response = env
        .api()
        .discover_machine(tonic::Request::new(discovery))
        .await;

    // verify
    response.expect("Expected discover_machine to return Ok");

    let all_ek_cert_statuses = ek_statuses(&env).await?;

    assert_eq!(all_ek_cert_statuses.len(), 1);

    assert!(!all_ek_cert_statuses[0].signing_ca_found);

    Ok(())
}

// Strictly speaking this is an impossible situation: if ca was inserted after ek
// then it would match on ca insertion, if ek was inserted after ca, then it could
// only be inserted via discover_machine, which was already tested above.
#[sqlx_test]
async fn test_discover_machine_ca_present_ek_present_should_update_and_match_existing_ek(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // set up - create dpu and hw info
    //          insert ca
    let env = TestHarness::builder(pool).build().await;
    let network = DiscoveryNetwork::new(&env).await;
    let discovery = host_discovery_request(&network, TEST_TPM.ek_cert()).await;

    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: TEST_TPM.ca_cert().to_vec(),
    });

    let cert_id_response = env
        .api()
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert")
        .into_inner();

    let response = env
        .api()
        .discover_machine(tonic::Request::new(discovery.clone()))
        .await;

    response.expect("Failed to call discover_machine first time");

    // now artificially unmatch the ek status
    let mut txn = env.db_txn().await;
    ek_cert_verification_status::unmatch_ca_verification_status(
        &mut txn,
        cert_id_response.id.unwrap().ca_cert_id,
    )
    .await?;

    txn.commit().await?;

    let all_ek_cert_statuses = ek_statuses(&env).await?;

    assert_eq!(all_ek_cert_statuses.len(), 1);

    assert!(!all_ek_cert_statuses[0].signing_ca_found);

    // execute
    let response = env
        .api()
        .discover_machine(tonic::Request::new(discovery))
        .await;

    // verify
    response.expect("Failed to call discover_machine second time");

    let all_ek_cert_statuses = ek_statuses(&env).await?;

    assert_eq!(all_ek_cert_statuses.len(), 1);

    assert!(all_ek_cert_statuses[0].signing_ca_found);

    Ok(())
}

async fn host_discovery_request(
    network: &DiscoveryNetwork<'_>,
    ek_cert: &[u8],
) -> MachineDiscoveryInfo {
    network
        .host_request(
            ManagedHostConfig {
                tpm_ek_cert: TpmEkCertificate::from(ek_cert.to_vec()),
                ..ManagedHostConfig::default()
            },
            None,
        )
        .await
}

async fn discover_ek(
    env: &TestHarness,
    network: &DiscoveryNetwork<'_>,
    ek_cert: &[u8],
) -> Result<MachineId, tonic::Status> {
    let request = host_discovery_request(network, ek_cert).await;
    let discovery = env
        .api()
        .discover_machine(tonic::Request::new(request))
        .await?;
    Ok(discovery
        .into_inner()
        .machine_id
        .expect("discovery returned a machine ID"))
}

async fn ek_statuses(
    env: &TestHarness,
) -> Result<Vec<EkCertVerificationStatus>, Box<dyn std::error::Error>> {
    let mut txn = env.db_txn().await;
    let statuses = sqlx::query_as("SELECT * FROM ek_cert_verification_status")
        .fetch_all(&mut *txn)
        .await?;
    txn.rollback().await?;
    Ok(statuses)
}
