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

use carbide_test_harness::prelude::*;
use carbide_uuid::machine::MachineId;
use rpc::forge::{
    DpaInterfaceCreationRequest, DpaInterfaceType, DpaInterfacesByIdsRequest,
    MachineCapabilityDeviceType, MachinesByIdsRequest,
};
use rpc::forge_agent_control_response::{self as fac, Action};

async fn init(pool: PgPool) -> (TestHarness, TestManagedHost) {
    let env = TestHarness::builder(pool)
        .with_sitewide_bmc_credentials()
        .build()
        .await;
    let domain = env.test_domain().await;
    let network_controller = env.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    network_controller.create_admin_segment(&domain).await;
    let site_explorer = env.default_test_site_explorer();
    let (managed_host, _) = env
        .managed_host_builder(&site_explorer, underlay_segment)
        .build()
        .await;
    (env, managed_host)
}

#[sqlx_test]
async fn dpa_api_test_cases(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    // Create a managed host
    // Create an DPA interface with MAC addr "00:11:22:33:44:55" in that managed host
    // Call API routine get_all_dpa_interface_ids and make sure it returns the one and only interface
    // Call API routine find_dpa_interfaces_by_ids and make sure it reurns the one and only interface

    let (env, managed_host) = init(pool).await;

    let cr_request = tonic::Request::new(DpaInterfaceCreationRequest {
        mac_addr: "00:11:22:33:44:55".to_string(),
        machine_id: Some(managed_host.host.id),
        device_type: "BlueField3".to_string(),
        pci_name: "0000:cc:00.0".to_string(),
        device_description: Some("NVIDIA BlueField-3 B3140L E-Series FHHL SuperNIC; 400GbE / NDR IB (default mode); Single-port QSFP112
; PCIe Gen5.0 x16; 8 Arm cores; 16GB on-board DDR; integrated BMC; Crypto Enabled".to_string()),
        interface_type: DpaInterfaceType::Svpc.into(),
    });

    let cr_resp = env
        .api()
        .create_dpa_interface(cr_request)
        .await
        .unwrap()
        .into_inner();

    let intf_id = cr_resp.id.unwrap();

    let get_ids_req = tonic::Request::new(());

    let get_all_resp = env
        .api()
        .get_all_dpa_interface_ids(get_ids_req)
        .await
        .unwrap()
        .into_inner();

    assert!(get_all_resp.ids.len() == 1);
    assert!(get_all_resp.ids[0] == intf_id);

    let find_by_id_req = tonic::Request::new(DpaInterfacesByIdsRequest {
        ids: vec![intf_id],
        include_history: false,
    });

    let find_by_id_resp = env
        .api()
        .find_dpa_interfaces_by_ids(find_by_id_req)
        .await
        .unwrap()
        .into_inner();

    assert!(find_by_id_resp.interfaces.len() == 1);

    let find_resp = &find_by_id_resp.interfaces[0];

    assert!(find_resp.id.unwrap() == intf_id);
    assert!(find_resp.mac_addr == cr_resp.mac_addr);

    Ok(())
}

#[sqlx_test]
async fn find_machines_includes_spectrum_x_capabilities(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool)
        .with_sitewide_bmc_credentials()
        .build()
        .await;
    let domain = env.test_domain().await;
    let network_controller = env.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    network_controller.create_admin_segment(&domain).await;
    let site_explorer = env.default_test_site_explorer();
    let (machine_with_devices, _) = env
        .managed_host_builder(&site_explorer, underlay_segment)
        .build()
        .await;
    let (machine_without_devices, _) = env
        .managed_host_builder(&site_explorer, underlay_segment)
        .build()
        .await;
    let machine_with_devices_host_id = machine_with_devices.host.id;
    let machine_with_devices_id: MachineId = machine_with_devices_host_id.into();
    let machine_without_devices_id: MachineId = machine_without_devices.host.id.into();
    let dpu_machine_id: MachineId = machine_with_devices.first_dpu().id.into();

    let cases = [
        (
            "00:11:22:33:44:55",
            "0000:cc:00.1",
            Some("ConnectX-7"),
            DpaInterfaceType::Astra,
        ),
        (
            "00:11:22:33:44:56",
            "0000:cc:00.0",
            Some("ConnectX-7"),
            DpaInterfaceType::Svpc,
        ),
        (
            "00:11:22:33:44:57",
            "0000:dd:00.0",
            Some("BlueField-3"),
            DpaInterfaceType::Astra,
        ),
        (
            "00:11:22:33:44:58",
            "0000:ee:00.0",
            None,
            DpaInterfaceType::Astra,
        ),
        (
            "00:11:22:33:44:5a",
            "0000:ee:00.1",
            Some(""),
            DpaInterfaceType::Astra,
        ),
        (
            "00:11:22:33:44:59",
            "0000:ff:00.0",
            Some("ConnectX-8"),
            DpaInterfaceType::Astra,
        ),
    ];
    for (mac_addr, pci_name, device_description, interface_type) in cases {
        env.api()
            .create_dpa_interface(tonic::Request::new(DpaInterfaceCreationRequest {
                mac_addr: mac_addr.to_string(),
                machine_id: Some(machine_with_devices_host_id),
                device_type: "test-device".to_string(),
                pci_name: pci_name.to_string(),
                device_description: device_description.map(str::to_string),
                interface_type: interface_type.into(),
            }))
            .await?;
    }

    let response = env
        .api()
        .find_machines_by_ids(tonic::Request::new(MachinesByIdsRequest {
            machine_ids: vec![
                machine_without_devices_id,
                machine_with_devices_id,
                dpu_machine_id,
            ],
            include_history: false,
        }))
        .await?
        .into_inner();

    assert_eq!(response.machines.len(), 3);
    let get_spectrum_x_capabilities = |machine: &rpc::forge::Machine| {
        machine
            .status
            .as_ref()
            .and_then(|status| status.capabilities.as_ref())
            .into_iter()
            .flat_map(|capabilities| &capabilities.network)
            .filter(|capability| {
                capability.device_type == Some(MachineCapabilityDeviceType::SpectrumX as i32)
            })
            .map(|capability| (capability.name.clone(), capability.count))
            .collect::<Vec<_>>()
    };

    let dpu_machine = response
        .machines
        .iter()
        .find(|machine| machine.id == Some(dpu_machine_id))
        .expect("DPU machine");
    assert!(get_spectrum_x_capabilities(dpu_machine).is_empty());

    let machine_without_devices = response
        .machines
        .iter()
        .find(|machine| machine.id == Some(machine_without_devices_id))
        .expect("machine without devices");
    assert!(get_spectrum_x_capabilities(machine_without_devices).is_empty());

    let machine_with_devices = response
        .machines
        .iter()
        .find(|machine| machine.id == Some(machine_with_devices_id))
        .expect("machine with devices");
    assert_eq!(
        get_spectrum_x_capabilities(machine_with_devices),
        vec![
            ("BlueField-3".to_string(), 1),
            ("ConnectX-7".to_string(), 2),
            ("ConnectX-8".to_string(), 1),
        ]
    );

    Ok(())
}

