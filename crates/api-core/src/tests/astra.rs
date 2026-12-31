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

use std::net::IpAddr;
use std::time::Duration;

use carbide_dpa::rpc::{DpaMetadata, Pfvni, SetVni};
use carbide_instrument::testing::capture_logs_async;
use carbide_uuid::instance::InstanceId;
use carbide_uuid::spx::NULL_SPX_PARTITION_ID;
use db::ConditionalWrite;
use model::dpa_interface::{
    DpaInterface, DpaInterfaceControllerState, DpaInterfaceType, NewDpaInterface,
};
use model::instance::config::spx::{InstanceSpxAttachment, InstanceSpxConfig, SpxAttachmentType};
use model::machine::spx::{MachineSpxAttachmentStatusObservation, MachineSpxStatusObservation};
use rpc::forge::forge_server::Forge;
use rpc::forge::{
    AstraAttachmentStatus, AstraConfigStatus, AstraPhase, AstraStatus, DpaInterfaceDeletionRequest,
    DpuNetworkStatus, SpxPartitionCreationRequest,
};
use tonic::Request;

use crate::test_support::network_segment::FIXTURE_TENANT_ORG_ID;
use crate::tests::common::api_fixtures::{
    TestEnv, TestEnvOverrides, TestManagedHost, create_managed_host, create_test_env,
    create_test_env_with_overrides, get_config,
};
use crate::tests::common::postgres::wait_for_blocked_query;

// Mix both observation kinds to check ownership within one persisted machine
// record. This fixture does not model a supported hardware topology.
struct AstraStatusFixture {
    env: TestEnv,
    host: TestManagedHost,
    astra: DpaInterface,
    svpc_observation: MachineSpxAttachmentStatusObservation,
}

