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

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use carbide_dpa::DpaInfo;
use carbide_dpa_manager::DpaMonitor;
use carbide_instrument::testing::capture_logs_async;
use carbide_uuid::machine::{HostMachineId, MachineId};
use db::TransactionVending as _;
use futures::StreamExt;
use model::dpa_interface::{
    CardState, DpaInterface, DpaInterfaceControllerState, DpaInterfaceType, DpaLockMode,
    DpaSearchConfig, NewDpaInterface,
};
use model::machine::status::MlxDeviceObservation;
use prost::Message;
use rpc::forge::forge_server::Forge;
use rpc::forge::{
    ScoutStreamApiBoundMessage, ScoutStreamInitRequest, scout_stream_api_bound_message,
};
use rpc::forge_agent_control_response as fac;
use rpc::protos::mlx_device::{
    FirmwareFlashReport, FirmwareOperation, FirmwareOperationState,
    MlxAdminDeviceIdentitiesRequest, MlxAdminDeviceReportRequest, MlxDeviceIdentity,
    MlxDeviceIdentityReport, MlxDeviceInfo, MlxDeviceInfoReportResponse, MlxDeviceLockdownResult,
    MlxDeviceReport, MlxDeviceUpdateFirmwareResult, MlxObservation, MlxObservationReport,
    PublishMlxDeviceReportRequest, PublishMlxObservationReportRequest,
    mlx_device_info_report_response, mlx_device_lockdown_result, mlx_device_update_firmware_result,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Streaming};
use tonic_prost::ProstDecoder;

use crate::api::{Api, ScoutStreamType};
use crate::auth::AuthContext;
use crate::tests::common::api_fixtures::{
    TestEnvOverrides, create_managed_host, create_managed_host_multi_dpu, create_test_env,
    create_test_env_with_overrides, get_config,
};

fn machine_request<T>(message: T, machine_id: MachineId) -> Request<T> {
    let mut request = Request::new(message);
    let mut context = AuthContext::default();
    context.principals.push(
        carbide_authn::middleware::Principal::SpiffeMachineIdentifier(machine_id.to_string()),
    );
    request.extensions_mut().insert(context);
    request
}