/// Scout polls reuse the persisted firmware attempt identity even without a
/// selected profile; leaving and re-entering ApplyFirmware starts a new one.
#[sqlx_test]
async fn dpa_scout_request_returns_typed_mlx_action(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, managed_host) = init(pool).await;

    let cr_resp = env
        .api()
        .create_dpa_interface(tonic::Request::new(DpaInterfaceCreationRequest {
            mac_addr: "00:11:22:33:44:55".to_string(),
            machine_id: Some(managed_host.host.id),
            device_type: "BlueField3".to_string(),
            pci_name: "0000:cc:00.0".to_string(),
            device_description: Some("NVIDIA BlueField-3 B3140L E-Series FHHL SuperNIC; 400GbE / NDR IB (default mode); Single-port QSFP112".to_string()),
            interface_type: DpaInterfaceType::Svpc.into(),
        }))
        .await
        .unwrap()
        .into_inner();

    let dpa_id = cr_resp.id.unwrap();
    let dpa = db::dpa_interface::find_by_ids(&env.api().database_connection, &[dpa_id], false)
        .await?
        .pop()
        .expect("created dpa interface");
    let mut txn = env.db_txn().await;
    let applied = db::dpa_interface::try_update_controller_state(
        &mut txn,
        dpa.id,
        dpa.controller_state.version,
        dpa.controller_state.version.increment(),
        &model::dpa_interface::DpaInterfaceControllerState::ApplyFirmware,
    )
    .await?;
    assert_eq!(applied, db::ConditionalWrite::Applied(()));
    txn.commit().await.unwrap();

    let dpa = db::dpa_interface::find_by_ids(&env.api().database_connection, &[dpa_id], false)
        .await?
        .pop()
        .expect("persisted ApplyFirmware entry");
    let first_operation_id = format!("dpa-firmware:{dpa_id}:{}", dpa.controller_state.version);

    // Neither a new poll nor the absence of a target may allocate another ID.
    for _ in 0..2 {
        let action = env
            .api()
            .process_scout_req_for_test(managed_host.host.id)
            .await?;
        let Action::MlxAction(mlx_action) = action else {
            panic!("expected typed mlx action");
        };
        assert_eq!(
            mlx_action.device_actions,
            vec![fac::MlxDeviceAction {
                pci_name: "0000:cc:00.0".to_string(),
                command: Some(fac::mlx_device_action::Command::ApplyFirmwareOperation(
                    fac::MlxDeviceApplyFirmwareOperation {
                        profile: None,
                        operation_id: first_operation_id.clone(),
                    }
                )),
            }]
        );
    }

    // Persist a later visit to ApplyFirmware for the same card. Its target is
    // still absent, so only the state entry distinguishes the new operation.
    let mut state_version = dpa.controller_state.version;
    for state in [
        model::dpa_interface::DpaInterfaceControllerState::ApplyProfile,
        model::dpa_interface::DpaInterfaceControllerState::ApplyFirmware,
    ] {
        let next_version = state_version.increment();
        let mut txn = env.db_txn().await;
        assert_eq!(
            db::dpa_interface::try_update_controller_state(
                &mut txn,
                dpa_id,
                state_version,
                next_version,
                &state,
            )
            .await?,
            db::ConditionalWrite::Applied(())
        );
        txn.commit().await?;
        state_version = next_version;
    }
    let dpa = db::dpa_interface::find_by_ids(&env.api().database_connection, &[dpa_id], false)
        .await?
        .pop()
        .expect("persisted second ApplyFirmware entry");
    let next_operation_id = format!("dpa-firmware:{dpa_id}:{}", dpa.controller_state.version);
    assert_ne!(first_operation_id, next_operation_id);
    let action = env
        .api()
        .process_scout_req_for_test(managed_host.host.id)
        .await?;
    let Action::MlxAction(mlx_action) = action else {
        panic!("expected typed mlx action");
    };
    assert_eq!(
        mlx_action.device_actions,
        vec![fac::MlxDeviceAction {
            pci_name: "0000:cc:00.0".to_string(),
            command: Some(fac::mlx_device_action::Command::ApplyFirmwareOperation(
                fac::MlxDeviceApplyFirmwareOperation {
                    profile: None,
                    operation_id: next_operation_id,
                }
            )),
        }]
    );

    Ok(())
}