/// `create_astra_status_fixture` enables Astra reporting and seeds an active
/// SVPC interface whose exact observation must survive Astra replacement.
async fn create_astra_status_fixture(pool: sqlx::PgPool) -> AstraStatusFixture {
    let mut config = get_config();
    config.ewethers_config.as_mut().unwrap().astra_enabled = true;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let host = create_managed_host(&env).await;
    let mut txn = env.db_txn().await;
    let astra = db::dpa_interface::persist(
        NewDpaInterface {
            machine_id: host.id.into(),
            mac_address: "02:11:22:33:44:55".parse().unwrap(),
            device_type: "ConnectX9".to_string(),
            pci_name: "0000:cc:00.0".to_string(),
            device_description: None,
            interface_type: DpaInterfaceType::Astra,
            interface_name: None,
        },
        &mut txn,
    )
    .await
    .expect("create Astra interface");
    let svpc = db::dpa_interface::persist(
        NewDpaInterface {
            machine_id: host.id.into(),
            mac_address: "02:11:22:33:44:66".parse().unwrap(),
            device_type: "ConnectX7".to_string(),
            pci_name: "0000:dd:00.0".to_string(),
            device_description: None,
            interface_type: DpaInterfaceType::Svpc,
            interface_name: None,
        },
        &mut txn,
    )
    .await
    .expect("create SVPC interface");
    let svpc_observation = MachineSpxAttachmentStatusObservation {
        mac_address: svpc.mac_address,
        partition_id: Some(NULL_SPX_PARTITION_ID),
        config_version: Some(svpc.network_config.version),
        attachment_type: Some(SpxAttachmentType::Physical),
        virtual_function_id: None,
        observed_at: chrono::Utc::now(),
    };
    assert_eq!(
        db::machine::update_spx_status_observation(
            &mut txn,
            &host.id.into(),
            &MachineSpxStatusObservation {
                spx_attachments: vec![svpc_observation.clone()],
                observed_at: chrono::Utc::now(),
            },
        )
        .await
        .expect("seed SVPC observation"),
        ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();

    AstraStatusFixture {
        env,
        host,
        astra,
        svpc_observation,
    }
}

/// `astra_status` reports one interface at its current admin network revision
/// with the requested phase. Individual cases can override the zero VNI.
fn astra_status(astra: &DpaInterface, phase: AstraPhase) -> AstraConfigStatus {
    AstraConfigStatus {
        astra_attachments_status: vec![AstraAttachmentStatus {
            mac_address: astra.mac_address.to_string(),
            vni: 0,
            revision: astra.network_config.version.to_string(),
            status: Some(AstraStatus {
                phase: phase.into(),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// `record_astra_status` uses the public DPU-report path, including its required
/// health payload, so `None` and an explicit empty Astra report stay distinct.
async fn record_astra_status(fixture: &AstraStatusFixture, status: Option<AstraConfigStatus>) {
    fixture
        .env
        .api
        .record_dpu_network_status(Request::new(DpuNetworkStatus {
            dpu_machine_id: Some(fixture.host.dpu().id),
            dpu_health: Some(rpc::health::HealthReport {
                source: "forge-dpu-agent".to_string(),
                ..Default::default()
            }),
            astra_config_status: status,
            ..Default::default()
        }))
        .await
        .expect("record Astra status through DPU report");
}

/// `add_second_astra` adds a separate MAC so tests can remove one interface or
/// report one pending interface while preserving another interface's readiness.
async fn add_second_astra(fixture: &AstraStatusFixture) -> DpaInterface {
    let mut txn = fixture.env.db_txn().await;
    let astra = db::dpa_interface::persist(
        NewDpaInterface {
            machine_id: fixture.host.id.into(),
            mac_address: "02:11:22:33:44:77".parse().unwrap(),
            device_type: "ConnectX9".to_string(),
            pci_name: "0000:ee:00.0".to_string(),
            device_description: None,
            interface_type: DpaInterfaceType::Astra,
            interface_name: None,
        },
        &mut txn,
    )
    .await
    .expect("create second Astra interface");
    txn.commit().await.unwrap();
    astra
}

/// `assign_astra` performs the transition the DPA controller makes when the card
/// enters a tenancy, which is the only state that may hold a host address.
async fn assign_astra(fixture: &AstraStatusFixture, astra: &DpaInterface) {
    let mut txn = fixture.env.db_txn().await;
    assert_eq!(
        db::dpa_interface::try_update_controller_state(
            &mut txn,
            astra.id,
            astra.controller_state.version,
            astra.controller_state.version.increment(),
            &DpaInterfaceControllerState::Assigned,
        )
        .await
        .expect("assign Astra interface"),
        ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();
}

/// An Astra card keeps Weave's host address in the `overlay_ip` column that
/// DHCP fills for an SVPC card.
async fn stored_host_ipv4(fixture: &AstraStatusFixture, astra: &DpaInterface) -> Option<IpAddr> {
    db::dpa_interface::find_by_ids(&fixture.env.pool, &[astra.id], false)
        .await
        .expect("load Astra interface")
        .pop()
        .expect("Astra interface exists")
        .overlay_ip
}

// Delivered failures retract earlier readiness, while omission makes no new
// claim. Check committed state through the controller's sync predicate.
#[crate::sqlx_test]
async fn unsuccessful_astra_reports_clear_readiness_and_preserve_svpc(pool: sqlx::PgPool) {
    let fixture = create_astra_status_fixture(pool).await;
    for (scenario, status, expected_synced) in [
        (
            "pending",
            Some(astra_status(&fixture.astra, AstraPhase::PhasePending)),
            false,
        ),
        (
            "deleting",
            Some(astra_status(&fixture.astra, AstraPhase::PhaseDeleting)),
            false,
        ),
        (
            "error",
            Some(astra_status(&fixture.astra, AstraPhase::PhaseError)),
            false,
        ),
        // No attachment succeeded in a delivered replacement report.
        ("empty", Some(AstraConfigStatus::default()), false),
        // No Astra report leaves the previous observation unchanged.
        ("absent", None, true),
    ] {
        record_astra_status(
            &fixture,
            Some(astra_status(&fixture.astra, AstraPhase::PhaseReady)),
        )
        .await;
        let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
        assert!(fixture.astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        ));

        record_astra_status(&fixture, status).await;
        let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
        assert_eq!(
            fixture.astra.managed_host_network_config_version_synced(
                &None,
                &machine.status.spx_status_observation,
            ),
            expected_synced,
            "{scenario}"
        );
        let observation = machine.status.spx_status_observation.unwrap();
        assert_eq!(
            observation.spx_attachments.len(),
            if expected_synced { 2 } else { 1 },
            "{scenario}"
        );
        assert_eq!(
            observation
                .spx_attachments
                .iter()
                .find(|obs| obs.mac_address == fixture.svpc_observation.mac_address),
            Some(&fixture.svpc_observation),
            "{scenario}"
        );
    }

    // Even Ready cannot acknowledge a VNI that has no corresponding partition.
    record_astra_status(
        &fixture,
        Some(astra_status(&fixture.astra, AstraPhase::PhaseReady)),
    )
    .await;
    let unknown_vni = 1;
    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    assert!(
        db::spx_partition::find_by(
            &fixture.env.pool,
            db::ObjectColumnFilter::List(db::spx_partition::VniColumn, &[unknown_vni]),
        )
        .await
        .expect("look up unassigned Astra VNI")
        .is_empty()
    );
    assert!(
        fixture.astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        )
    );

    let mut status = astra_status(&fixture.astra, AstraPhase::PhaseReady);
    status.astra_attachments_status[0].vni = unknown_vni;
    record_astra_status(&fixture, Some(status)).await;
    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    assert!(
        !fixture.astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        )
    );
    assert_eq!(
        machine
            .status
            .spx_status_observation
            .unwrap()
            .spx_attachments,
        vec![fixture.svpc_observation]
    );
}

// A replacement can acknowledge one Astra NIC and retract another. Inventory
// ownership must also prevent a Ready Astra entry from overwriting an SVPC MAC.
#[crate::sqlx_test]
async fn mixed_astra_report_retains_only_ready_interfaces_and_svpc(pool: sqlx::PgPool) {
    let fixture = create_astra_status_fixture(pool).await;
    let second_astra = add_second_astra(&fixture).await;
    let partition = fixture
        .env
        .api
        .create_spx_partition(Request::new(SpxPartitionCreationRequest {
            metadata: Some(rpc::forge::Metadata {
                name: "astra-report-partition".to_string(),
                ..Default::default()
            }),
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
            ..Default::default()
        }))
        .await
        .expect("create SPX partition for Astra report")
        .into_inner();
    assert!(partition.vni > 0);
    let mut second_status = astra_status(&second_astra, AstraPhase::PhaseReady);
    second_status.astra_attachments_status[0].vni = i32::try_from(partition.vni).unwrap();
    let mut status = astra_status(&fixture.astra, AstraPhase::PhaseReady);
    status
        .astra_attachments_status
        .extend(second_status.astra_attachments_status.clone());
    record_astra_status(&fixture, Some(status)).await;
    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    for astra in [&fixture.astra, &second_astra] {
        assert!(astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        ));
    }

    // Give the live SVPC MAC the other Astra's nonzero VNI and a conflicting
    // revision. Exact SVPC equality below detects replacement or duplication.
    let mut svpc_status = second_status.astra_attachments_status[0].clone();
    svpc_status.mac_address = fixture.svpc_observation.mac_address.to_string();
    svpc_status.revision = fixture
        .svpc_observation
        .config_version
        .unwrap()
        .increment()
        .to_string();
    let mut status = astra_status(&fixture.astra, AstraPhase::PhasePending);
    status
        .astra_attachments_status
        .extend(second_status.astra_attachments_status);
    status.astra_attachments_status.push(svpc_status);
    record_astra_status(&fixture, Some(status)).await;
    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    assert!(
        !fixture.astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        )
    );
    assert!(
        second_astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        )
    );
    let observation = machine.status.spx_status_observation.unwrap();
    assert_eq!(observation.spx_attachments.len(), 2);
    assert_eq!(
        observation
            .spx_attachments
            .iter()
            .find(|obs| obs.mac_address == second_astra.mac_address)
            .unwrap()
            .partition_id,
        partition.id
    );
    assert_eq!(
        observation
            .spx_attachments
            .iter()
            .find(|obs| obs.mac_address == fixture.svpc_observation.mac_address),
        Some(&fixture.svpc_observation)
    );
}

// Delivered reports prune observations whose inventory disappeared, including
// a late empty report after the final Astra interface has been removed.
#[crate::sqlx_test]
async fn astra_reports_remove_deleted_interfaces_and_preserve_svpc(pool: sqlx::PgPool) {
    let fixture = create_astra_status_fixture(pool).await;
    let second_astra = add_second_astra(&fixture).await;
    let mut status = astra_status(&fixture.astra, AstraPhase::PhaseReady);
    status
        .astra_attachments_status
        .extend(astra_status(&second_astra, AstraPhase::PhaseReady).astra_attachments_status);
    record_astra_status(&fixture, Some(status.clone())).await;
    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    for astra in [&fixture.astra, &second_astra] {
        assert!(astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        ));
    }

    // Stored observations can outlive inventory. This MAC has no active
    // interface, so the next present report must drop it, regardless of origin.
    let orphaned_svpc_mac = "02:11:22:33:44:88".parse().unwrap();
    let mut observation = machine.status.spx_status_observation.unwrap();
    observation
        .spx_attachments
        .push(MachineSpxAttachmentStatusObservation {
            mac_address: orphaned_svpc_mac,
            ..fixture.svpc_observation.clone()
        });
    observation.observed_at = chrono::Utc::now();
    let mut txn = fixture.env.db_txn().await;
    assert_eq!(
        db::machine::update_spx_status_observation(
            &mut txn,
            &fixture.host.id.into(),
            &observation,
        )
        .await
        .expect("seed observation for SVPC interface absent from inventory"),
        ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();

    fixture
        .env
        .api
        .delete_dpa_interface(Request::new(DpaInterfaceDeletionRequest {
            id: Some(fixture.astra.id),
        }))
        .await
        .expect("delete first Astra interface");
    // A delayed Ready entry for a deleted interface must not restore it.
    record_astra_status(&fixture, Some(status)).await;
    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    assert!(
        !fixture.astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        )
    );
    assert!(
        second_astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        )
    );
    let observation = machine.status.spx_status_observation.unwrap();
    assert_eq!(observation.spx_attachments.len(), 2);
    assert!(
        observation
            .spx_attachments
            .iter()
            .all(|obs| obs.mac_address != orphaned_svpc_mac)
    );
    assert_eq!(
        observation
            .spx_attachments
            .iter()
            .find(|obs| obs.mac_address == fixture.svpc_observation.mac_address),
        Some(&fixture.svpc_observation)
    );

    fixture
        .env
        .api
        .delete_dpa_interface(Request::new(DpaInterfaceDeletionRequest {
            id: Some(second_astra.id),
        }))
        .await
        .expect("delete last Astra interface");
    // An in-flight empty report can arrive after removal; fresh configs omit Astra.
    record_astra_status(&fixture, Some(AstraConfigStatus::default())).await;
    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    assert_eq!(
        machine
            .status
            .spx_status_observation
            .unwrap()
            .spx_attachments,
        vec![fixture.svpc_observation]
    );
}