fn report(machine_id: Option<MachineId>, seconds: i64) -> MlxDeviceReport {
    MlxDeviceReport {
        machine_id,
        timestamp: Some(prost_types::Timestamp { seconds, nanos: 0 }.into()),
        devices: vec![MlxDeviceInfo {
            pci_name: "01:00.0".into(),
            device_type: "ConnectX-8".into(),
            part_number: "unknown-part-number".into(),
            fw_version_current: seconds.to_string(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

async fn observation(
    pool: &sqlx::PgPool,
    machine_id: HostMachineId,
) -> Option<MlxDeviceObservation> {
    db::machine::find_one(pool, &machine_id, Default::default())
        .await
        .unwrap()
        .unwrap()
        .status
        .mlx_device_observation
}

/// Persist an active firmware attempt so receipt tests use a real card ID and
/// controller version without requiring unrelated provisioning transitions.
async fn firmware_test_card(
    pool: &sqlx::PgPool,
    machine_id: HostMachineId,
    mac_address: &str,
    pci_name: &str,
) -> DpaInterface {
    let mut txn = pool.txn_begin().await.unwrap();
    let mut card = db::dpa_interface::persist(
        NewDpaInterface {
            machine_id,
            mac_address: mac_address.parse().unwrap(),
            device_type: "SuperNIC".into(),
            pci_name: pci_name.into(),
            device_description: None,
            interface_type: DpaInterfaceType::Svpc,
            interface_name: None,
        },
        &mut txn,
    )
    .await
    .unwrap();
    let version = card.controller_state.version.increment();
    assert_eq!(
        db::dpa_interface::try_update_controller_state(
            &mut txn,
            card.id,
            card.controller_state.version,
            version,
            &DpaInterfaceControllerState::ApplyFirmware,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();
    card.controller_state.value = DpaInterfaceControllerState::ApplyFirmware;
    card.controller_state.version = version;
    card
}

/// A valid late result has no operation to advance and cannot create DPA work,
/// a controller revision, or a wakeup when the legacy DPA route is disabled.
#[crate::sqlx_test]
async fn generic_nic_results_without_admission_are_ignored_without_dpa(pool: sqlx::PgPool) {
    let mut config = get_config();
    config.ewethers_config = None;
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await;
    let host = create_managed_host(&env).await;
    let host_id: HostMachineId = host.id.into();
    let machine_id: MachineId = host_id.into();
    assert!(!env.api.runtime_config.is_svpc_enabled());
    let before = db::machine::find_one(&env.pool, &host_id, Default::default())
        .await
        .unwrap()
        .unwrap();
    sqlx::query("DELETE FROM machine_state_controller_queued_objects WHERE object_id = $1")
        .bind(host_id)
        .execute(&env.pool)
        .await
        .unwrap();

    for observation in [
        firmware_update_observation("nic-firmware:attempt"),
        lockdown_observation(),
    ] {
        env.api
            .publish_mlx_observation_report(machine_request(
                PublishMlxObservationReportRequest {
                    report: Some(MlxObservationReport {
                        machine_id: Some(machine_id),
                        observations: vec![observation],
                        ..Default::default()
                    }),
                },
                machine_id,
            ))
            .await
            .expect("late valid evidence is ignored without an admitted operation");
        let after = db::machine::find_one(&env.pool, &host_id, Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state.value, before.state.value);
        assert_eq!(after.state.version, before.state.version);
        let queued: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM machine_state_controller_queued_objects WHERE object_id = $1)")
            .bind(host_id).fetch_one(&env.pool).await.unwrap();
        assert!(!queued);
    }
    assert!(
        db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
            .await
            .unwrap()
            .is_empty()
    );
}

/// Malformed generic evidence rejects the mixed request before a legacy write.
/// A valid generic receipt cannot complete a colliding legacy DPA attempt.
#[crate::sqlx_test]
async fn malformed_generic_results_reject_batch_before_dpa_writes(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let host_id: HostMachineId = host.id.into();
    let machine_id: MachineId = host_id.into();
    let before = firmware_test_card(&env.pool, host_id, "00:11:22:33:44:55", "0000:cc:00.0").await;
    let operation_id = before.firmware_operation_id();
    env.api
        .publish_mlx_observation_report(machine_request(
            PublishMlxObservationReportRequest {
                report: Some(MlxObservationReport {
                    machine_id: Some(machine_id),
                    observations: vec![firmware_update_observation(&operation_id)],
                    ..Default::default()
                }),
            },
            machine_id,
        ))
        .await
        .expect("a generic receipt cannot become legacy completion evidence");
    let mut mixed_legacy_fields = firmware_update_observation(&operation_id);
    mixed_legacy_fields.lock_status = Some(rpc::protos::mlx_device::LockStatus::Unlocked.into());
    let mut missing_selector = lockdown_observation();
    missing_selector
        .lockdown_result
        .as_mut()
        .unwrap()
        .expected_device = None;

    for generic_result in [mixed_legacy_fields, missing_selector] {
        let error = env
            .api
            .publish_mlx_observation_report(machine_request(
                PublishMlxObservationReportRequest {
                    report: Some(MlxObservationReport {
                        machine_id: Some(machine_id),
                        observations: vec![
                            // An acceptable DPA update earlier in the batch must
                            // not commit when a later generic row is malformed.
                            MlxObservation {
                                device_info: Some(MlxDeviceInfo {
                                    base_mac: before.mac_address.to_string(),
                                    pci_name: before.pci_name.clone(),
                                    ..Default::default()
                                }),
                                profile_name: Some("must-not-be-saved".into()),
                                ..Default::default()
                            },
                            generic_result,
                        ],
                        ..Default::default()
                    }),
                },
                machine_id,
            ))
            .await
            .unwrap_err();

        assert_eq!(error.code(), tonic::Code::InvalidArgument);
    }
    let stored =
        db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
            .await
            .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].controller_state.value,
        before.controller_state.value
    );
    assert_eq!(
        stored[0].controller_state.version,
        before.controller_state.version
    );
    assert_eq!(
        serde_json::to_value(&stored[0].card_state).unwrap(),
        serde_json::to_value(&before.card_state).unwrap()
    );
}

/// Supply successful generic execution evidence without legacy completion fields.
/// Its identity can deliberately collide with a DPA attempt to test routing.
fn firmware_update_observation(operation_id: &str) -> MlxObservation {
    MlxObservation {
        firmware_update_result: Some(MlxDeviceUpdateFirmwareResult {
            operation_id: operation_id.into(),
            phase_id: "update:1".into(),
            pci_name: "0000:cc:00.0".into(),
            result: Some(mlx_device_update_firmware_result::Result::Receipt(
                FirmwareOperation {
                    operation_id: operation_id.into(),
                    state: FirmwareOperationState::Complete.into(),
                    report: Some(FirmwareFlashReport {
                        flashed: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
        }),
        ..Default::default()
    }
}

/// Supply a completed generic lockdown change, which no DPA field can represent.
fn lockdown_observation() -> MlxObservation {
    MlxObservation {
        device_info: Some(MlxDeviceInfo {
            pci_name: "0000:cc:00.0".into(),
            base_mac: "00:11:22:33:44:55".into(),
            ..Default::default()
        }),
        lockdown_result: Some(MlxDeviceLockdownResult {
            controller_state_version: "state-version".into(),
            pci_name: "0000:cc:00.0".into(),
            expected_device: Some(rpc::protos::mlx_device::MlxDeviceSelector {
                identity: Some(
                    rpc::protos::mlx_device::mlx_device_selector::Identity::BaseMac(
                        "00:11:22:33:44:55".into(),
                    ),
                ),
            }),
            result: Some(mlx_device_lockdown_result::Result::Changed(
                mlx_device_lockdown_result::Changed {},
            )),
        }),
        ..Default::default()
    }
}

/// Canonical inventory upgrades a saved MST locator without creating a new card
/// or firmware attempt; subsequent reports cannot move or regress that locator.
#[crate::sqlx_test]
async fn canonical_inventory_upgrades_mst_locator_without_restarting_firmware(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let host_id: HostMachineId = host.id.into();
    let machine_id: MachineId = host_id.into();
    let mut card = firmware_test_card(
        &env.pool,
        host_id,
        "00:11:22:33:44:55",
        "/dev/mst/mt41692_pciconf0",
    )
    .await;
    let operation = FirmwareOperation {
        operation_id: card.firmware_operation_id(),
        state: FirmwareOperationState::Complete.into(),
        report: Some(FirmwareFlashReport {
            flashed: true,
            reset: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    card.card_state = Some(CardState {
        lockmode: Some(DpaLockMode::Unlocked),
        profile: Some("retained-profile".into()),
        firmware_report: operation.report.clone().map(Into::into),
        firmware_operation: Some(operation.clone().try_into().unwrap()),
        ..Default::default()
    });
    // Non-default intent and a completed receipt make replacing the whole row
    // distinguishable from changing only its locator.
    let mut network_config = card.network_config.value.clone();
    network_config.use_admin_network = Some(false);
    let mut txn = env.db_txn().await;
    assert_eq!(
        db::dpa_interface::try_update_network_config(
            &mut txn,
            &card.id,
            card.network_config.version,
            &network_config,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(card.id)
    );
    db::dpa_interface::update_card_state(&mut txn, card)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let before =
        db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
            .await
            .unwrap()
            .pop()
            .unwrap();

    for (scenario, reported_pci_name, expected_pci_name) in [
        // The shared numeric parser trims whitespace; the upgrade must require
        // an actually canonical spelling rather than a padded short domain.
        (
            "retain MST locator after whitespace-padded report",
            " 000:cc:00.0",
            "/dev/mst/mt41692_pciconf0",
        ),
        // A new Scout resolves the old MST alias to its full BDF before publishing.
        ("upgrade MST locator", "0000:cc:00.0", "0000:cc:00.0"),
        // A report from an older Scout must not undo the one-way upgrade.
        (
            "retain BDF after legacy report",
            "/dev/mst/mt41692_pciconf0",
            "0000:cc:00.0",
        ),
        // Matching MAC alone is not authority to relocate an established BDF.
        (
            "retain BDF after different PCI report",
            "0000:dd:00.0",
            "0000:cc:00.0",
        ),
    ] {
        let mut device_report = report(Some(machine_id), 2);
        let device = &mut device_report.devices[0];
        device.base_mac = before.mac_address.to_string();
        device.pci_name = reported_pci_name.into();
        device.device_description = "BlueField-3 SuperNIC".into();
        env.api
            .publish_mlx_device_report(machine_request(
                PublishMlxDeviceReportRequest {
                    report: Some(device_report),
                },
                machine_id,
            ))
            .await
            .unwrap();

        // Read independently of the report response and inspect the real Core
        // command builder, not just the saved device-info payload.
        let cards =
            db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
                .await
                .unwrap();
        assert_eq!(cards.len(), 1, "{scenario}");
        let card = &cards[0];
        assert_eq!(card.id, before.id, "{scenario}");
        assert_eq!(card.machine_id, before.machine_id, "{scenario}");
        assert_eq!(card.mac_address, before.mac_address, "{scenario}");
        assert_eq!(card.pci_name, expected_pci_name, "{scenario}");
        assert_eq!(
            card.controller_state.value, before.controller_state.value,
            "{scenario}"
        );
        assert_eq!(
            card.controller_state.version, before.controller_state.version,
            "{scenario}"
        );
        assert_eq!(
            card.network_config.value, before.network_config.value,
            "{scenario}"
        );
        assert_eq!(
            card.network_config.version, before.network_config.version,
            "{scenario}"
        );
        assert_eq!(
            serde_json::to_value(&card.card_state).unwrap(),
            serde_json::to_value(&before.card_state).unwrap(),
            "{scenario}"
        );

        let fac::Action::MlxAction(action) =
            env.api.process_scout_req_for_test(host_id).await.unwrap()
        else {
            panic!("{scenario}: expected firmware control action");
        };
        assert_eq!(
            action.device_actions,
            vec![fac::MlxDeviceAction {
                pci_name: expected_pci_name.into(),
                command: Some(fac::mlx_device_action::Command::ApplyFirmwareOperation(
                    fac::MlxDeviceApplyFirmwareOperation {
                        operation_id: operation.operation_id.clone(),
                        profile: None,
                    }
                )),
            }],
            "{scenario}"
        );
    }
}

/// A legacy reset can affect a different card after PCI relocation. Withhold the
/// reset while another card's configuration is protected, and still return observations.
#[crate::sqlx_test]
async fn legacy_profile_reset_protects_other_approved_cards(pool: sqlx::PgPool) {
    use model::machine::nic_firmware::{NicFirmwareBaseline, NicFirmwareBaselineCard};
    use model::nic_firmware::NicFirmwareCardSelector;
    let env = create_test_env(pool).await;
    let id = *create_managed_host(&env).await.id;
    let now = chrono::Utc::now();
    let mut baseline = NicFirmwareBaseline::default();
    let mut inventory = report(Some(id.into()), now.timestamp());
    inventory.devices.clear();
    for index in [1, 2] {
        let pci = format!("0000:{index:02}:00.0");
        let mac = format!("02:00:00:00:00:{index:02}");
        let card = firmware_test_card(&env.pool, id, &mac, &pci).await;
        if index == 1 {
            let mut txn = env.pool.txn_begin().await.unwrap();
            assert_eq!(
                db::dpa_interface::try_update_controller_state(
                    &mut txn,
                    card.id,
                    card.controller_state.version,
                    card.controller_state.version.increment(),
                    &DpaInterfaceControllerState::ApplyProfile
                )
                .await
                .unwrap(),
                db::ConditionalWrite::Applied(())
            );
            txn.commit().await.unwrap();
        }
        let mut resolution = model::test_support::nic_firmware::target().resolution;
        resolution.entry.device_config = Some(resolution.entry.image.clone());
        baseline.cards.push(NicFirmwareBaselineCard {
            selector: NicFirmwareCardSelector::Mac(card.mac_address),
            base_guid: None,
            resolution,
            observed_at: now,
            received_at: now,
        });
        inventory.devices.push(MlxDeviceInfo {
            pci_name: pci,
            base_mac: mac,
            device_type: "ConnectX".into(),
            ..Default::default()
        });
    }
    for (pci, at, sibling_configured) in [
        // With only one register approval, its relocation alone must prevent a reset.
        ("0000:03:00.0", now.timestamp() - 1, false),
        // Even with a matching locator, the write could affect the other approved card.
        ("0000:01:00.0", now.timestamp(), true),
    ] {
        baseline.cards[1].resolution.entry.device_config =
            sibling_configured.then(|| baseline.cards[1].resolution.entry.image.clone());
        let mut txn = env.pool.txn_begin().await.unwrap();
        db::nic_firmware::preparation::store_baseline(&mut txn, id, &baseline)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        inventory.devices[0].pci_name = pci.into();
        inventory.timestamp = Some(
            prost_types::Timestamp {
                seconds: at,
                nanos: 0,
            }
            .into(),
        );
        env.api
            .publish_mlx_device_report(machine_request(
                PublishMlxDeviceReportRequest {
                    report: Some(inventory.clone()),
                },
                id.into(),
            ))
            .await
            .unwrap();
        assert!(
            observation(&env.pool, id)
                .await
                .unwrap()
                .devices
                .iter()
                .any(|d| d.pci_name == pci
                    && d.base_mac == Some("02:00:00:00:00:01".parse().unwrap()))
        );
        let fac::Action::MlxAction(batch) = env.api.process_scout_req_for_test(id).await.unwrap()
        else {
            panic!("expected the unaffected card's firmware observation");
        };
        assert!(matches!(batch.device_actions.as_slice(), [action]
            if action.pci_name == "0000:02:00.0" && matches!(&action.command,
            Some(fac::mlx_device_action::Command::ApplyFirmwareOperation(op)) if op.profile.is_none())));
        let saved = db::machine::find_one(&env.pool, &id, Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.status.nic_firmware_baseline, Some(baseline.clone()));
    }

    // A firmware-only approval on the other card is unaffected by a register reset.
    // If recording the one remaining obligation fails, Scout must receive no grant.
    baseline.cards[1].resolution.entry.device_config = None;
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::nic_firmware::preparation::store_baseline(&mut txn, id, &baseline)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    sqlx::query("ALTER TABLE machines ADD CONSTRAINT fail_nic_checkpoint CHECK (jsonb_array_length(nic_firmware_baseline->'restoration_targets') = 0)").execute(&env.pool).await.unwrap();
    env.api.process_scout_req_for_test(id).await.unwrap_err();
    let saved = db::machine::find_one(&env.pool, &id, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.status.nic_firmware_baseline, Some(baseline.clone()));
    sqlx::query("ALTER TABLE machines DROP CONSTRAINT fail_nic_checkpoint")
        .execute(&env.pool)
        .await
        .unwrap();
    let fac::Action::MlxAction(batch) = env.api.process_scout_req_for_test(id).await.unwrap()
    else {
        panic!("expected a reset and a legacy observation");
    };
    assert_eq!(batch.device_actions.len(), 2);
    assert!(batch.device_actions.iter().any(|action| action.pci_name == "0000:01:00.0" && matches!(&action.command, Some(fac::mlx_device_action::Command::ApplyProfile(profile)) if profile.serialized_profile.is_none())));
    let saved = db::machine::find_one(&env.pool, &id, Default::default())
        .await
        .unwrap()
        .unwrap()
        .status
        .nic_firmware_baseline
        .unwrap();
    assert_eq!(saved.cards, baseline.cards);
    assert_eq!(
        saved.restoration_targets,
        [baseline.cards[0].selector.clone()]
    );
}

/// Only a successful completed operation for the current state entry advances
/// the DPA monitor, including no-work completion; omitted or stale results
/// cannot reuse an earlier success.
#[crate::sqlx_test]
async fn firmware_operation_reports_only_complete_the_matching_attempt(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let host_id: HostMachineId = host.id.into();
    let machine_id: MachineId = host_id.into();
    let mut txn = env.db_txn().await;
    let mut card = db::dpa_interface::persist(
        NewDpaInterface {
            machine_id: host_id,
            mac_address: "00:11:22:33:44:55".parse().unwrap(),
            device_type: "SuperNIC".into(),
            pci_name: "0000:cc:00.0".into(),
            device_description: None,
            interface_type: DpaInterfaceType::Svpc,
            interface_name: None,
        },
        &mut txn,
    )
    .await
    .unwrap();
    let previous_operation_id = card.firmware_operation_id();
    let mut apply_version = card.controller_state.version.increment();
    let operation_id = format!("dpa-firmware:{}:{apply_version}", card.id);
    assert_eq!(
        db::dpa_interface::try_update_controller_state(
            &mut txn,
            card.id,
            card.controller_state.version,
            apply_version,
            &DpaInterfaceControllerState::ApplyFirmware,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    // A successful receipt from a prior state entry is still stored when the
    // controller starts another attempt. It must not skip this new work.
    let previous_operation = FirmwareOperation {
        operation_id: previous_operation_id.clone(),
        state: FirmwareOperationState::Complete.into(),
        phase: None,
        report: Some(FirmwareFlashReport {
            flashed: true,
            reset: Some(true),
            verified_image: Some(true),
            verified_version: Some(true),
            observed_version: Some("32.42.1000".into()),
            expected_version: Some("32.42.1000".into()),
        }),
        diagnostic: None,
    };
    card.card_state = Some(CardState {
        lockmode: Some(DpaLockMode::Unlocked),
        profile: Some("retained-profile".into()),
        profile_synced: Some(true),
        firmware_report: previous_operation.report.clone().map(Into::into),
        firmware_operation: Some(previous_operation.clone().try_into().unwrap()),
    });
    db::dpa_interface::update_card_state(&mut txn, card)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let config = env.config.ewethers_config.clone().unwrap();
    let mut monitor = DpaMonitor::new(
        env.pool.clone(),
        Arc::new(DpaInfo {
            subnet_ip: config.subnet_ip,
            subnet_mask: config.subnet_mask,
            // ApplyFirmware consumes reports without issuing MQTT commands.
            mqtt_client: None,
        }),
        env.test_meter.meter(),
        config,
        env.config.host_health,
        env.api.work_lock_manager_handle.clone(),
        env.api.instrumentation.clone(),
    );
    monitor.run_single_iteration().await.unwrap();
    let cards =
        db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
            .await
            .unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(
        cards[0].controller_state.value,
        DpaInterfaceControllerState::ApplyFirmware
    );
    assert_eq!(cards[0].controller_state.version, apply_version);
    assert_eq!(
        FirmwareOperation::from(
            cards[0]
                .card_state
                .as_ref()
                .unwrap()
                .firmware_operation
                .clone()
                .unwrap()
        ),
        previous_operation
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_dpa_monitor_interfaces_scanned_count")
            .as_deref(),
        Some("1")
    );

    struct Case {
        scenario: &'static str,
        operation: Option<FirmwareOperation>,
        accepted: bool,
        expected_state: DpaInterfaceControllerState,
    }
    // Core readers without `firmware_operation` ignore that JSON field and
    // decide from `firmware_report` alone. Exercise that view of persisted data.
    #[derive(serde::Deserialize)]
    struct LegacyCardState {
        firmware_report: Option<carbide_libmlx_model::firmware::result::FirmwareFlashReport>,
    }
    let mut expected_operation = None;
    let mut expected_profile = "retained-profile";
    let legacy_report = FirmwareFlashReport {
        flashed: true,
        ..Default::default()
    };
    let mut completed_version: Option<config_version::ConfigVersion> = None;
    for mut case in [
        // A legacy observation still has no authority to complete this attempt.
        Case {
            scenario: "omitted operation clears prior attempt",
            operation: None,
            accepted: false,
            expected_state: DpaInterfaceControllerState::ApplyFirmware,
        },
        // A delayed success is ignored even when its phase results all passed.
        Case {
            scenario: "stale operation is ignored",
            operation: Some(previous_operation.clone()),
            accepted: false,
            expected_state: DpaInterfaceControllerState::ApplyFirmware,
        },
        // Burn/reset results cannot complete an operation that is still running.
        Case {
            scenario: "running burn cannot complete a legacy controller",
            operation: Some(FirmwareOperation {
                operation_id: operation_id.clone(),
                state: FirmwareOperationState::Running.into(),
                report: Some(FirmwareFlashReport {
                    flashed: true,
                    reset: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            accepted: true,
            expected_state: DpaInterfaceControllerState::ApplyFirmware,
        },
        // Legacy controllers do not inspect verification fields themselves.
        Case {
            scenario: "failed verification cannot complete a legacy controller",
            operation: Some(FirmwareOperation {
                operation_id: operation_id.clone(),
                state: FirmwareOperationState::Complete.into(),
                report: Some(FirmwareFlashReport {
                    flashed: true,
                    reset: Some(true),
                    verified_image: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            accepted: true,
            expected_state: DpaInterfaceControllerState::ApplyFirmware,
        },
        // Preserve the burn result when activation fails, without advancing.
        Case {
            scenario: "failed reset records partial progress",
            operation: Some(FirmwareOperation {
                operation_id: operation_id.clone(),
                state: FirmwareOperationState::Failed.into(),
                phase: None,
                report: Some(FirmwareFlashReport {
                    flashed: true,
                    reset: Some(false),
                    verified_image: Some(false),
                    verified_version: Some(false),
                    observed_version: None,
                    expected_version: Some("32.43.1014".into()),
                }),
                diagnostic: Some("activation failed".into()),
            }),
            accepted: true,
            expected_state: DpaInterfaceControllerState::ApplyFirmware,
        },
        // A legacy success must not replace the current failed-reset evidence.
        Case {
            scenario: "omission preserves the current partial receipt",
            operation: None,
            accepted: false,
            expected_state: DpaInterfaceControllerState::ApplyFirmware,
        },
        // A delayed receipt cannot erase progress already accepted for this ID.
        Case {
            scenario: "stale receipt preserves the current partial receipt",
            operation: Some(previous_operation),
            accepted: false,
            expected_state: DpaInterfaceControllerState::ApplyFirmware,
        },
        // The terminal label alone cannot override an unsuccessful required phase.
        Case {
            scenario: "complete with failed reset cannot advance",
            operation: Some(FirmwareOperation {
                operation_id: operation_id.clone(),
                state: FirmwareOperationState::Complete.into(),
                phase: None,
                report: Some(FirmwareFlashReport {
                    flashed: true,
                    reset: Some(false),
                    ..Default::default()
                }),
                diagnostic: None,
            }),
            accepted: true,
            expected_state: DpaInterfaceControllerState::ApplyFirmware,
        },
        // Uncertain execution remains visible for intervention, not a retry.
        Case {
            scenario: "manual intervention preserves its diagnostic",
            operation: Some(FirmwareOperation {
                operation_id: operation_id.clone(),
                state: FirmwareOperationState::ManualIntervention.into(),
                phase: None,
                report: Some(FirmwareFlashReport::default()),
                diagnostic: Some("the prior burn result is unknown".into()),
            }),
            accepted: true,
            expected_state: DpaInterfaceControllerState::ApplyFirmware,
        },
        // A request with no selected work completes without inventing a burn
        // or requiring phase results for work that was never requested.
        Case {
            scenario: "completed no-work report permits advancement",
            operation: Some(FirmwareOperation {
                operation_id: operation_id.clone(),
                state: FirmwareOperationState::Complete.into(),
                report: Some(FirmwareFlashReport::default()),
                ..Default::default()
            }),
            accepted: true,
            expected_state: DpaInterfaceControllerState::ApplyProfile,
        },
        // A later success is a positive control: the monitor reaches this card
        // and advances when the stored report actually permits it.
        Case {
            scenario: "later successful report permits advancement",
            operation: Some(FirmwareOperation {
                operation_id: operation_id.clone(),
                state: FirmwareOperationState::Complete.into(),
                phase: None,
                report: Some(FirmwareFlashReport {
                    flashed: true,
                    reset: Some(true),
                    verified_image: Some(true),
                    verified_version: Some(true),
                    observed_version: Some("32.43.1014".into()),
                    expected_version: Some("32.43.1014".into()),
                }),
                diagnostic: None,
            }),
            accepted: true,
            expected_state: DpaInterfaceControllerState::ApplyProfile,
        },
    ] {
        if let Some(version) = completed_version.take() {
            // Exercise the next completion on a new persisted attempt, keeping
            // both successful report shapes on the same controller path.
            apply_version = version.increment();
            let mut txn = env.db_txn().await;
            assert_eq!(
                db::dpa_interface::try_update_controller_state(
                    &mut txn,
                    cards[0].id,
                    version,
                    apply_version,
                    &DpaInterfaceControllerState::ApplyFirmware,
                )
                .await
                .unwrap(),
                db::ConditionalWrite::Applied(())
            );
            txn.commit().await.unwrap();
            case.operation
                .as_mut()
                .expect("next attempt has a completion receipt")
                .operation_id = format!("dpa-firmware:{}:{apply_version}", cards[0].id);
        }
        // A valid field accompanying a stale receipt proves MAC routing reached
        // the merge; otherwise an early drop could masquerade as ID rejection.
        let profile_name = if case.operation.is_some() && !case.accepted {
            expected_profile = case.scenario;
            Some(case.scenario.to_string())
        } else {
            None
        };
        env.api
            .publish_mlx_observation_report(machine_request(
                PublishMlxObservationReportRequest {
                    report: Some(MlxObservationReport {
                        machine_id: Some(machine_id),
                        timestamp: None,
                        observations: vec![MlxObservation {
                            // Matching receipts need no device query. Rejected
                            // IDs must route by MAC before testing the ID guard.
                            device_info: (!case.accepted).then(|| MlxDeviceInfo {
                                base_mac: "00:11:22:33:44:55".into(),
                                pci_name: "0000:cc:00.0".into(),
                                ..Default::default()
                            }),
                            profile_name,
                            // Even a legacy success cannot substitute for a
                            // current correlated operation.
                            firmware_report: Some(legacy_report.clone()),
                            firmware_operation: case.operation.clone(),
                            ..Default::default()
                        }],
                    }),
                },
                machine_id,
            ))
            .await
            .unwrap();

        if case.accepted {
            expected_operation = case.operation.clone();
        }
        let expected_report = expected_operation
            .as_ref()
            .and_then(|operation| operation.report.clone())
            .map(|mut report| {
                report.flashed = case.expected_state == DpaInterfaceControllerState::ApplyProfile;
                report
            })
            .or_else(|| Some(legacy_report.clone()));

        // Independently reload the published report before the controller reads
        // it. Omitted unrelated observation fields must preserve card settings.
        let cards =
            db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
                .await
                .unwrap();
        assert_eq!(cards.len(), 1, "{}", case.scenario);
        assert_eq!(
            cards[0].controller_state.value,
            DpaInterfaceControllerState::ApplyFirmware
        );
        assert_eq!(cards[0].controller_state.version, apply_version);
        let state = cards[0].card_state.as_ref().unwrap();
        assert_eq!(state.lockmode, Some(DpaLockMode::Unlocked));
        assert_eq!(state.profile.as_deref(), Some(expected_profile));
        assert_eq!(state.profile_synced, Some(true));
        assert_eq!(
            state
                .firmware_operation
                .clone()
                .map(FirmwareOperation::from),
            expected_operation,
            "{}",
            case.scenario
        );
        assert_eq!(
            state.firmware_report.clone().map(FirmwareFlashReport::from),
            expected_report,
            "{}: retain the legacy report or project the accepted receipt",
            case.scenario
        );
        if expected_operation.is_some() {
            let stored: serde_json::Value =
                sqlx::query_scalar("SELECT card_state FROM dpa_interfaces WHERE id = $1")
                    .bind(cards[0].id)
                    .fetch_one(&env.pool)
                    .await
                    .unwrap();
            let legacy: LegacyCardState = serde_json::from_value(stored).unwrap();
            let report = legacy.firmware_report.unwrap();
            assert_eq!(
                report.flashed && report.reset.unwrap_or(true),
                case.expected_state == DpaInterfaceControllerState::ApplyProfile,
                "{}: legacy completion predicate",
                case.scenario
            );
        }

        monitor.run_single_iteration().await.unwrap();
        // An unchanged state alone could mean the monitor skipped this card.
        // Its last-iteration gauge must show that the one saved card was scanned;
        // the later successful report also proves the same path can advance it.
        assert_eq!(
            env.test_meter
                .formatted_metric("carbide_dpa_monitor_interfaces_scanned_count")
                .as_deref(),
            Some("1"),
            "{}",
            case.scenario
        );
        // Reload the controller's decision and retained report from storage.
        let cards =
            db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
                .await
                .unwrap();
        assert_eq!(cards.len(), 1, "{}", case.scenario);
        assert_eq!(cards[0].controller_state.value, case.expected_state);
        let version = cards[0].controller_state.version;
        if case.expected_state == DpaInterfaceControllerState::ApplyFirmware {
            assert_eq!(version, apply_version, "{}", case.scenario);
        } else {
            // increment() chooses its timestamp when the controller transitions,
            // so only the counter can be predicted before that write.
            assert_eq!(version.version_nr(), apply_version.version_nr() + 1);
            assert_ne!(version, apply_version);
            completed_version = Some(version);
        }
        let state = cards[0].card_state.as_ref().unwrap();
        assert_eq!(
            state
                .firmware_operation
                .clone()
                .map(FirmwareOperation::from),
            expected_operation,
            "{}",
            case.scenario
        );
        assert_eq!(
            state.firmware_report.clone().map(FirmwareFlashReport::from),
            expected_report,
            "{}: controller must preserve the legacy report projection",
            case.scenario
        );
    }

    // A receipt for the current `ApplyProfile` version must not replace the
    // completed firmware history, even though its ID passes the routing check.
    let profile_operation_id = format!(
        "dpa-firmware:{}:{}",
        cards[0].id,
        completed_version.expect("the final receipt completed firmware")
    );
    env.api
        .publish_mlx_observation_report(machine_request(
            PublishMlxObservationReportRequest {
                report: Some(MlxObservationReport {
                    machine_id: Some(machine_id),
                    observations: vec![MlxObservation {
                        device_info: Some(MlxDeviceInfo {
                            base_mac: "00:11:22:33:44:55".into(),
                            ..Default::default()
                        }),
                        profile_name: Some("next-profile".into()),
                        firmware_operation: Some(FirmwareOperation {
                            operation_id: profile_operation_id,
                            state: FirmwareOperationState::Failed.into(),
                            report: Some(FirmwareFlashReport::default()),
                            diagnostic: Some("receipt outside ApplyFirmware".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            },
            machine_id,
        ))
        .await
        .unwrap();
    let cards =
        db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
            .await
            .unwrap();
    let card = &cards[0];
    assert_eq!(
        card.controller_state.value,
        DpaInterfaceControllerState::ApplyProfile
    );
    let state = card.card_state.as_ref().unwrap();
    assert_eq!(state.profile.as_deref(), Some("next-profile"));
    assert_eq!(
        state
            .firmware_operation
            .clone()
            .map(FirmwareOperation::from),
        expected_operation
    );
    assert_eq!(
        state.firmware_report.clone().map(FirmwareFlashReport::from),
        expected_operation.unwrap().report
    );
}

/// Observations merge only after card identity and lock status pass validation.
/// A malformed receipt still preserves independent profile/lock observations.
#[crate::sqlx_test]
async fn firmware_observation_batch_merges_partial_and_malformed_reports(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let host_id: HostMachineId = host.id.into();
    let machine_id: MachineId = host_id.into();
    let first = firmware_test_card(&env.pool, host_id, "00:11:22:33:44:55", "cc:00.0").await;
    let second = firmware_test_card(&env.pool, host_id, "00:11:22:33:44:66", "dd:00.0").await;
    let operation = FirmwareOperation {
        operation_id: first.firmware_operation_id(),
        state: FirmwareOperationState::Running.into(),
        report: Some(FirmwareFlashReport {
            flashed: true,
            reset: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };

    env.api
        .publish_mlx_observation_report(machine_request(
            PublishMlxObservationReportRequest {
                report: Some(MlxObservationReport {
                    machine_id: Some(machine_id),
                    observations: vec![
                        // The burn evidence must survive later observations.
                        MlxObservation {
                            device_info: Some(MlxDeviceInfo {
                                base_mac: first.mac_address.to_string(),
                                ..Default::default()
                            }),
                            firmware_operation: Some(operation.clone()),
                            ..Default::default()
                        },
                        // An invalid lock enum rejects this whole observation;
                        // it cannot overwrite the receipt already merged above.
                        MlxObservation {
                            firmware_operation: Some(FirmwareOperation {
                                state: FirmwareOperationState::Complete.into(),
                                ..operation.clone()
                            }),
                            lock_status: Some(i32::MAX),
                            profile_synced: Some(true),
                            ..Default::default()
                        },
                        // A stale ID without device info cannot identify any
                        // card, even when its ancillary fields are valid.
                        MlxObservation {
                            firmware_operation: Some(FirmwareOperation {
                                operation_id: "stale-operation".into(),
                                ..operation.clone()
                            }),
                            profile_synced: Some(true),
                            ..Default::default()
                        },
                        // A matching ID reaches conversion, where the unknown
                        // state must not reject its valid profile/lock fields or
                        // roll back the other card's already accepted receipt.
                        MlxObservation {
                            firmware_operation: Some(FirmwareOperation {
                                operation_id: second.firmware_operation_id(),
                                state: i32::MAX,
                                report: Some(FirmwareFlashReport::default()),
                                ..Default::default()
                            }),
                            lock_status: Some(rpc::protos::mlx_device::LockStatus::Unlocked.into()),
                            profile_name: Some("valid-profile".into()),
                            profile_synced: Some(true),
                            firmware_report: Some(FirmwareFlashReport {
                                flashed: true,
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        // The same card's omitted receipt preserves the earlier
                        // update in this batch, not the pre-request snapshot.
                        MlxObservation {
                            device_info: Some(MlxDeviceInfo {
                                base_mac: first.mac_address.to_string(),
                                ..Default::default()
                            }),
                            profile_name: Some("later-profile".into()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }),
            },
            machine_id,
        ))
        .await
        .unwrap();

    // Reload both rows independently: success from the endpoint alone would
    // miss a rolled-back receipt, an overwritten mirror, or lost valid fields.
    let cards =
        db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
            .await
            .unwrap();
    assert_eq!(cards.len(), 2);
    let first_state = cards
        .iter()
        .find(|card| card.id == first.id)
        .unwrap()
        .card_state
        .as_ref()
        .unwrap();
    assert_eq!(first_state.profile.as_deref(), Some("later-profile"));
    assert_eq!(first_state.lockmode, None);
    assert_eq!(first_state.profile_synced, None);
    assert_eq!(
        first_state
            .firmware_operation
            .clone()
            .map(FirmwareOperation::from),
        Some(operation.clone())
    );
    assert_eq!(
        first_state
            .firmware_report
            .clone()
            .map(FirmwareFlashReport::from),
        Some(FirmwareFlashReport {
            flashed: false,
            ..operation.report.clone().unwrap()
        })
    );
    let second_state = cards
        .iter()
        .find(|card| card.id == second.id)
        .unwrap()
        .card_state
        .as_ref()
        .unwrap();
    assert_eq!(second_state.lockmode, Some(DpaLockMode::Unlocked));
    assert_eq!(second_state.profile.as_deref(), Some("valid-profile"));
    assert_eq!(second_state.profile_synced, Some(true));
    assert!(second_state.firmware_operation.is_none());
    assert!(second_state.firmware_report.is_none());

    // A current operation ID for the first card cannot lend authority to
    // device info for the second. Reject all fields before touching either row.
    env.api
        .publish_mlx_observation_report(machine_request(
            PublishMlxObservationReportRequest {
                report: Some(MlxObservationReport {
                    machine_id: Some(machine_id),
                    observations: vec![MlxObservation {
                        device_info: Some(MlxDeviceInfo {
                            base_mac: second.mac_address.to_string(),
                            ..Default::default()
                        }),
                        firmware_operation: Some(FirmwareOperation {
                            state: FirmwareOperationState::Failed.into(),
                            ..operation
                        }),
                        lock_status: Some(rpc::protos::mlx_device::LockStatus::Locked.into()),
                        profile_name: Some("wrong-card-profile".into()),
                        profile_synced: Some(false),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            },
            machine_id,
        ))
        .await
        .unwrap();
    let after =
        db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
            .await
            .unwrap();
    assert_eq!(after.len(), cards.len());
    for before in &cards {
        let after = after.iter().find(|card| card.id == before.id).unwrap();
        assert_eq!(
            serde_json::to_value(&after.card_state).unwrap(),
            serde_json::to_value(&before.card_state).unwrap(),
            "contradictory identities must preserve card {}",
            before.id
        );
        assert_eq!(after.controller_state.value, before.controller_state.value);
        assert_eq!(
            after.controller_state.version,
            before.controller_state.version
        );
    }
}

/// Legacy writes roll back together while separately committed generic evidence
/// survives. Retrying the mixed request completes both without replaying progress.
#[crate::sqlx_test]
async fn firmware_observation_write_failure_rolls_back_and_allows_retry(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let host_id: HostMachineId = host.id.into();
    let machine_id: MachineId = host_id.into();
    let admitted = model::test_support::nic_firmware::operation();
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine::update_state(
        &mut txn,
        &host_id,
        &model::machine::ManagedHostState::NicFirmwareUpdating {
            operation: admitted.clone(),
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let cards = [
        firmware_test_card(&env.pool, host_id, "00:11:22:33:44:55", "cc:00.0").await,
        firmware_test_card(&env.pool, host_id, "00:11:22:33:44:66", "dd:00.0").await,
    ];
    let operations = cards.each_ref().map(|card| FirmwareOperation {
        operation_id: card.firmware_operation_id(),
        state: FirmwareOperationState::Failed.into(),
        report: Some(FirmwareFlashReport {
            flashed: true,
            ..Default::default()
        }),
        ..Default::default()
    });

    // Reject only the second write, after the first card's receipt has reached
    // PostgreSQL. This exercises a real transaction failure, not invalid input.
    sqlx::query(
        "ALTER TABLE dpa_interfaces ADD CONSTRAINT test_reject_card_observation
         CHECK (card_state ->> 'profile' <> 'rejected-profile')",
    )
    .execute(&env.pool)
    .await
    .unwrap();
    let request = PublishMlxObservationReportRequest {
        report: Some(MlxObservationReport {
            machine_id: Some(machine_id),
            observations: vec![
                // Generic evidence commits to machine state separately. A
                // later legacy failure must not lose it or replay its CAS.
                MlxObservation {
                    firmware_update_result: Some(MlxDeviceUpdateFirmwareResult {
                        operation_id: admitted.operation_id.clone(),
                        phase_id: admitted.operation_id.clone(),
                        pci_name: admitted.targets[0].pci_name.clone(),
                        result: Some(mlx_device_update_firmware_result::Result::Receipt(
                            FirmwareOperation {
                                operation_id: admitted.operation_id.clone(),
                                state: FirmwareOperationState::Running.into(),
                                report: Some(Default::default()),
                                ..Default::default()
                            },
                        )),
                    }),
                    ..Default::default()
                },
                MlxObservation {
                    firmware_operation: Some(operations[0].clone()),
                    ..Default::default()
                },
                MlxObservation {
                    firmware_operation: Some(operations[1].clone()),
                    profile_name: Some("rejected-profile".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }),
    };
    let (result, logs) = capture_logs_async(
        env.api
            .publish_mlx_observation_report(machine_request(request.clone(), machine_id)),
    )
    .await;
    let error = result.unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
    assert_eq!(error.message(), "internal database error");
    let generic_committed = db::machine::find_one(&env.pool, &host_id, Default::default())
        .await
        .unwrap()
        .unwrap();
    let model::machine::ManagedHostState::NicFirmwareUpdating { operation } =
        &generic_committed.state.value
    else {
        panic!("the admitted operation must remain active")
    };
    assert_eq!(
        operation.targets[0].receipt.as_ref().unwrap().state,
        carbide_libmlx_model::firmware::operation::FirmwareOperationState::Running
    );
    let source = std::error::Error::source(&error)
        .expect("database status source")
        .downcast_ref::<crate::errors::CarbideErrorWithLocation>()
        .expect("Carbide error source");
    let crate::errors::CarbideError::DBError(annotated) = &source.error else {
        panic!("expected the original database error: {source:?}");
    };
    let database_error = annotated
        .source
        .as_database_error()
        .expect("database constraint error");
    assert_eq!(
        database_error.constraint(),
        Some("test_reject_card_observation")
    );
    // The first failed receipt reached PostgreSQL but was rolled back. Its
    // attention warning must wait until the whole batch has committed.
    assert!(
        logs.iter()
            .all(|log| log.message != "NIC firmware operation requires operator attention")
    );

    // An independent read must find neither receipt, including the earlier
    // successful statement, and no controller version may have changed.
    let persisted =
        db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
            .await
            .unwrap();
    assert_eq!(persisted.len(), cards.len());
    for before in &cards {
        let after = persisted.iter().find(|card| card.id == before.id).unwrap();
        assert_eq!(
            after.controller_state.version,
            before.controller_state.version
        );
        assert_eq!(
            after.controller_state.value,
            DpaInterfaceControllerState::ApplyFirmware
        );
        assert_eq!(
            serde_json::to_value(&after.card_state).unwrap(),
            serde_json::to_value(&before.card_state).unwrap()
        );
    }

    // Remove the injected failure and submit the identical batch: retry must
    // persist both receipts and publish their attention warnings.
    sqlx::query("ALTER TABLE dpa_interfaces DROP CONSTRAINT test_reject_card_observation")
        .execute(&env.pool)
        .await
        .unwrap();
    let (result, logs) = capture_logs_async(
        env.api
            .publish_mlx_observation_report(machine_request(request, machine_id)),
    )
    .await;
    result.unwrap();
    let generic_after_retry = db::machine::find_one(&env.pool, &host_id, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        generic_after_retry.state.value,
        generic_committed.state.value
    );
    assert_eq!(
        generic_after_retry.state.version,
        generic_committed.state.version
    );
    let attention: Vec<_> = logs
        .iter()
        .filter(|log| log.message == "NIC firmware operation requires operator attention")
        .map(|log| {
            (
                log.field("dpa_interface_id").unwrap().to_string(),
                log.field("operation_id").unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        attention,
        cards
            .iter()
            .zip(&operations)
            .map(|(card, operation)| (card.id.to_string(), operation.operation_id.clone()))
            .collect::<Vec<_>>()
    );
    let persisted =
        db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
            .await
            .unwrap();
    assert_eq!(persisted.len(), cards.len());
    for (before, operation) in cards.iter().zip(operations) {
        let after = persisted.iter().find(|card| card.id == before.id).unwrap();
        let state = after.card_state.as_ref().unwrap();
        assert_eq!(
            state
                .firmware_operation
                .clone()
                .map(FirmwareOperation::from),
            Some(operation.clone())
        );
        assert_eq!(
            state.firmware_report.clone().map(FirmwareFlashReport::from),
            Some(FirmwareFlashReport {
                flashed: false,
                ..operation.report.unwrap()
            })
        );
    }
}

/// An observation waiting behind another writer must merge the committed receipt
/// after its row lock is acquired, even when the waiting report omits firmware.
#[crate::sqlx_test]
async fn firmware_observation_waits_for_current_card_state(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let host_id: HostMachineId = host.id.into();
    let machine_id: MachineId = host_id.into();
    let card = firmware_test_card(&env.pool, host_id, "00:11:22:33:44:55", "cc:00.0").await;
    let operation = FirmwareOperation {
        operation_id: card.firmware_operation_id(),
        state: FirmwareOperationState::Running.into(),
        report: Some(FirmwareFlashReport {
            flashed: true,
            reset: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };

    let mut writer = env.pool.txn_begin().await.unwrap();
    let mut locked_card =
        db::dpa_interface::find_svpc_by_machine_id_for_update(&mut writer, host_id)
            .await
            .unwrap()
            .pop()
            .unwrap();
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    let publish = env.api.publish_mlx_observation_report(machine_request(
        PublishMlxObservationReportRequest {
            report: Some(MlxObservationReport {
                machine_id: Some(machine_id),
                observations: vec![MlxObservation {
                    device_info: Some(MlxDeviceInfo {
                        base_mac: card.mac_address.to_string(),
                        ..Default::default()
                    }),
                    profile_name: Some("concurrent-profile".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        },
        machine_id,
    ));
    let commit_receipt = async {
        // Waiting at the locked read, rather than only at UPDATE, proves the
        // omission cannot be merged against the earlier empty card state.
        crate::tests::wait_for_blocked_query(&env.pool, writer_pid, "ORDER BY id FOR UPDATE").await;
        locked_card.card_state = Some(CardState {
            firmware_report: operation.report.clone().map(Into::into),
            firmware_operation: Some(operation.clone().try_into().unwrap()),
            ..Default::default()
        });
        db::dpa_interface::update_card_state(&mut writer, locked_card)
            .await
            .unwrap();
        writer.commit().await.unwrap();
    };
    let (published, ()) = tokio::join!(publish, commit_receipt);
    published.unwrap();

    let cards =
        db::dpa_interface::find_by_machine_id(&env.pool, host_id, DpaSearchConfig::default())
            .await
            .unwrap();
    assert_eq!(cards.len(), 1);
    let state = cards[0].card_state.as_ref().unwrap();
    assert_eq!(state.profile.as_deref(), Some("concurrent-profile"));
    assert_eq!(
        state
            .firmware_operation
            .clone()
            .map(FirmwareOperation::from),
        Some(operation.clone())
    );
    assert_eq!(
        state.firmware_report.clone().map(FirmwareFlashReport::from),
        operation.report
    );
}

#[crate::sqlx_test]
async fn startup_retains_generic_observations_without_svpc(pool: sqlx::PgPool) {
    let mut config = get_config();
    config.ewethers_config = None;
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await;
    let host = create_managed_host(&env).await;
    let machine_id: MachineId = host.id.into();
    let host_machine_id = HostMachineId::try_from(machine_id).unwrap();
    assert!(!env.api.runtime_config.is_svpc_enabled());

    env.api
        .publish_mlx_device_report(machine_request(
            PublishMlxDeviceReportRequest {
                report: Some(report(Some(machine_id), 2)),
            },
            machine_id,
        ))
        .await
        .unwrap();
    let stored = observation(&env.pool, host_machine_id).await.unwrap();
    assert_eq!(
        stored.devices[0].part_number.as_deref(),
        Some("unknown-part-number")
    );
    assert_eq!(stored.devices[0].base_mac, None);
    assert!(
        db::dpa_interface::find_by_machine_id(
            &env.pool,
            host_machine_id,
            DpaSearchConfig::default()
        )
        .await
        .unwrap()
        .is_empty()
    );

    // An older report and a newer unbound publication must both leave the
    // authenticated snapshot unchanged, even though both RPCs succeed.
    for request in [
        machine_request(
            PublishMlxDeviceReportRequest {
                report: Some(report(Some(machine_id), 1)),
            },
            machine_id,
        ),
        Request::new(PublishMlxDeviceReportRequest {
            report: Some(report(Some(machine_id), 3)),
        }),
    ] {
        env.api.publish_mlx_device_report(request).await.unwrap();
        assert_eq!(
            observation(&env.pool, host_machine_id).await.as_ref(),
            Some(&stored)
        );
    }
}

#[crate::sqlx_test]
async fn startup_snapshot_failure_still_processes_dpa_data(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let machine_id: MachineId = host.id.into();
    let host_machine_id = HostMachineId::try_from(machine_id).unwrap();
    assert!(env.api.runtime_config.is_svpc_enabled());

    // Fail only the new snapshot statement; independent DPA writes still work.
    sqlx::query(
        "ALTER TABLE machines ADD CONSTRAINT test_reject_mlx_observation
         CHECK (mlx_device_observation IS NULL)",
    )
    .execute(&env.pool)
    .await
    .unwrap();
    let mut device_report = report(Some(machine_id), 2);
    device_report.devices[0].base_mac = "00:11:22:33:44:55".into();
    device_report.devices[0].device_description = "ConnectX-8 SuperNIC".into();
    let error = env
        .api
        .publish_mlx_device_report(machine_request(
            PublishMlxDeviceReportRequest {
                report: Some(device_report),
            },
            machine_id,
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
    assert_eq!(error.message(), "internal database error");
    let source = std::error::Error::source(&error)
        .expect("database status source")
        .downcast_ref::<crate::errors::CarbideErrorWithLocation>()
        .expect("Carbide error source");
    let crate::errors::CarbideError::DBError(annotated) = &source.error else {
        panic!("expected the original database error: {source:?}");
    };
    let database_error = annotated
        .source
        .as_database_error()
        .expect("database constraint error");
    assert_eq!(
        database_error.constraint(),
        Some("test_reject_mlx_observation")
    );
    assert_eq!(observation(&env.pool, host_machine_id).await, None);

    let interfaces = db::dpa_interface::find_by_machine_id(
        &env.pool,
        host_machine_id,
        DpaSearchConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(interfaces.len(), 1);
    assert_eq!(
        interfaces[0]
            .device_info
            .as_ref()
            .unwrap()
            .fw_version_current
            .as_deref(),
        Some("2")
    );
}

#[crate::sqlx_test]
async fn stored_device_identities_include_secondary_dpu_without_scout(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host_multi_dpu(&env, 2).await;
    let machine_id: MachineId = host.id.into();
    let host_machine_id = HostMachineId::try_from(machine_id).unwrap();
    let machine = db::machine::find_one(&env.pool, &host_machine_id, Default::default())
        .await
        .unwrap()
        .unwrap();
    let secondary_interface = machine
        .status
        .interfaces
        .iter()
        .find(|interface| {
            !interface.primary_interface && interface.attached_dpu_machine_id.is_some()
        })
        .expect("fixture has a secondary managed-DPU interface");
    let request = MlxAdminDeviceIdentitiesRequest {
        machine_id: Some(machine_id),
    };
    assert!(!env.api.scout_stream_registry.is_connected(machine_id).await);
    assert_eq!(
        env.api
            .mlx_admin_show_device_identities(Request::new(request.clone()))
            .await
            .unwrap()
            .into_inner()
            .report,
        None
    );

    let devices = [
        MlxDeviceInfo {
            pci_name: "01:00.0".into(),
            device_type: "ConnectX8".into(),
            base_guid: Some("b8599f030023f954".into()),
            fw_version_current: "40.45.1000".into(),
            ..Default::default()
        },
        MlxDeviceInfo {
            pci_name: "02:00.0".into(),
            device_type: "BlueField3".into(),
            base_mac: secondary_interface.mac_address.to_string(),
            ..Default::default()
        },
    ];
    let stored = MlxDeviceObservation {
        observed_at: "2026-09-29T00:00:00Z".parse().unwrap(),
        received_at: None,
        devices: devices
            .iter()
            .cloned()
            .map(TryInto::try_into)
            .collect::<Result<_, _>>()
            .unwrap(),
    };
    let mut connection = env.pool.acquire().await.unwrap();
    assert_eq!(
        db::machine::update_mlx_device_observation(&mut connection, &host_machine_id, &stored)
            .await
            .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    drop(connection);
    let saved = db::machine::find_one(&env.pool, &host_machine_id, Default::default())
        .await
        .unwrap()
        .unwrap()
        .status
        .mlx_device_observation;

    let response = env
        .api
        .mlx_admin_show_device_identities(Request::new(request))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        response.report,
        Some(MlxDeviceIdentityReport {
            observed_at: Some(stored.observed_at.into()),
            devices: vec![
                MlxDeviceIdentity {
                    device_info: Some(devices[0].clone()),
                    managed_dpu_machine_ids: vec![],
                },
                MlxDeviceIdentity {
                    device_info: Some(devices[1].clone()),
                    managed_dpu_machine_ids: vec![
                        secondary_interface.attached_dpu_machine_id.unwrap().into(),
                    ],
                },
            ],
        })
    );
    let after = db::machine::find_one(&env.pool, &host_machine_id, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.status.mlx_device_observation, saved);
    assert_eq!(after.state.value, machine.state.value);
    assert_eq!(after.state.version, machine.state.version);
    assert!(!env.api.scout_stream_registry.is_connected(machine_id).await);
}

#[crate::sqlx_test]
async fn device_identity_requests_require_an_existing_host(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    for (scenario, machine_id, expected_code) in [
        ("missing machine ID", None, tonic::Code::InvalidArgument),
        (
            "DPU machine ID",
            Some(
                "fm100dskla0ihp0pn4tv7v1js2k2mo37sl0jjr8141okqg8pjpdpfihaa80"
                    .parse()
                    .unwrap(),
            ),
            tonic::Code::InvalidArgument,
        ),
        (
            "unknown host",
            Some(
                "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530"
                    .parse()
                    .unwrap(),
            ),
            tonic::Code::NotFound,
        ),
    ] {
        let error = env
            .api
            .mlx_admin_show_device_identities(Request::new(MlxAdminDeviceIdentitiesRequest {
                machine_id,
            }))
            .await
            .unwrap_err();
        assert_eq!(error.code(), expected_code, "{scenario}");
    }
}

// Feed the real Tonic decoder so these tests exercise Init authentication and
// the production forwarding task, not a separate observation-only entry point.
pub(super) async fn scout_connection(
    api: &Api,
    machine_id: MachineId,
    authenticated_machine_id: Option<MachineId>,
) -> Result<(mpsc::Sender<ScoutStreamApiBoundMessage>, ScoutStreamType), tonic::Status> {
    let (sender, receiver) = mpsc::channel::<ScoutStreamApiBoundMessage>(4);
    sender
        .send(ScoutStreamApiBoundMessage {
            register_evidence: None,
            flow_uuid: None,
            payload: Some(scout_stream_api_bound_message::Payload::Init(
                ScoutStreamInitRequest {
                    register_device_evidence_supported: true,
                    machine_id: Some(machine_id),
                },
            )),
        })
        .await
        .unwrap();
    let body = Body::from_stream(ReceiverStream::new(receiver).map(|message| {
        let encoded = message.encode_to_vec();
        let mut frame = Vec::with_capacity(5 + encoded.len());
        frame.push(0);
        frame.extend_from_slice(&u32::try_from(encoded.len()).unwrap().to_be_bytes());
        frame.extend_from_slice(&encoded);
        Ok::<_, Infallible>(frame)
    }));
    let stream = Streaming::new_request(ProstDecoder::new(Default::default()), body, None, None);
    let request = match authenticated_machine_id {
        Some(source) => machine_request(stream, source),
        None => Request::new(stream),
    };
    let response = api.scout_stream(request).await?;
    Ok((sender, response.into_inner()))
}

pub(super) async fn live_report(
    api: &Api,
    machine_id: MachineId,
    sender: &mpsc::Sender<ScoutStreamApiBoundMessage>,
    requests: &mut ScoutStreamType,
    report: MlxDeviceReport,
) {
    let read = api.mlx_admin_show_machine(Request::new(MlxAdminDeviceReportRequest {
        machine_id: Some(machine_id),
    }));
    let reply = async {
        let request = requests.next().await.unwrap().unwrap();
        sender
            .send(ScoutStreamApiBoundMessage {
                register_evidence: None,
                flow_uuid: request.flow_uuid,
                payload: Some(
                    scout_stream_api_bound_message::Payload::MlxDeviceInfoReportResponse(
                        MlxDeviceInfoReportResponse {
                            reply: Some(mlx_device_info_report_response::Reply::DeviceReport(
                                report.clone(),
                            )),
                        },
                    ),
                ),
            })
            .await
            .unwrap();
    };
    let (response, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(read, reply) })
            .await
            .expect("live report did not complete within the test deadline");
    assert_eq!(response.unwrap().into_inner().device_report, Some(report));
}

#[crate::sqlx_test]
async fn live_reports_use_authenticated_stream_identity(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let machine_id: MachineId = host.id.into();
    let host_machine_id = HostMachineId::try_from(machine_id).unwrap();
    let other_machine: MachineId = host.dpu().id.into();

    let mismatch = scout_connection(&env.api, machine_id, Some(other_machine)).await;
    assert_eq!(
        mismatch.err().unwrap().code(),
        tonic::Code::PermissionDenied
    );
    assert!(!env.api.scout_stream_registry.is_connected(machine_id).await);

    let (sender, mut requests) = scout_connection(&env.api, machine_id, Some(machine_id))
        .await
        .unwrap();
    live_report(
        &env.api,
        machine_id,
        &sender,
        &mut requests,
        report(None, 1),
    )
    .await;
    let stored = observation(&env.pool, host_machine_id).await.unwrap();
    assert_eq!(stored.devices[0].fw_version_current.as_deref(), Some("1"));

    // A malformed report is still returned to the admin caller as received,
    // but it cannot erase the previous successful observation.
    live_report(
        &env.api,
        machine_id,
        &sender,
        &mut requests,
        MlxDeviceReport {
            timestamp: None,
            ..report(None, 2)
        },
    )
    .await;
    assert_eq!(
        observation(&env.pool, host_machine_id).await.as_ref(),
        Some(&stored)
    );

    // The simulator's unbound stream can still answer reads, without gaining
    // the ability to update a machine's authenticated observations.
    let (unbound_sender, mut unbound_requests) =
        scout_connection(&env.api, machine_id, None).await.unwrap();
    live_report(
        &env.api,
        machine_id,
        &unbound_sender,
        &mut unbound_requests,
        report(None, 3),
    )
    .await;
    assert_eq!(
        observation(&env.pool, host_machine_id).await.as_ref(),
        Some(&stored)
    );
}

#[crate::sqlx_test]
async fn live_report_is_returned_when_snapshot_write_fails(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let machine_id: MachineId = host.id.into();
    let host_machine_id = HostMachineId::try_from(machine_id).unwrap();
    let (sender, mut requests) = scout_connection(&env.api, machine_id, Some(machine_id))
        .await
        .unwrap();
    sqlx::query(
        "ALTER TABLE machines ADD CONSTRAINT test_reject_mlx_observation
         CHECK (mlx_device_observation IS NULL)",
    )
    .execute(&env.pool)
    .await
    .unwrap();
    live_report(
        &env.api,
        machine_id,
        &sender,
        &mut requests,
        report(None, 2),
    )
    .await;
    assert_eq!(observation(&env.pool, host_machine_id).await, None);
    sqlx::query("ALTER TABLE machines DROP CONSTRAINT test_reject_mlx_observation")
        .execute(&env.pool)
        .await
        .unwrap();

    live_report(
        &env.api,
        machine_id,
        &sender,
        &mut requests,
        report(None, 3),
    )
    .await;
    assert_eq!(
        observation(&env.pool, host_machine_id)
            .await
            .unwrap()
            .devices[0]
            .fw_version_current
            .as_deref(),
        Some("3")
    );
}

/// A caller can disappear while Scout still has the request. Only valid
/// completion from the saved DPU settles it, even after that DPU detaches.
#[crate::sqlx_test]
async fn live_mlx_hardware_dispatch_survives_a_lost_caller(pool: sqlx::PgPool) {
    use model::hardware_dispatch::{HardwareDispatchOwner, MlxAdminCommand};
    use rpc::protos::mlx_device as pb;

    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let machine_id: MachineId = host.dpu().id.into();
    let host_id = *host.id;
    let (sender, mut requests) = scout_connection(&env.api, machine_id, Some(machine_id))
        .await
        .unwrap();
    let api = Arc::clone(&env.api);
    let caller = tokio::spawn(async move { dispatch_config_set(&api, machine_id).await });
    let request = tokio::time::timeout(Duration::from_secs(5), requests.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let saved = saved_dispatch(&env.pool, host_id).await;
    assert_eq!(
        saved.token,
        uuid::Uuid::try_from(request.flow_uuid.clone().unwrap()).unwrap()
    );
    assert_eq!(
        saved.owner,
        HardwareDispatchOwner::MlxAdmin {
            machine_id,
            command: MlxAdminCommand::ConfigSet
        }
    );
    assert!(saved.is_pending());
    assert!(
        env.api
            .scout_stream_registry
            .has_waiter(machine_id, saved.token)
            .await
    );
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    // Scout can stay silent forever. Dropping this RPC must release its response
    // channel while the separate durable hardware command still owns the host.
    assert!(
        !env.api
            .scout_stream_registry
            .has_waiter(machine_id, saved.token)
            .await
    );
    assert_eq!(saved_dispatch(&env.pool, host_id).await, saved);

    // The same token on another authenticated machine is not this DPU's result.
    let host_machine: MachineId = host_id.into();
    let (other_sender, mut other_requests) =
        scout_connection(&env.api, host_machine, Some(host_machine))
            .await
            .unwrap();
    other_sender
        .send(config_set_reply(request.flow_uuid.clone()))
        .await
        .unwrap();
    ping_barrier(&env.api, host_machine, &other_sender, &mut other_requests).await;
    assert_eq!(saved_dispatch(&env.pool, host_id).await, saved);

    // Exact-token invalid evidence must pass through the real ingress guard.
    // These rows protect that wiring; the pure table covers individual shapes.
    for payload in [
        None,
        Some(
            scout_stream_api_bound_message::Payload::MlxDeviceConfigSetResponse(
                pb::MlxDeviceConfigSetResponse {
                    reply: Some(pb::mlx_device_config_set_response::Reply::Error(
                        Default::default(),
                    )),
                },
            ),
        ),
        Some(
            scout_stream_api_bound_message::Payload::MlxDeviceConfigSyncResponse(Default::default()),
        ),
    ] {
        sender
            .send(ScoutStreamApiBoundMessage {
                register_evidence: None,
                flow_uuid: request.flow_uuid.clone(),
                payload,
            })
            .await
            .unwrap();
        ping_barrier(&env.api, machine_id, &sender, &mut requests).await;
        assert_eq!(saved_dispatch(&env.pool, host_id).await, saved);
    }

    // Topology is not completion. A reply on the original live stream must find
    // its original host by the durable token, without the current attachment.
    sqlx::query("UPDATE machine_interfaces SET attached_dpu_machine_id = NULL WHERE machine_id = $1 AND attached_dpu_machine_id = $2")
        .bind(host_id).bind(machine_id).execute(&env.pool).await.unwrap();
    sender
        .send(config_set_reply(request.flow_uuid))
        .await
        .unwrap();
    ping_barrier(&env.api, machine_id, &sender, &mut requests).await;
    let settled = saved_dispatch(&env.pool, host_id).await;
    assert_eq!(settled.token, saved.token);
    assert_eq!(settled.owner, saved.owner);
    assert!(settled.settled_at.is_some());

    // A retained ordinary reboot can share this host's stream identity, but an
    // exact-token MLX success still cannot establish its completion.
    let current = db::machine::find_one(&env.pool, &host_id, Default::default())
        .await
        .unwrap()
        .unwrap();
    let reboot_owner = HardwareDispatchOwner::InstanceReboot {
        machine_id: host_id,
        instance_id: carbide_uuid::instance::InstanceId::new(),
        bmc: current.status.bmc_info,
        first_attempt_at: None,
        last_attempt_at: Some(chrono::Utc::now()),
        reconcile_after: Some(chrono::Utc::now() + chrono::Duration::minutes(9)),
    };
    let reboot_token = uuid::Uuid::new_v4();
    let mut txn = env.pool.begin().await.unwrap();
    db::hardware_dispatch::begin(txn.as_mut(), reboot_token, &reboot_owner)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let reboot = saved_dispatch(&env.pool, host_id).await;
    other_sender
        .send(config_set_reply(Some(reboot_token.into())))
        .await
        .unwrap();
    ping_barrier(&env.api, host_machine, &other_sender, &mut other_requests).await;
    assert_eq!(saved_dispatch(&env.pool, host_id).await, reboot);
    assert!(reboot.is_pending());

    // The shared public MLX entrypoint also respects that other owner's exclusion.
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        dispatch_config_set(&env.api, host_machine),
    )
    .await
    .expect("a queued reboot must reject MLX work without waiting for Scout")
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("reserved by hardware command"));
    assert_eq!(saved_dispatch(&env.pool, host_id).await, reboot);
}

/// Drive the public mutation boundary without repeating its request fixture.
async fn dispatch_config_set(
    api: &Api,
    machine_id: MachineId,
) -> Result<tonic::Response<rpc::protos::mlx_device::MlxAdminConfigSetResponse>, tonic::Status> {
    api.mlx_admin_config_set(Request::new(
        rpc::protos::mlx_device::MlxAdminConfigSetRequest {
            machine_id: Some(machine_id),
            device_id: "0000:01:00.0".into(),
            ..Default::default()
        },
    ))
    .await
}

/// Reload the stored record independently of sender and connection lifetimes.
async fn saved_dispatch(
    pool: &sqlx::PgPool,
    host: HostMachineId,
) -> model::hardware_dispatch::HardwareDispatch {
    db::machine::find_one(pool, &host, Default::default())
        .await
        .unwrap()
        .unwrap()
        .status
        .hardware_dispatch
        .unwrap()
}

/// A successful zero-change result still establishes the command completed.
fn config_set_reply(flow_uuid: Option<rpc::common::Uuid>) -> ScoutStreamApiBoundMessage {
    use rpc::protos::mlx_device as pb;
    ScoutStreamApiBoundMessage {
        register_evidence: None,
        flow_uuid,
        payload: Some(
            scout_stream_api_bound_message::Payload::MlxDeviceConfigSetResponse(
                pb::MlxDeviceConfigSetResponse {
                    reply: Some(pb::mlx_device_config_set_response::Reply::TotalApplied(0)),
                },
            ),
        ),
    }
}

/// A read-only ping on the same FIFO proves preceding replies were processed,
/// without requiring a machine-row write that could hide settlement lock waits.
async fn ping_barrier(
    api: &Api,
    machine_id: MachineId,
    sender: &mpsc::Sender<ScoutStreamApiBoundMessage>,
    requests: &mut ScoutStreamType,
) {
    let ping = api.scout_stream_ping(Request::new(rpc::forge::ScoutStreamAdminPingRequest {
        machine_id: Some(machine_id),
    }));
    let reply = async {
        let request = requests.next().await.unwrap().unwrap();
        sender
            .send(ScoutStreamApiBoundMessage {
                register_evidence: None,
                flow_uuid: request.flow_uuid,
                payload: Some(
                    scout_stream_api_bound_message::Payload::ScoutStreamAgentPingResponse(
                        rpc::forge::ScoutStreamAgentPingResponse {
                            reply: Some(rpc::forge::scout_stream_agent_ping_response::Reply::Pong(
                                "test barrier".into(),
                            )),
                        },
                    ),
                ),
            })
            .await
            .unwrap();
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(ping, reply) })
            .await
            .expect("Scout reader must keep routing replies");
    result.unwrap();
}

/// A queue closed after the connected precheck is a proof of local non-enqueue,
/// distinct from a disconnected caller after the command may have reached Scout.
#[crate::sqlx_test]
async fn live_mlx_hardware_dispatch_settles_a_rejected_dpu_enqueue(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let machine_id: MachineId = host.dpu().id.into();
    let host_id = *host.id;
    let (commands, receiver) = mpsc::channel(1);
    let (_replies, replies) = mpsc::channel(1);
    env.api
        .scout_stream_registry
        .register(machine_id, commands, replies, false)
        .await;
    drop(receiver);
    let error = dispatch_config_set(&env.api, machine_id).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
    let saved = db::machine::find_one(&env.pool, &host_id, Default::default())
        .await
        .unwrap()
        .unwrap()
        .status
        .hardware_dispatch
        .unwrap();
    assert!(
        !saved.is_pending(),
        "only the never-enqueued command releases its host"
    );
    assert_eq!(
        saved.owner,
        model::hardware_dispatch::HardwareDispatchOwner::MlxAdmin {
            machine_id,
            command: model::hardware_dispatch::MlxAdminCommand::ConfigSet,
        }
    );
    assert!(!saved.token.is_nil());
    // The same closed stream proves non-delivery even when Core cannot release
    // the subsequent reservation. The caller needs the exact saved token then.
    sqlx::query("ALTER TABLE machines ADD CONSTRAINT reject_mlx_settlement CHECK (hardware_dispatch->>'settled_at' IS NULL) NOT VALID")
        .execute(&env.pool).await.unwrap();
    let error = dispatch_config_set(&env.api, machine_id).await.unwrap_err();
    let pending = saved_dispatch(&env.pool, host_id).await;
    assert!(pending.is_pending());
    assert_ne!(pending.token, saved.token);
    assert_eq!(error.code(), tonic::Code::Internal);
    assert!(error.message().contains(&pending.token.to_string()));
    assert!(error.message().contains("was not sent to Scout"));
    env.api.scout_stream_registry.unregister(machine_id).await;

    // FindMachinesByIds returns the retained reservation on its host, even for a DPU target.
    let machines = env
        .api
        .find_machines_by_ids(Request::new(rpc::forge::MachinesByIdsRequest {
            machine_ids: vec![host_id.into(), machine_id],
            include_history: false,
        }))
        .await
        .unwrap()
        .into_inner()
        .machines;
    let dispatch_for = |id| {
        machines
            .iter()
            .find(|machine| machine.id == Some(id))
            .unwrap()
            .status
            .as_ref()
            .unwrap()
            .nic_firmware_dispatch
            .as_ref()
    };
    assert_eq!(dispatch_for(host_id.into()), Some(&pending.into()));
    assert_eq!(dispatch_for(machine_id), None);
}

/// An unattached DPU has no host reservation. Preserve its unbounded stream wait
/// beyond the tracked-host deadline rather than reporting a nonexistent claim.
#[crate::sqlx_test]
async fn hardware_dispatch_unattached_dpu_keeps_its_existing_wait(pool: sqlx::PgPool) {
    use rpc::protos::mlx_device as pb;

    let env = create_test_env(pool).await;
    let machine_id: MachineId = model::test_support::machine_snapshot::dpu_machine_id(0).into();
    let (commands, mut requests) = mpsc::channel(1);
    let (replies, responses) = mpsc::channel(1);
    env.api
        .scout_stream_registry
        .register(machine_id, commands, responses, true)
        .await;
    let api = Arc::clone(&env.api);
    let mut caller = tokio::spawn(async move {
        api.mlx_admin_config_set(Request::new(pb::MlxAdminConfigSetRequest {
            machine_id: Some(machine_id),
            device_id: "0000:01:00.0".into(),
            ..Default::default()
        }))
        .await
    });
    let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("the unattached DPU request must enqueue")
        .unwrap()
        .unwrap();

    // Enqueue proves the sender's database transaction already committed. Pause
    // only after that boundary; no transaction is kept across virtual time.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(3600)).await;
    let still_waiting = tokio::time::timeout(Duration::from_secs(1), &mut caller).await;
    assert!(
        still_waiting.is_err(),
        "an unreserved DPU must keep waiting for its reply"
    );
    tokio::time::resume();

    replies
        .send(ScoutStreamApiBoundMessage {
            register_evidence: None,
            flow_uuid: request.flow_uuid,
            payload: Some(
                scout_stream_api_bound_message::Payload::MlxDeviceConfigSetResponse(
                    pb::MlxDeviceConfigSetResponse {
                        reply: Some(pb::mlx_device_config_set_response::Reply::TotalApplied(0)),
                    },
                ),
            ),
        })
        .await
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), caller)
        .await
        .expect("the retained caller must receive its reply")
        .unwrap()
        .unwrap()
        .into_inner();
    assert_eq!(response.total_applied, 0);
    env.api.scout_stream_registry.unregister(machine_id).await;
}

/// Distinct sender exits must preserve the distinction between an acknowledged
/// result, a possible send, and a reply deadline. Unbound success uses the caller
/// settlement path rather than authenticated ingress.
#[crate::sqlx_test]
async fn hardware_dispatch_sender_outcomes(pool: sqlx::PgPool) {
    use rpc::protos::mlx_device as pb;
    enum Outcome {
        Success,
        SettlementFailure,
        VendorError,
        Uncertain,
        Timeout,
    }
    let env = create_test_env(pool).await;
    for outcome in [
        Outcome::Success,
        Outcome::SettlementFailure,
        Outcome::VendorError,
        Outcome::Uncertain,
        Outcome::Timeout,
    ] {
        let host = create_managed_host(&env).await;
        let host_id = *host.id;
        let machine_id: MachineId = host_id.into();
        let authenticated = matches!(outcome, Outcome::Timeout).then_some(machine_id);
        let (sender, mut requests) = scout_connection(&env.api, machine_id, authenticated)
            .await
            .unwrap();
        let mut sender = Some(sender);
        if matches!(outcome, Outcome::SettlementFailure) {
            // Reject bookkeeping only; the device still returns a known success.
            // Skip validation of earlier settled rows, but check every later write.
            sqlx::query("ALTER TABLE machines ADD CONSTRAINT test_reject_sender_settlement CHECK (hardware_dispatch->>'settled_at' IS NULL) NOT VALID")
                .execute(&env.pool).await.unwrap();
        }
        let api = Arc::clone(&env.api);
        let caller = tokio::spawn(async move { dispatch_config_set(&api, machine_id).await });
        let request = tokio::time::timeout(Duration::from_secs(5), requests.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let flow_uuid = request.flow_uuid;
        let saved = saved_dispatch(&env.pool, host_id).await;
        match outcome {
            Outcome::Success | Outcome::SettlementFailure => sender
                .as_ref()
                .unwrap()
                .send(config_set_reply(flow_uuid.clone()))
                .await
                .unwrap(),
            Outcome::VendorError => sender
                .as_ref()
                .unwrap()
                .send(ScoutStreamApiBoundMessage {
                    register_evidence: None,
                    flow_uuid: flow_uuid.clone(),
                    payload: Some(
                        scout_stream_api_bound_message::Payload::MlxDeviceConfigSetResponse(
                            pb::MlxDeviceConfigSetResponse {
                                reply: Some(pb::mlx_device_config_set_response::Reply::Error(
                                    Default::default(),
                                )),
                            },
                        ),
                    ),
                })
                .await
                .unwrap(),
            Outcome::Uncertain => drop(sender.take()),
            Outcome::Timeout => {
                // Delivery is confirmed and no database phase spans virtual time.
                // An expired caller wait says nothing about the hardware result.
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(1801)).await;
                tokio::task::yield_now().await;
                tokio::time::resume();
            }
        }
        let result = tokio::time::timeout(Duration::from_secs(5), caller)
            .await
            .expect("sender must terminate at its defined boundary")
            .unwrap();
        let retained = saved_dispatch(&env.pool, host_id).await;
        if matches!(outcome, Outcome::Success | Outcome::SettlementFailure) {
            assert_eq!(result.unwrap().into_inner().total_applied, 0);
            assert_eq!(retained.token, saved.token);
            assert_eq!(retained.owner, saved.owner);
            if matches!(outcome, Outcome::SettlementFailure) {
                assert_eq!(retained, saved);
                sqlx::query("ALTER TABLE machines DROP CONSTRAINT test_reject_sender_settlement")
                    .execute(&env.pool)
                    .await
                    .unwrap();
            } else {
                assert!(!retained.is_pending());
            }
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                error.code(),
                if matches!(outcome, Outcome::Timeout) {
                    tonic::Code::DeadlineExceeded
                } else {
                    tonic::Code::Internal
                }
            );
            assert!(error.metadata().get("nico-error-code").is_some());
            if matches!(outcome, Outcome::Timeout) {
                assert!(error.message().contains(&saved.token.to_string()));
                assert!(
                    error
                        .message()
                        .contains("check the owning host's dispatch status")
                );
                assert!(retained.is_pending());
            }
            assert_eq!(retained, saved);
            if matches!(outcome, Outcome::Uncertain) {
                // A new connection does not erase the original pending record.
                let (replacement, stream) =
                    scout_connection(&env.api, machine_id, None).await.unwrap();
                sender = Some(replacement);
                requests = stream;
            }
            let blocked = dispatch_config_set(&env.api, machine_id).await.unwrap_err();
            assert_eq!(blocked.code(), tonic::Code::FailedPrecondition);
            assert!(futures::FutureExt::now_or_never(requests.next()).is_none());
            if matches!(outcome, Outcome::Timeout) {
                // The original authenticated stream can still deliver the exact
                // late result. This is not a synthetic Scout replay after reconnect.
                sender
                    .as_ref()
                    .unwrap()
                    .send(config_set_reply(flow_uuid))
                    .await
                    .unwrap();
                ping_barrier(
                    &env.api,
                    machine_id,
                    sender.as_ref().unwrap(),
                    &mut requests,
                )
                .await;
                let settled = saved_dispatch(&env.pool, host_id).await;
                assert_eq!(settled.token, saved.token);
                assert_eq!(settled.owner, saved.owner);
                assert!(!settled.is_pending());
            }
        }
        env.api.scout_stream_registry.unregister(machine_id).await;
    }
}

/// A rejected register command can settle without card identity, but only when
/// the authenticated Scout states that it never ran the writer.
#[crate::sqlx_test]
async fn mlx_register_write_skipped_requires_authenticated_scout(pool: sqlx::PgPool) {
    use rpc::protos::mlx_device as pb;
    let env = create_test_env(pool).await;
    for authenticated in [false, true] {
        let host = create_managed_host(&env).await;
        let id = *host.id;
        let target = MachineId::from(id);
        let (sender, mut requests) =
            scout_connection(&env.api, target, authenticated.then_some(target))
                .await
                .unwrap();
        let api = env.api.clone();
        let mut caller = tokio::spawn(async move { dispatch_config_set(&api, target).await });
        let request = tokio::select! {
            result = &mut caller => panic!("command finished before reaching Scout: {result:?}"),
            next = tokio::time::timeout(Duration::from_secs(5), requests.next()) => {
                next.expect("Scout command deadline").unwrap().unwrap()
            }
        };
        assert!(request.identify_register_device.is_none());
        let initial = saved_dispatch(&env.pool, id).await;
        sender
            .send(ScoutStreamApiBoundMessage {
                register_evidence: Some(
                    scout_stream_api_bound_message::RegisterEvidence::RegisterWriteSkipped(()),
                ),
                flow_uuid: request.flow_uuid,
                payload: Some(
                    scout_stream_api_bound_message::Payload::MlxDeviceConfigSetResponse(
                        pb::MlxDeviceConfigSetResponse {
                            reply: Some(pb::mlx_device_config_set_response::Reply::Error(
                                pb::MlxDeviceStreamError {
                                    message: "invalid register assignment".into(),
                                    ..Default::default()
                                },
                            )),
                        },
                    ),
                ),
            })
            .await
            .unwrap();
        assert!(caller.await.unwrap().is_err());
        let retained = saved_dispatch(&env.pool, id).await;
        assert_eq!(retained.token, initial.token);
        assert_eq!(retained.is_pending(), !authenticated);
    }
}

/// A Scout without device evidence cannot dirty an approved card. An actual register write
/// must invalidate its approval even on a host that was ready for allocation.
#[crate::sqlx_test]
async fn register_change_invalidates_approval_only_on_dispatch(pool: sqlx::PgPool) {
    use model::machine::nic_firmware::{NicFirmwareBaseline, NicFirmwareBaselineCard};
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let id = *host.id;
    let machine_id = id.into();
    let mut target = model::test_support::nic_firmware::target();
    target.resolution.entry.device_config = Some(target.resolution.entry.image.clone());
    let now = chrono::Utc::now();
    let baseline = NicFirmwareBaseline {
        cards: vec![NicFirmwareBaselineCard {
            selector: target.selector.clone(),
            base_guid: None,
            resolution: target.resolution,
            observed_at: now,
            received_at: now,
        }],
        ..Default::default()
    };
    let mut report = report(Some(machine_id), now.timestamp());
    report.devices[0].base_mac = "02:00:00:00:00:01".into();
    env.api
        .publish_mlx_device_report(machine_request(
            PublishMlxDeviceReportRequest {
                report: Some(report),
            },
            machine_id,
        ))
        .await
        .unwrap();
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::nic_firmware::preparation::store_baseline(&mut txn, id, &baseline)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    // Older Scouts omit target reporting. Refuse before placing a request on their stream.
    let (commands, mut requests) = mpsc::channel(1);
    let (replies, responses) = mpsc::channel(1);
    env.api
        .scout_stream_registry
        .register(machine_id, commands, responses, false)
        .await;
    let rejected = tokio::time::timeout(
        Duration::from_secs(5),
        dispatch_config_set(&env.api, machine_id),
    )
    .await
    .expect("an older Scout must be rejected before waiting for a reply")
    .unwrap_err();
    assert_eq!(rejected.code(), tonic::Code::FailedPrecondition);
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    let row = db::machine::find_one(&env.pool, &id, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status.nic_firmware_baseline, Some(baseline.clone()));
    assert!(!row.status.hardware_dispatch.unwrap().is_pending());
    drop(replies);

    use rpc::forge::scout_stream_scout_bound_message::Payload;
    use rpc::protos::mlx_device as pb;
    let (sender, mut stream) = scout_connection(&env.api, machine_id, Some(machine_id))
        .await
        .unwrap();
    let locator = "/dev/mst/mt4129_pciconf0";
    // The firmware approval only changes after a successful register write.
    // A comparison with no changes leaves every earlier obligation untouched.
    for count in [0, 1] {
        let api = env.api.clone();
        let caller = tokio::spawn(async move {
            api.mlx_admin_config_set(Request::new(pb::MlxAdminConfigSetRequest {
                machine_id: Some(machine_id),
                device_id: locator.into(),
                registry_name: "mlxconfig".into(),
                assignments: (0..count)
                    .map(|_| pb::VariableAssignment {
                        variable_name: "SRIOV_EN".into(),
                        value: "1".into(),
                    })
                    .collect(),
            }))
            .await
        });
        let delivered = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("Scout should receive the saved register command")
            .unwrap()
            .unwrap();
        let required = delivered
            .identify_register_device
            .expect("approved registers require identity");
        assert!(required.require_base_mac && !required.require_base_guid);
        let Some(Payload::MlxDeviceConfigSetRequest(write)) = delivered.payload else {
            panic!("expected the requested register command");
        };
        assert_eq!(write.device_id, locator);
        let pending = db::machine::find_one(&env.pool, &id, Default::default())
            .await
            .unwrap()
            .unwrap();
        let dispatch = pending
            .status
            .hardware_dispatch
            .as_ref()
            .filter(|d| d.is_pending())
            .expect("reserved command");
        assert_eq!(
            pending.status.nic_firmware_baseline.as_ref(),
            Some(&baseline)
        );
        // A clean baseline cannot allow deletion between register dispatch and its reply.
        if count == 0 {
            let rejected = env
                .api
                .admin_force_delete_machine(Request::new(
                    rpc::forge::AdminForceDeleteMachineRequest {
                        host_query: id.to_string(),
                        ..Default::default()
                    },
                ))
                .await
                .unwrap_err();
            assert_eq!(rejected.code(), tonic::Code::FailedPrecondition);
            assert!(rejected.message().contains(&dispatch.token.to_string()));
        }
        let reply = ScoutStreamApiBoundMessage {
            flow_uuid: delivered.flow_uuid,
            register_evidence: Some(
                scout_stream_api_bound_message::RegisterEvidence::RegisterDevice(MlxDeviceInfo {
                    pci_name: locator.into(),
                    base_mac: "02:00:00:00:00:01".into(),
                    ..Default::default()
                }),
            ),
            payload: Some(
                scout_stream_api_bound_message::Payload::MlxDeviceConfigSetResponse(
                    pb::MlxDeviceConfigSetResponse {
                        reply: Some(pb::mlx_device_config_set_response::Reply::TotalApplied(
                            count,
                        )),
                    },
                ),
            ),
        };
        // A positive write without the requested evidence cannot settle the
        // token. Return it to the caller so an operator can identify the work.
        let mut first = reply.clone();
        if count != 0 {
            first.register_evidence = None;
        }
        sender.send(first).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), caller)
            .await
            .expect("Core should answer the register caller")
            .unwrap();
        if count == 0 {
            result.unwrap();
            let row = db::machine::find_one(&env.pool, &id, Default::default())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status.nic_firmware_baseline.as_ref(), Some(&baseline));
            assert!(!row.status.hardware_dispatch.unwrap().is_pending());
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code(), tonic::Code::FailedPrecondition);
            assert!(error.message().contains(&dispatch.token.to_string()));
            let row = db::machine::find_one(&env.pool, &id, Default::default())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status.hardware_dispatch.as_ref(), Some(dispatch));
            assert_eq!(row.status.nic_firmware_baseline.as_ref(), Some(&baseline));
            // A later authenticated reply for the same token carries the card
            // identity and settles without dispatching the command again.
            sender.send(reply).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while saved_dispatch(&env.pool, id).await.is_pending() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("late register evidence should settle the command");
        }
    }
    let row = db::machine::find_one(&env.pool, &id, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert!(!row.status.hardware_dispatch.unwrap().is_pending());
    let changed = row.status.nic_firmware_baseline.unwrap();
    assert_eq!(changed.cards, baseline.cards);
    assert_eq!(changed.restoration_targets, [target.selector]);
    assert!(changed.qualification_required);
    env.api.scout_stream_registry.unregister(machine_id).await;
}

/// Backpressure separates a committed reservation from delivery. Removing the
/// commit-before-send ordering would leave the record invisible at this barrier.
#[crate::sqlx_test]
async fn hardware_dispatch_commits_before_blocked_enqueue(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let host_id = *host.id;
    let machine_id: MachineId = host_id.into();
    let (commands, mut requests) = mpsc::channel(1);
    let (replies, responses) = mpsc::channel(1);
    commands
        .send(Ok(rpc::forge::ScoutStreamScoutBoundMessage::default()))
        .await
        .unwrap();
    env.api
        .scout_stream_registry
        .register(machine_id, commands, responses, true)
        .await;
    let api = Arc::clone(&env.api);
    let caller = tokio::spawn(async move { dispatch_config_set(&api, machine_id).await });
    // Read using independent committed snapshots while the one-slot queue stays full.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let row = db::machine::find_one(&env.pool, &host_id, Default::default())
                .await
                .unwrap()
                .unwrap();
            if row.status.hardware_dispatch.is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reservation must commit before the full queue can drain");
    assert!(!caller.is_finished());
    let error = dispatch_config_set(&env.api, machine_id).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    let saved = saved_dispatch(&env.pool, host_id).await;
    for context in [
        host_id.to_string(),
        saved.token.to_string(),
        format!("{:?}", saved.owner),
        saved.started_at.to_string(),
    ] {
        assert!(
            error.message().contains(&context),
            "missing saved context: {context}"
        );
    }
    requests.recv().await.unwrap().unwrap(); // Release only the occupied queue slot.
    let request = requests.recv().await.unwrap().unwrap();
    replies
        .send(config_set_reply(request.flow_uuid))
        .await
        .unwrap();
    caller.await.unwrap().unwrap();
    assert!(!saved_dispatch(&env.pool, host_id).await.is_pending());
    assert!(
        requests.try_recv().is_err(),
        "rejected competing command must never enqueue"
    );

    // A fresh public request is permitted after the exact earlier settlement.
    let api = Arc::clone(&env.api);
    let retry = tokio::spawn(async move { dispatch_config_set(&api, machine_id).await });
    let replacement = requests.recv().await.unwrap().unwrap();
    assert_ne!(
        uuid::Uuid::try_from(replacement.flow_uuid.clone().unwrap()).unwrap(),
        saved.token
    );
    replies
        .send(config_set_reply(replacement.flow_uuid))
        .await
        .unwrap();
    retry.await.unwrap().unwrap();

    // The reverse exclusion also applies through the public API, independently
    // of whether an earlier dispatch is settled.
    sqlx::query("UPDATE machines SET controller_state = $2 WHERE id = $1")
        .bind(host_id)
        .bind(sqlx::types::Json(
            model::machine::ManagedHostState::NicFirmwareUpdating {
                operation: model::test_support::nic_firmware::operation(),
            },
        ))
        .execute(&env.pool)
        .await
        .unwrap();
    let error = dispatch_config_set(&env.api, machine_id).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(requests.try_recv().is_err());
    env.api.scout_stream_registry.unregister(machine_id).await;
}

/// A blocked settlement must not monopolize Scout's reader. Write failure also
/// retains the exact command and permits a later matching reply to settle it.
#[crate::sqlx_test]
async fn hardware_dispatch_settlement_failure_keeps_stream_usable(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let host_id = *host.id;
    let machine_id: MachineId = host_id.into();
    let (sender, mut requests) = scout_connection(&env.api, machine_id, Some(machine_id))
        .await
        .unwrap();
    let api = Arc::clone(&env.api);
    let caller = tokio::spawn(async move { dispatch_config_set(&api, machine_id).await });
    let request = requests.next().await.unwrap().unwrap();
    // Normal authenticated routing must return the device result and leave a
    // settled record before testing the independent late-caller failure path.
    sender
        .send(config_set_reply(request.flow_uuid))
        .await
        .unwrap();
    assert_eq!(caller.await.unwrap().unwrap().into_inner().total_applied, 0);
    assert!(!saved_dispatch(&env.pool, host_id).await.is_pending());
    let api = Arc::clone(&env.api);
    let caller = tokio::spawn(async move { dispatch_config_set(&api, machine_id).await });
    let request = requests.next().await.unwrap().unwrap();
    let saved = saved_dispatch(&env.pool, host_id).await;
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());

    // Observe the real PostgreSQL wait before expiring the database attempt;
    // virtual time advances only after acquisition and the statement are active.
    let mut lock = env.pool.txn_begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(lock.as_mut())
        .await
        .unwrap();
    sqlx::query("SELECT id FROM machines WHERE id = $1 FOR NO KEY UPDATE")
        .bind(host_id)
        .execute(lock.as_mut())
        .await
        .unwrap();
    sender
        .send(config_set_reply(request.flow_uuid.clone()))
        .await
        .unwrap();
    crate::tests::wait_for_blocked_query(
        &env.pool,
        blocker,
        "UPDATE machines SET hardware_dispatch",
    )
    .await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::task::yield_now().await;
    tokio::time::resume();
    ping_barrier(&env.api, machine_id, &sender, &mut requests).await;
    assert_eq!(saved_dispatch(&env.pool, host_id).await, saved);
    lock.rollback().await.unwrap();

    // A targeted constraint rejects only settlement, leaving read-only routing
    // available and making a later recovery independent of the timeout case.
    sqlx::query("ALTER TABLE machines ADD CONSTRAINT test_reject_dispatch_settlement CHECK (hardware_dispatch->>'settled_at' IS NULL)").execute(&env.pool).await.unwrap();
    sender
        .send(config_set_reply(request.flow_uuid.clone()))
        .await
        .unwrap();
    ping_barrier(&env.api, machine_id, &sender, &mut requests).await;
    assert_eq!(saved_dispatch(&env.pool, host_id).await, saved);
    sqlx::query("ALTER TABLE machines DROP CONSTRAINT test_reject_dispatch_settlement")
        .execute(&env.pool)
        .await
        .unwrap();
    sender
        .send(config_set_reply(request.flow_uuid))
        .await
        .unwrap();
    ping_barrier(&env.api, machine_id, &sender, &mut requests).await;
    assert!(!saved_dispatch(&env.pool, host_id).await.is_pending());
}