// An Astra replacement must merge the observation committed by the previous
// transaction holding the host lock, even if its initial snapshot lacks it.
#[crate::sqlx_test]
async fn astra_report_preserves_svpc_committed_while_waiting_for_host(pool: sqlx::PgPool) {
    let fixture = create_astra_status_fixture(pool).await;
    let mut blocker = fixture.env.db_txn().await;
    let blocker_pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM machines WHERE id = $1 FOR UPDATE")
            .bind(fixture.host.id)
            .fetch_one(blocker.as_mut())
            .await
            .unwrap();
    // Change both fields so a stale merge cannot pass by retaining the seed.
    let updated_svpc = MachineSpxAttachmentStatusObservation {
        config_version: Some(fixture.svpc_observation.config_version.unwrap().increment()),
        observed_at: chrono::Utc::now(),
        ..fixture.svpc_observation.clone()
    };

    let concurrent_report = async {
        // Both the host lock and an unprotected update wait on this row.
        // Commit SVPC only after Astra has read its initial host snapshot.
        wait_for_blocked_query(&fixture.env.pool, blocker_pid, "machines").await;
        assert_eq!(
            db::machine::update_spx_status_observation(
                &mut blocker,
                &fixture.host.id.into(),
                &MachineSpxStatusObservation {
                    spx_attachments: vec![updated_svpc.clone()],
                    observed_at: chrono::Utc::now(),
                },
            )
            .await
            .expect("record concurrent SVPC observation"),
            ConditionalWrite::Applied(())
        );
        blocker.commit().await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            record_astra_status(
                &fixture,
                Some(astra_status(&fixture.astra, AstraPhase::PhaseReady)),
            ),
            concurrent_report,
        )
    })
    .await
    .expect("Astra report finishes after the concurrent SVPC report commits");

    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    assert!(
        fixture.astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        )
    );
    let observation = machine.status.spx_status_observation.unwrap();
    assert_eq!(observation.spx_attachments.len(), 2);
    assert_eq!(
        observation
            .spx_attachments
            .iter()
            .find(|obs| obs.mac_address == updated_svpc.mac_address),
        Some(&updated_svpc)
    );
}

#[crate::sqlx_test]
async fn svpc_ack_distinguishes_missing_and_empty_mac_segments(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let short_topic = "DPA MQTT topic has too few path segments";
    for (topic, message, fields) in [
        ("dpa", short_topic, [("topic", "dpa"), ("token_count", "1")]),
        (
            "dpa/ack",
            short_topic,
            [("topic", "dpa/ack"), ("token_count", "2")],
        ),
        (
            "dpa/ack//SetVni",
            "Failed to parse DPA MAC address from MQTT topic",
            [("mac_address", ""), ("error", "invalid length")],
        ),
    ] {
        let ((), logs) = capture_logs_async(crate::dpa::handler::handle_test_dpa_message(
            env.api.clone(),
            SetVni::default(),
            topic.to_owned(),
        ))
        .await;
        let mut errors = logs.iter().filter(|log| log.level == tracing::Level::ERROR);
        let error = errors.next().expect("a rejected topic must log an error");
        assert_eq!(error.message, message, "topic {topic:?}");
        for (field, value) in fields {
            assert_eq!(
                error.field(field),
                Some(value),
                "{field} for topic {topic:?}"
            );
        }
        assert!(
            errors.next().is_none(),
            "multiple errors for topic {topic:?}"
        );
    }
}

// An acknowledgment that began earlier must keep a newer committed value for
// its own MAC, even when it acquires the host lock after that value was stored.
#[crate::sqlx_test]
async fn older_svpc_report_preserves_newer_observation_for_same_mac(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let mut txn = env.db_txn().await;
    // This host has only SVPC inventory; the ordering guard is independent of Astra.
    let svpc = db::dpa_interface::persist(
        NewDpaInterface {
            machine_id: host.id.into(),
            mac_address: "02:11:22:33:44:66".parse().unwrap(),
            device_type: "SuperNIC".to_string(),
            pci_name: "0000:dd:00.0".to_string(),
            device_description: None,
            interface_type: DpaInterfaceType::Svpc,
            interface_name: None,
        },
        &mut txn,
    )
    .await
    .expect("create SVPC interface");
    txn.commit().await.unwrap();

    let message = SetVni {
        metadata: Some(DpaMetadata {
            dpa_id: svpc.mac_address.to_string(),
            host_id: host.id.to_string(),
            revision: svpc.network_config.version.to_string(),
            ..Default::default()
        }),
        pf_info: Some(Pfvni {
            mac: svpc.mac_address.to_string(),
            vni: 0,
            ..Default::default()
        }),
    };
    let mut blocker = env.db_txn().await;
    let blocker_pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM machines WHERE id = $1 FOR UPDATE")
            .bind(host.id)
            .fetch_one(blocker.as_mut())
            .await
            .unwrap();
    let concurrent_report = async {
        // The handler has timestamped its older acknowledgment before this wait.
        wait_for_blocked_query(&env.pool, blocker_pid, "machines").await;
        // Advance the real desired revision before storing its acknowledgment.
        // This distinguishes stale configuration from a change of timestamp alone.
        assert_eq!(
            db::dpa_interface::try_update_network_config(
                &mut blocker,
                &svpc.id,
                svpc.network_config.version,
                &svpc.network_config.value,
            )
            .await
            .expect("advance desired SVPC revision"),
            ConditionalWrite::Applied(svpc.id)
        );
        let current_svpc = db::dpa_interface::find_by_ids(blocker.as_mut(), &[svpc.id], false)
            .await
            .expect("read current SVPC revision")
            .remove(0);
        let newer_observation = MachineSpxStatusObservation {
            spx_attachments: vec![MachineSpxAttachmentStatusObservation {
                mac_address: svpc.mac_address,
                partition_id: Some(NULL_SPX_PARTITION_ID),
                config_version: Some(current_svpc.network_config.version),
                attachment_type: Some(SpxAttachmentType::Physical),
                virtual_function_id: None,
                observed_at: chrono::Utc::now(),
            }],
            observed_at: chrono::Utc::now(),
        };
        assert_eq!(
            db::machine::update_spx_status_observation(
                &mut blocker,
                &host.id.into(),
                &newer_observation,
            )
            .await
            .expect("commit newer SVPC acknowledgment before releasing the host lock"),
            ConditionalWrite::Applied(())
        );
        blocker.commit().await.unwrap();
        (current_svpc, newer_observation)
    };
    let (_, (current_svpc, newer_observation)) =
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                crate::dpa::handler::handle_test_dpa_message(
                    env.api.clone(),
                    message,
                    format!("dpa/ack/{}/SetVni", svpc.mac_address),
                ),
                concurrent_report,
            )
        })
        .await
        .expect("older SVPC report finishes after the newer acknowledgment commits");

    let machine = host.host().db_machine(&env.pool).await;
    assert!(
        current_svpc.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        )
    );
    let observation = machine.status.spx_status_observation.unwrap();
    // The handler returns no result, so a later aggregate timestamp proves it
    // committed. Exact attachment equality rejects a duplicate or old value.
    assert!(observation.observed_at > newer_observation.observed_at);
    assert_eq!(
        observation.spx_attachments,
        newer_observation.spx_attachments
    );
}

// Exercise the SVPC writer's merge against a concurrent removal of another
// MAC's evidence. The mixed fixture tests storage ownership, not topology.
#[crate::sqlx_test]
async fn svpc_report_does_not_restore_astra_cleared_while_waiting_for_host(pool: sqlx::PgPool) {
    let fixture = create_astra_status_fixture(pool).await;
    record_astra_status(
        &fixture,
        Some(astra_status(&fixture.astra, AstraPhase::PhaseReady)),
    )
    .await;
    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    assert!(
        fixture.astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        )
    );

    // The revision stays current; a newer persisted timestamp proves that the
    // actual handler committed its acknowledgment rather than returning early.
    let svpc_mac = fixture.svpc_observation.mac_address;
    let message = SetVni {
        metadata: Some(DpaMetadata {
            dpa_id: svpc_mac.to_string(),
            host_id: fixture.host.id.to_string(),
            revision: fixture.svpc_observation.config_version.unwrap().to_string(),
            ..Default::default()
        }),
        pf_info: Some(Pfvni {
            mac: svpc_mac.to_string(),
            vni: 0,
            ..Default::default()
        }),
    };
    let mut blocker = fixture.env.db_txn().await;
    let blocker_pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM machines WHERE id = $1 FOR UPDATE")
            .bind(fixture.host.id)
            .fetch_one(blocker.as_mut())
            .await
            .unwrap();
    let concurrent_retraction = async {
        wait_for_blocked_query(&fixture.env.pool, blocker_pid, "machines").await;
        // Model the replacement an explicit empty Astra report would commit.
        assert_eq!(
            db::machine::update_spx_status_observation(
                &mut blocker,
                &fixture.host.id.into(),
                &MachineSpxStatusObservation {
                    spx_attachments: vec![fixture.svpc_observation.clone()],
                    observed_at: chrono::Utc::now(),
                },
            )
            .await
            .expect("clear Astra observation before the SVPC report acquires the host lock"),
            ConditionalWrite::Applied(())
        );
        blocker.commit().await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            crate::dpa::handler::handle_test_dpa_message(
                fixture.env.api.clone(),
                message,
                format!("dpa/ack/{}/status/SetVni", hex::encode(svpc_mac.bytes())),
            ),
            concurrent_retraction,
        )
    })
    .await
    .expect("SVPC report finishes after Astra readiness is cleared");

    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    let observation = machine.status.spx_status_observation.as_ref().unwrap();
    let svpc = observation
        .spx_attachments
        .iter()
        .find(|obs| obs.mac_address == svpc_mac)
        .expect("SVPC observation remains present");
    assert!(svpc.observed_at > fixture.svpc_observation.observed_at);
    assert_eq!(
        svpc,
        &MachineSpxAttachmentStatusObservation {
            observed_at: svpc.observed_at,
            ..fixture.svpc_observation.clone()
        }
    );
    assert!(
        !fixture.astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        ),
        "SVPC must preserve Astra retraction committed while it waited"
    );
    assert_eq!(observation.spx_attachments.len(), 1);
}

// Inventory read before waiting for the host lock can admit a removed NIC.
// The seeded Ready entry and delayed report must both disappear after removal.
#[crate::sqlx_test]
async fn astra_report_rejects_interface_deleted_while_waiting_for_host(pool: sqlx::PgPool) {
    let fixture = create_astra_status_fixture(pool).await;
    record_astra_status(
        &fixture,
        Some(astra_status(&fixture.astra, AstraPhase::PhaseReady)),
    )
    .await;
    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    assert!(
        fixture.astra.managed_host_network_config_version_synced(
            &None,
            &machine.status.spx_status_observation,
        )
    );
    let mut blocker = fixture.env.db_txn().await;
    let blocker_pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM machines WHERE id = $1 FOR UPDATE")
            .bind(fixture.host.id)
            .fetch_one(blocker.as_mut())
            .await
            .unwrap();

    let concurrent_deletion = async {
        wait_for_blocked_query(&fixture.env.pool, blocker_pid, "machines").await;
        fixture
            .env
            .api
            .delete_dpa_interface(Request::new(DpaInterfaceDeletionRequest {
                id: Some(fixture.astra.id),
            }))
            .await
            .expect("delete Astra interface before the report acquires the host lock");
        blocker.commit().await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            record_astra_status(
                &fixture,
                Some(astra_status(&fixture.astra, AstraPhase::PhaseReady)),
            ),
            concurrent_deletion,
        )
    })
    .await
    .expect("Astra report finishes after the interface is deleted");

    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    assert_eq!(
        machine
            .status
            .spx_status_observation
            .unwrap()
            .spx_attachments,
        vec![fixture.svpc_observation]
    );
}

// Weave owns the host address and the agent relays what it observed, so a
// report from an assigned card records it. Absence from a later report is not a
// retraction; only leaving the tenancy retires the address.
#[crate::sqlx_test]
async fn astra_report_records_the_host_ipv4_of_an_assigned_interface(pool: sqlx::PgPool) {
    let fixture = create_astra_status_fixture(pool).await;
    let assigned_address: IpAddr = "192.0.2.10".parse().unwrap();
    assign_astra(&fixture, &fixture.astra).await;

    let mut status = astra_status(&fixture.astra, AstraPhase::PhaseReady);
    status.astra_attachments_status[0].host_ipv4 = Some(assigned_address.to_string());
    record_astra_status(&fixture, Some(status)).await;
    assert_eq!(
        stored_host_ipv4(&fixture, &fixture.astra).await,
        Some(assigned_address),
        "the address the agent reported reaches the interface row"
    );

    record_astra_status(
        &fixture,
        Some(astra_status(&fixture.astra, AstraPhase::PhaseReady)),
    )
    .await;
    assert_eq!(
        stored_host_ipv4(&fixture, &fixture.astra).await,
        Some(assigned_address),
        "a report carrying no address makes no claim about the recorded one"
    );
}

// An interface that never entered a tenancy has no address to hold, so the
// report must not create one just because the agent relayed what Weave listed.
#[crate::sqlx_test]
async fn astra_report_withholds_host_ipv4_from_an_unassigned_interface(pool: sqlx::PgPool) {
    let fixture = create_astra_status_fixture(pool).await;

    let mut status = astra_status(&fixture.astra, AstraPhase::PhaseReady);
    status.astra_attachments_status[0].host_ipv4 = Some("192.0.2.10".to_string());
    record_astra_status(&fixture, Some(status)).await;

    assert_eq!(stored_host_ipv4(&fixture, &fixture.astra).await, None);
}

// A card keeps its MAC and its Assigned state across reassignment, so neither
// identifies the configuration a report came from. A report that names a
// superseded revision or a partition the card is no longer attached to was
// produced for a tenancy that has ended, and must not overwrite the address the
// current one is using. The revision the current assignment does expect still
// lands, so the check rejects staleness rather than reporting in general.
#[crate::sqlx_test]
async fn stale_astra_report_does_not_overwrite_the_current_assignment_host_ipv4(
    pool: sqlx::PgPool,
) {
    let fixture = create_astra_status_fixture(pool).await;
    let current_address: IpAddr = "192.0.2.10".parse().unwrap();
    let stale_address: IpAddr = "192.0.2.99".parse().unwrap();
    assign_astra(&fixture, &fixture.astra).await;

    // Reassign the card by advancing the revision Core expects it to report.
    let mut txn = fixture.env.db_txn().await;
    assert_eq!(
        db::dpa_interface::try_update_network_config(
            &mut txn,
            &fixture.astra.id,
            fixture.astra.network_config.version,
            &fixture.astra.network_config.value,
        )
        .await
        .expect("advance the expected Astra revision"),
        ConditionalWrite::Applied(fixture.astra.id)
    );
    txn.commit().await.unwrap();
    let reassigned = db::dpa_interface::find_by_ids(&fixture.env.pool, &[fixture.astra.id], false)
        .await
        .expect("read the reassigned Astra interface")
        .remove(0);
    assert_ne!(
        reassigned.network_config.version,
        fixture.astra.network_config.version
    );

    // A report still in flight from before the reassignment.
    let mut stale = astra_status(&fixture.astra, AstraPhase::PhaseReady);
    stale.astra_attachments_status[0].host_ipv4 = Some(stale_address.to_string());
    record_astra_status(&fixture, Some(stale)).await;
    assert_eq!(
        stored_host_ipv4(&fixture, &fixture.astra).await,
        None,
        "a report from a superseded revision must not record an address"
    );

    // The revision the card is now assigned at is accepted.
    let mut current = astra_status(&reassigned, AstraPhase::PhaseReady);
    current.astra_attachments_status[0].host_ipv4 = Some(current_address.to_string());
    record_astra_status(&fixture, Some(current)).await;
    assert_eq!(
        stored_host_ipv4(&fixture, &fixture.astra).await,
        Some(current_address),
        "the revision the current assignment expects is accepted"
    );

    // A partition the card is not attached to also identifies another tenancy,
    // even when the revision matches.
    let partition = fixture
        .env
        .api
        .create_spx_partition(Request::new(SpxPartitionCreationRequest {
            metadata: Some(rpc::forge::Metadata {
                name: "stale-astra-report-partition".to_string(),
                ..Default::default()
            }),
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
            ..Default::default()
        }))
        .await
        .expect("create SPX partition for the stale Astra report")
        .into_inner();
    assert!(partition.vni > 0);
    let mut other_partition = astra_status(&reassigned, AstraPhase::PhaseReady);
    other_partition.astra_attachments_status[0].vni = i32::try_from(partition.vni).unwrap();
    other_partition.astra_attachments_status[0].host_ipv4 = Some(stale_address.to_string());
    record_astra_status(&fixture, Some(other_partition)).await;
    assert_eq!(
        stored_host_ipv4(&fixture, &fixture.astra).await,
        Some(current_address),
        "a report against another partition must not replace the current address"
    );
}

// Checking a reported address against the assignment and writing it have to be
// one serialized step. An SPX config update advances the revision the card is
// expected to report while holding only the Instance lock, taking the host lock
// only when partial multiplane is enabled, so the host lock alone leaves a
// window in which a reassignment commits between the check and the write and
// the superseded address lands anyway. Hold the Instance, reassign while the
// report waits on it, and the report must check against what it waited for.
#[crate::sqlx_test]
async fn astra_report_checks_an_spx_reassignment_committed_while_it_waits(pool: sqlx::PgPool) {
    let fixture = create_astra_status_fixture(pool).await;
    let reported_address: IpAddr = "192.0.2.10".parse().unwrap();
    // Seed the Instance row directly: this path reads the tenancy's SPX
    // configuration, not the host lifecycle that allocation drives.
    let instance_id = InstanceId::new();
    let mut txn = fixture.env.db_txn().await;
    sqlx::query(
        "INSERT INTO instances (id, machine_id, network_config, nvlink_config) \
         VALUES ($1, $2, '{\"interfaces\": []}'::jsonb, '{\"gpu_configs\": []}'::jsonb)",
    )
    .bind(instance_id)
    .bind(fixture.host.id)
    .execute(txn.as_mut())
    .await
    .expect("seed the instance holding the Astra card");
    txn.commit().await.unwrap();
    let partition = fixture
        .env
        .api
        .create_spx_partition(Request::new(SpxPartitionCreationRequest {
            metadata: Some(rpc::forge::Metadata {
                name: "astra-reassignment-partition".to_string(),
                ..Default::default()
            }),
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
            ..Default::default()
        }))
        .await
        .expect("create SPX partition for the Astra assignment")
        .into_inner();

    // Attach the card to the partition, so its expected revision is the
    // instance's rather than the interface's own admin-network one.
    let attachment = InstanceSpxConfig {
        spx_attachments: vec![InstanceSpxAttachment {
            device: "ConnectX9".to_string(),
            device_instance: 0,
            mac_address: Some(fixture.astra.mac_address.to_string()),
            spx_partition_id: partition.id.expect("partition carries an ID"),
            attachment_type: SpxAttachmentType::Physical,
            attachment_vf: None,
            attachment_ovs: None,
        }],
    };
    let mut txn = fixture.env.db_txn().await;
    let created = db::instance::find_by_id(txn.as_mut(), instance_id)
        .await
        .expect("read the created instance")
        .expect("instance exists");
    db::instance::update_spx_config(
        txn.as_mut(),
        instance_id,
        created.spx_config_version,
        &attachment,
        true,
    )
    .await
    .expect("attach the Astra card to the partition");
    txn.commit().await.unwrap();
    assign_astra(&fixture, &fixture.astra).await;
    let attached_version = db::instance::find_by_id(&fixture.env.pool, instance_id)
        .await
        .expect("read the attached instance")
        .expect("instance exists")
        .spx_config_version;

    // Hold the Instance the report has to consult, so the report blocks before
    // it checks the address it carries.
    let mut blocker = fixture.env.db_txn().await;
    let blocker_pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM instances WHERE id = $1 FOR UPDATE")
            .bind(instance_id)
            .fetch_one(blocker.as_mut())
            .await
            .unwrap();
    let mut report = astra_status(&fixture.astra, AstraPhase::PhaseReady);
    report.astra_attachments_status[0].vni = i32::try_from(partition.vni).unwrap();
    report.astra_attachments_status[0].revision = attached_version.to_string();
    report.astra_attachments_status[0].host_ipv4 = Some(reported_address.to_string());

    let report = record_astra_status(&fixture, Some(report));
    tokio::pin!(report);
    tokio::select! {
        () = &mut report => panic!("the report checked the address without holding the assignment"),
        _ = wait_for_blocked_query(&fixture.env.pool, blocker_pid, "FOR UPDATE OF i") => {}
    }
    db::instance::update_spx_config(
        blocker.as_mut(),
        instance_id,
        attached_version,
        &attachment,
        true,
    )
    .await
    .expect("advance the expected SPX revision while the report waits");
    blocker.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), report)
        .await
        .expect("the report finishes after the reassignment commits");
    assert_eq!(
        stored_host_ipv4(&fixture, &fixture.astra).await,
        None,
        "the report must check the reassignment it waited for, not its own baseline"
    );

    // The same address lands once the report names the revision that commit
    // installed, so the rejection above is about ordering rather than the
    // address or the attachment.
    let reassigned_version = db::instance::find_by_id(&fixture.env.pool, instance_id)
        .await
        .expect("read the reassigned instance")
        .expect("instance exists")
        .spx_config_version;
    assert_ne!(reassigned_version, attached_version);
    let mut current = astra_status(&fixture.astra, AstraPhase::PhaseReady);
    current.astra_attachments_status[0].vni = i32::try_from(partition.vni).unwrap();
    current.astra_attachments_status[0].revision = reassigned_version.to_string();
    current.astra_attachments_status[0].host_ipv4 = Some(reported_address.to_string());
    record_astra_status(&fixture, Some(current)).await;
    assert_eq!(
        stored_host_ipv4(&fixture, &fixture.astra).await,
        Some(reported_address)
    );
}

// Assigning a host takes every Astra card off the admin network, and
// WaitingForDpaToBeReady then waits until every card is synced. Core sends no
// attachment for a card the instance does not attach, so the DPU never reports
// it: the missing report counts as synced, and a report left from an earlier
// assignment still has to match the card's revision.
#[crate::sqlx_test]
async fn a_card_the_instance_does_not_attach_is_synced_without_a_report(pool: sqlx::PgPool) {
    let fixture = create_astra_status_fixture(pool).await;
    let unattached = add_second_astra(&fixture).await;

    let instance_id = InstanceId::new();
    let mut txn = fixture.env.db_txn().await;
    sqlx::query(
        "INSERT INTO instances (id, machine_id, network_config, nvlink_config) \
         VALUES ($1, $2, '{\"interfaces\": []}'::jsonb, '{\"gpu_configs\": []}'::jsonb)",
    )
    .bind(instance_id)
    .bind(fixture.host.id)
    .execute(txn.as_mut())
    .await
    .expect("seed the instance");
    txn.commit().await.unwrap();
    let partition = fixture
        .env
        .api
        .create_spx_partition(Request::new(SpxPartitionCreationRequest {
            metadata: Some(rpc::forge::Metadata {
                name: "astra-partial-attachment".to_string(),
                ..Default::default()
            }),
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
            ..Default::default()
        }))
        .await
        .expect("create SPX partition")
        .into_inner();

    // The instance attaches the first card only.
    let attachment = InstanceSpxConfig {
        spx_attachments: vec![InstanceSpxAttachment {
            device: "ConnectX9".to_string(),
            device_instance: 0,
            mac_address: Some(fixture.astra.mac_address.to_string()),
            spx_partition_id: partition.id.expect("partition carries an ID"),
            attachment_type: SpxAttachmentType::Physical,
            attachment_vf: None,
            attachment_ovs: None,
        }],
    };
    let mut txn = fixture.env.db_txn().await;
    let created = db::instance::find_by_id(txn.as_mut(), instance_id)
        .await
        .expect("read the instance")
        .expect("instance exists");
    db::instance::update_spx_config(
        txn.as_mut(),
        instance_id,
        created.spx_config_version,
        &attachment,
        true,
    )
    .await
    .expect("attach the first card");
    txn.commit().await.unwrap();

    // DpaProvisioning: both cards leave the admin network and are assigned.
    for card in [&fixture.astra, &unattached] {
        let mut txn = fixture.env.db_txn().await;
        assert_eq!(
            db::dpa_interface::try_update_network_config(
                txn.as_mut(),
                &card.id,
                card.network_config.version,
                &model::dpa_interface::DpaInterfaceNetworkConfig {
                    use_admin_network: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("take the card off the admin network"),
            ConditionalWrite::Applied(card.id)
        );
        txn.commit().await.unwrap();
        assign_astra(&fixture, card).await;
    }
    let unattached = db::dpa_interface::find_by_ids(&fixture.env.pool, &[unattached.id], false)
        .await
        .expect("reload the unattached card")
        .pop()
        .expect("unattached card exists");

    let mut txn = fixture.env.db_txn().await;
    let instance = db::instance::find_by_id(txn.as_mut(), instance_id)
        .await
        .expect("read the instance")
        .expect("instance exists");
    txn.commit().await.unwrap();
    let instance = Some(instance);

    let config = fixture
        .env
        .api
        .get_managed_host_network_config(Request::new(
            rpc::forge::ManagedHostNetworkConfigRequest {
                dpu_machine_id: Some(fixture.host.dpu().id),
            },
        ))
        .await
        .expect("poll the DPU's config")
        .into_inner();
    let astra = config.astra_config.expect("Astra config");
    let unattached_mac = unattached.mac_address.to_string().to_lowercase();
    assert!(
        astra
            .astra_attachments
            .iter()
            .all(|a| a.mac_address.to_lowercase() != unattached_mac),
        "Core sends no attachment for a card the instance does not attach"
    );

    // The DPU reports every card its config carried, as the agent does.
    let report = |extra: Option<AstraAttachmentStatus>| AstraConfigStatus {
        astra_attachments_status: astra
            .astra_attachments
            .iter()
            .map(|a| AstraAttachmentStatus {
                mac_address: a.mac_address.clone(),
                vni: i32::try_from(a.vni).unwrap(),
                revision: a.revision.clone(),
                status: Some(AstraStatus {
                    phase: AstraPhase::PhaseReady.into(),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .chain(extra)
            .collect(),
        ..Default::default()
    };
    record_astra_status(&fixture, Some(report(None))).await;
    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    assert!(
        unattached.managed_host_network_config_version_synced(
            &instance,
            &machine.status.spx_status_observation,
        ),
        "WaitingForDpaToBeReady would wait for the unattached card forever"
    );

    // A report for the card at another revision, left from before, still blocks.
    record_astra_status(
        &fixture,
        Some(report(Some(AstraAttachmentStatus {
            mac_address: unattached_mac,
            revision: instance.as_ref().unwrap().spx_config_version.to_string(),
            status: Some(AstraStatus {
                phase: AstraPhase::PhaseReady.into(),
                ..Default::default()
            }),
            ..Default::default()
        }))),
    )
    .await;
    let machine = fixture.host.host().db_machine(&fixture.env.pool).await;
    assert!(
        !unattached.managed_host_network_config_version_synced(
            &instance,
            &machine.status.spx_status_observation,
        ),
        "a stale report for the unattached card must still match its revision"
    );
}
