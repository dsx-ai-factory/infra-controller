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
use carbide_uuid::machine::MachineInterfaceId;
use db::TransactionVending as _;
use model::address_selection_strategy::AddressSelectionStrategy;
use model::allocation_type::AllocationType;
use model::expected_machine::{
    BmcIpAllocationType, ExpectedInterface, ExpectedInterfaceIpAllocation,
};
use prost_types::FieldMask;
use rpc::forge::forge_server::Forge;
use rpc::{common, forge};
use serde_json::{Value, json};
use sqlx::PgPool;
use tonic::Request;
use uuid::Uuid;

use crate::tests::common::api_fixtures::{TestEnv, create_test_env};
use crate::tests::common::postgres::wait_for_blocked_query;

fn mask(paths: &[&str]) -> Option<FieldMask> {
    Some(FieldMask {
        paths: paths.iter().map(|path| (*path).to_string()).collect(),
    })
}

fn rpc_id(id: Uuid) -> Option<common::Uuid> {
    Some(common::Uuid {
        value: id.to_string(),
    })
}

fn machine(id: Uuid, suffix: u8) -> forge::ExpectedMachine {
    let bmc_mac_address = format!("02:00:00:00:59:{suffix:02x}");
    forge::ExpectedMachine {
        id: rpc_id(id),
        bmc_mac_address: bmc_mac_address.clone(),
        bmc_username: format!("bmc-user-{suffix}"),
        bmc_password: format!("bmc-password-{suffix}"),
        chassis_serial_number: format!("PATCH-{suffix}"),
        fallback_dpu_serial_numbers: vec![format!("DPU-{suffix}")],
        metadata: Some(forge::Metadata {
            name: "before".to_string(),
            description: "keep description".to_string(),
            labels: vec![forge::Label {
                key: "keep".to_string(),
                value: Some("label".to_string()),
            }],
        }),
        is_dpf_enabled: Some(true),
        default_pause_ingestion_and_poweron: Some(true),
        bmc_retain_credentials: Some(true),
        dpu_mode: Some(forge::DpuMode::NicMode as i32),
        host_lifecycle_profile: Some(forge::HostLifecycleProfile {
            disable_lockdown: Some(true),
            retain_hbn_config_on_boot: None,
        }),
        host_nics: vec![
            forge::ExpectedInterface {
                mac_address: Some(bmc_mac_address),
                role: Some(forge::ExpectedInterfaceRole::HostBmc as i32),
                ip_allocation: Some(forge::ExpectedInterfaceIpAllocation::Retained as i32),
                ..Default::default()
            },
            forge::ExpectedInterface {
                mac_address: Some(format!("02:00:00:01:59:{suffix:02x}")),
                role: Some(forge::ExpectedInterfaceRole::DpuOs as i32),
                ip_allocation: Some(forge::ExpectedInterfaceIpAllocation::Dynamic as i32),
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

async fn machine_row(pool: &PgPool, id: Uuid) -> Value {
    sqlx::query_scalar("SELECT to_jsonb(expected_machines) FROM expected_machines WHERE id=$1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn switch_row(pool: &PgPool, id: Uuid) -> Value {
    sqlx::query_scalar(
        "SELECT to_jsonb(expected_switches) FROM expected_switches WHERE expected_switch_id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The NVOS port MACs persisted for a switch, primary first. Reads the
/// `expected_switch_nvos_interfaces` table rather than the (legacy) base-row
/// column, which the data layer no longer writes.
async fn nvos_interface_macs(pool: &PgPool, id: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT i.mac_address::text
         FROM expected_switch_nvos_interfaces i
         JOIN expected_switches s ON s.bmc_mac_address = i.bmc_mac_address
         WHERE s.expected_switch_id = $1
         ORDER BY i.is_primary DESC, i.mac_address",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn nvos_interfaces(pool: &PgPool, id: Uuid) -> Vec<(String, bool)> {
    sqlx::query_as(
        "SELECT i.mac_address::text, i.is_primary
         FROM expected_switch_nvos_interfaces i
         JOIN expected_switches s ON s.bmc_mac_address = i.bmc_mac_address
         WHERE s.expected_switch_id = $1
         ORDER BY i.mac_address",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn power_shelf_row(pool: &PgPool, id: Uuid) -> Value {
    sqlx::query_scalar(
        "SELECT to_jsonb(expected_power_shelves) FROM expected_power_shelves WHERE expected_power_shelf_id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn static_interface(pool: &PgPool, mac: &str, address: &str) -> MachineInterfaceId {
    let mut txn = pool.txn_begin().await.unwrap();
    let address = address.parse().unwrap();
    let segment = db::network_segment::for_static_address(&mut txn, address)
        .await
        .unwrap();
    let interface = db::machine_interface::create_with_type(
        &mut txn,
        &[segment],
        &mac.parse().unwrap(),
        false,
        AddressSelectionStrategy::StaticAddress(address),
        model::machine_interface::InterfaceType::Bmc,
        None,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    interface.id
}

async fn addressless_interface(env: &TestEnv, mac: &str, address: &str) -> MachineInterfaceId {
    let id = static_interface(&env.pool, mac, address).await;
    let response = env
        .api
        .remove_static_address(Request::new(forge::RemoveStaticAddressRequest {
            interface_id: Some(id),
            ip_address: address.to_string(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.status(), forge::RemoveStaticAddressStatus::Removed);
    id
}

#[crate::sqlx_test]
async fn patch_expected_machine_persists_serial_up_to_32_characters(pool: PgPool) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    env.api
        .add_expected_machine(Request::new(machine(id, 1)))
        .await
        .unwrap();
    let mut expected = machine_row(&env.pool, id).await;
    let serial = "A".repeat(32);
    let patch = |chassis_serial_number| forge::PatchExpectedMachineRequest {
        expected_machine: Some(forge::ExpectedMachine {
            id: rpc_id(id),
            chassis_serial_number,
            ..Default::default()
        }),
        update_mask: mask(&["chassis_serial_number"]),
    };

    env.api
        .patch_expected_machine(Request::new(patch(serial.clone())))
        .await
        .unwrap();
    expected["serial_number"] = json!(serial);
    assert_eq!(machine_row(&env.pool, id).await, expected);

    let error = env
        .api
        .patch_expected_machine(Request::new(patch("A".repeat(33))))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
    assert!(
        error.message().contains(
            "chassis serial must contain 4-32 ASCII letters, digits, hyphens, or underscores"
        ),
        "{error}"
    );
    assert_eq!(machine_row(&env.pool, id).await, expected);
}

#[crate::sqlx_test]
async fn patch_expected_machine_preserves_unselected_fields(pool: PgPool) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    env.api
        .add_expected_machine(Request::new(machine(id, 1)))
        .await
        .unwrap();
    let mut expected = machine_row(&env.pool, id).await;

    env.api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                metadata: Some(forge::Metadata {
                    name: "after".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            update_mask: mask(&["metadata.name"]),
        }))
        .await
        .unwrap();
    expected["metadata_name"] = json!("after");
    assert_eq!(machine_row(&env.pool, id).await, expected);

    env.api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                bmc_username: "corrected-user".to_string(),
                bmc_password: "unselected-password".to_string(),
                ..Default::default()
            }),
            update_mask: mask(&["bmc_username"]),
        }))
        .await
        .unwrap();
    expected["bmc_username"] = json!("corrected-user");
    assert_eq!(machine_row(&env.pool, id).await, expected);

    env.api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                is_dpf_enabled: Some(false),
                default_pause_ingestion_and_poweron: Some(false),
                bmc_retain_credentials: Some(false),
                dpu_mode: Some(forge::DpuMode::NoDpu as i32),
                host_lifecycle_profile: Some(forge::HostLifecycleProfile {
                    disable_lockdown: Some(false),
                    retain_hbn_config_on_boot: None,
                }),
                ..Default::default()
            }),
            update_mask: mask(&[
                "fallback_dpu_serial_numbers",
                "metadata.labels",
                "is_dpf_enabled",
                "default_pause_ingestion_and_poweron",
                "bmc_retain_credentials",
                "dpu_mode",
                "host_lifecycle_profile.disable_lockdown",
            ]),
        }))
        .await
        .unwrap();
    expected["fallback_dpu_serial_numbers"] = json!([]);
    expected["metadata_labels"] = json!({});
    expected["dpf_enabled"] = json!(false);
    expected["default_pause_ingestion_and_poweron"] = json!(false);
    expected["bmc_retain_credentials"] = json!(false);
    expected["dpu_mode"] = json!("no_dpu");
    // The profile is one JSONB column, so an unselected sibling is still
    // serialized; it stays null rather than being dropped from the object.
    expected["host_lifecycle_profile"] =
        json!({"disable_lockdown": false, "retain_hbn_config_on_boot": null});
    assert_eq!(machine_row(&env.pool, id).await, expected);

    // Selecting one nested profile path must not disturb the other, which is
    // the failure mode a shared JSONB column invites.
    env.api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                host_lifecycle_profile: Some(forge::HostLifecycleProfile {
                    disable_lockdown: None,
                    retain_hbn_config_on_boot: Some(false),
                }),
                ..Default::default()
            }),
            update_mask: mask(&["host_lifecycle_profile.retain_hbn_config_on_boot"]),
        }))
        .await
        .unwrap();
    expected["host_lifecycle_profile"] =
        json!({"disable_lockdown": false, "retain_hbn_config_on_boot": false});
    assert_eq!(machine_row(&env.pool, id).await, expected);

    env.api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                dpu_mode: Some(forge::DpuMode::Unspecified as i32),
                ..Default::default()
            }),
            update_mask: mask(&["dpu_mode"]),
        }))
        .await
        .unwrap();
    expected["dpu_mode"] = json!("dpu_mode");
    assert_eq!(machine_row(&env.pool, id).await, expected);

    env.api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                bmc_password: "unselected".to_string(),
                ..Default::default()
            }),
            update_mask: mask(&[]),
        }))
        .await
        .unwrap();
    assert_eq!(machine_row(&env.pool, id).await, expected);
}

/// Read back a machine's persisted DPU loopback reservations through the RPC,
/// exercising the same hydration path operators observe.
async fn reservations_of(env: &TestEnv, id: Uuid) -> Vec<forge::ExpectedInterface> {
    env.api
        .get_expected_machine(Request::new(forge::ExpectedMachineRequest {
            bmc_mac_address: String::new(),
            id: rpc_id(id),
        }))
        .await
        .unwrap()
        .into_inner()
        .host_nics
        .into_iter()
        .filter(|i| i.role == Some(forge::ExpectedInterfaceRole::DpuLoopback as i32))
        .collect()
}

/// PATCH validates changed loopback addresses before committing. Omitting
/// `host_nics` preserves reservations. Selecting an empty list also preserves
/// them unless `replace_dpu_loopbacks` is true.
#[crate::sqlx_test]
async fn patch_expected_machine_dpu_loopback_reservations(pool: PgPool) {
    use std::net::IpAddr;

    let env = create_test_env(pool.clone()).await;

    // Seed the loopback pool with one free requestable value and one auto-assign
    // value the operator must not be able to reserve explicitly.
    let loopback_pool = env.api.common_pools.ethernet.pool_loopback_ip.as_ref();
    let free: IpAddr = "192.0.2.10".parse().unwrap();
    let auto_assign: IpAddr = "192.0.2.20".parse().unwrap();
    let mut txn = pool.txn_begin().await.unwrap();
    db::resource_pool::populate(loopback_pool, &mut txn, vec![free], false)
        .await
        .unwrap();
    db::resource_pool::populate(loopback_pool, &mut txn, vec![auto_assign], true)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let id = Uuid::new_v4();
    env.api
        .add_expected_machine(Request::new(machine(id, 0x60)))
        .await
        .unwrap();

    let reservation = |v4: &str| forge::ExpectedInterface {
        mac_address: Some("02:00:00:00:00:01".into()),
        role: Some(forge::ExpectedInterfaceRole::DpuLoopback as i32),
        ip_allocation: Some(forge::ExpectedInterfaceIpAllocation::Fixed as i32),
        fixed_ip: Some(v4.to_string()),
        ..Default::default()
    };
    let patch = |reservations, replace_dpu_loopbacks| {
        Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                host_nics: reservations,
                replace_dpu_loopbacks,
                ..Default::default()
            }),
            update_mask: mask(&["host_nics"]),
        })
    };

    // A reserved address outside the pool is rejected on the native path.
    let error = env
        .api
        .patch_expected_machine(patch(vec![reservation("198.51.100.1")], true))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);

    // An auto-assignable value cannot be explicitly reserved.
    let error = env
        .api
        .patch_expected_machine(patch(vec![reservation("192.0.2.20")], true))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);

    // A free, requestable value is accepted and stored.
    let declared = vec![reservation("192.0.2.10")];
    env.api
        .patch_expected_machine(patch(declared.clone(), true))
        .await
        .unwrap();
    assert_eq!(reservations_of(&env, id).await, declared);

    // A patch that does not select the field leaves the reservation untouched.
    env.api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                metadata: Some(forge::Metadata {
                    name: "after".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            update_mask: mask(&["metadata.name"]),
        }))
        .await
        .unwrap();
    assert_eq!(reservations_of(&env, id).await, declared);

    for (replace, expected) in [(false, declared), (true, vec![])] {
        env.api
            .patch_expected_machine(patch(vec![], replace))
            .await
            .unwrap();
        assert_eq!(
            reservations_of(&env, id).await,
            expected,
            "replace: {replace}"
        );
    }
}

/// An operator can clear and restore a DPU's loopback declaration before
/// its first DHCP request, but cannot transfer the live address to another DPU.
#[crate::sqlx_test]
async fn patch_expected_machine_dpu_loopback_reservation_restore_owned(pool: PgPool) {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use carbide_site_explorer::dpu_loopback::PreparedDpuLoopback;
    use mac_address::MacAddress;
    use model::machine::{CURRENT_STATE_MODEL_VERSION, ManagedHostState};
    use model::resource_pool::{OwnerType, ResourcePoolEntryState};
    use model::test_support::machine_snapshot::dpu_machine_id;
    use tokio_util::sync::CancellationToken;

    let env = create_test_env(pool.clone()).await;

    let loopback_pool = env.api.common_pools.ethernet.pool_loopback_ip.as_ref();
    let v6_pool = env.api.common_pools.ethernet.pool_loopback_ip_v6.as_ref();
    let reserved = Ipv4Addr::new(192, 0, 2, 30);
    let reserved_v6: Ipv6Addr = "2001:db8::30".parse().unwrap();
    let intended_mac = "02:00:00:00:00:01".parse().unwrap();
    let other_mac = "02:00:00:00:00:02".parse().unwrap();
    let other_predicted_mac = "02:00:00:00:00:03".parse().unwrap();
    let dpu_id = dpu_machine_id(0);
    let other_dpu_id = dpu_machine_id(1);
    let mut txn = pool.txn_begin().await.unwrap();
    db::resource_pool::populate(loopback_pool, &mut txn, vec![IpAddr::V4(reserved)], false)
        .await
        .unwrap();
    db::resource_pool::populate(v6_pool, &mut txn, vec![reserved_v6], false)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let id = Uuid::new_v4();
    env.api
        .add_expected_machine(Request::new(machine(id, 0x62)))
        .await
        .unwrap();

    let reservation = |mac: MacAddress, ip: IpAddr| forge::ExpectedInterface {
        mac_address: Some(mac.to_string()),
        role: Some(forge::ExpectedInterfaceRole::DpuLoopback as i32),
        ip_allocation: Some(forge::ExpectedInterfaceIpAllocation::Fixed as i32),
        fixed_ip: Some(ip.to_string()),
        ..Default::default()
    };
    let intended = vec![
        reservation(intended_mac, reserved.into()),
        reservation(intended_mac, reserved_v6.into()),
    ];
    let patch = |reservations: Vec<forge::ExpectedInterface>| {
        Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                host_nics: reservations,
                replace_dpu_loopbacks: true,
                ..Default::default()
            }),
            update_mask: mask(&["host_nics"]),
        })
    };

    // The reservation is admissible while the address is free.
    env.api
        .patch_expected_machine(patch(intended.clone()))
        .await
        .unwrap();

    // Only the other DPU has requested DHCP.
    let other_interface_id = env
        .api
        .discover_dhcp(
            crate::tests::common::rpc_builder::DhcpDiscovery::builder(
                other_mac,
                crate::tests::common::api_fixtures::FIXTURE_DHCP_RELAY_ADDRESS,
            )
            .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner()
        .machine_interface_id
        .unwrap();

    // Site Explorer prepares both loopbacks before the creation transaction.
    let loopback = PreparedDpuLoopback::prepare_with_ipv6(
        &pool,
        &env.api.resource_pool_registry,
        &env.api.common_pools,
        dpu_id.into(),
        Some(reserved),
        Some(reserved_v6),
        &CancellationToken::new(),
        env.api.instrumentation.clone(),
    )
    .await
    .unwrap();
    // Hold the reservation lock until both loopbacks and the OS/admin MAC
    // prediction commit. This DPU has not requested DHCP.
    let mut txn = pool.txn_begin().await.unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *txn)
        .await
        .unwrap();
    db::expected_dpu_loopback_reservation::find_by_dpu_oob_net0_mac_for_update(
        &mut txn,
        intended_mac,
    )
    .await
    .unwrap()
    .unwrap();
    for id in [dpu_id, other_dpu_id] {
        db::machine::create(
            &mut txn,
            None,
            &id,
            ManagedHostState::Ready,
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await
        .unwrap();
    }
    db::machine_interface::ensure_dpu_oob_interface_ownership(&mut txn, &dpu_id, intended_mac)
        .await
        .unwrap();
    db::machine_interface::ensure_dpu_oob_interface_ownership(
        &mut txn,
        &other_dpu_id,
        other_predicted_mac,
    )
    .await
    .unwrap();
    loopback.attach(&mut txn).await.unwrap();

    // A stale prediction for the pool owner must not authorize a transfer
    // to a MAC whose real interface is assigned to another DPU.
    db::machine_interface::associate_interface_with_machine(
        &other_interface_id,
        model::machine_interface_address::MachineInterfaceAssociation::Machine(other_dpu_id.into()),
        &mut txn,
    )
    .await
    .unwrap();
    db::predicted_machine_interface::create(
        model::predicted_machine_interface::NewPredictedMachineInterface {
            mac_address: other_mac,
            machine_id: &dpu_id,
            expected_network_segment_type: model::network_segment::NetworkSegmentType::Underlay,
            boot_interface_id: None,
            primary_interface: true,
        },
        &mut txn,
    )
    .await
    .unwrap();
    // An edit racing creation must wait, then reject transferring the newly
    // owned address to another MAC. It must not validate against stale Free state.
    let transfer = env
        .api
        .patch_expected_machine(patch(vec![reservation(other_mac, reserved.into())]));
    tokio::pin!(transfer);
    tokio::select! {
        result = &mut transfer => panic!("reservation transfer did not wait: {result:?}"),
        _ = wait_for_blocked_query(&pool, blocker_pid, "SELECT 1 FROM expected_dpu_loopback_reservations") => {}
    }
    txn.commit().await.unwrap();
    let err = transfer.await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    assert!(err.message().contains(&other_mac.to_string()), "{err}");

    // No real interface conflicts here: the prediction itself names a different DPU.
    let err = env
        .api
        .patch_expected_machine(patch(vec![reservation(
            other_predicted_mac,
            reserved_v6.into(),
        )]))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    assert!(
        err.message().contains(&other_predicted_mac.to_string()),
        "{err}"
    );
    assert_eq!(reservations_of(&env, id).await, intended);
    assert_eq!(
        db::predicted_machine_interface::find_by_mac_address(&pool, intended_mac)
            .await
            .unwrap()
            .expect("DPU OS/admin MAC prediction")
            .machine_id,
        *dpu_id
    );
    let assert_live_loopback = async || {
        let config = db::machine::get_network_config(&pool, &dpu_id)
            .await
            .unwrap()
            .value;
        assert_eq!(config.loopback_ip, Some(IpAddr::V4(reserved)));
        assert_eq!(config.loopback_ip_v6, Some(reserved_v6));
        let owner = ResourcePoolEntryState::Allocated {
            owner: dpu_id.to_string(),
            owner_type: OwnerType::Machine.to_string(),
        };
        assert_eq!(
            db::resource_pool::find_value_in_pool(loopback_pool, &pool, &IpAddr::V4(reserved))
                .await
                .unwrap()
                .unwrap()
                .state,
            owner
        );
        assert_eq!(
            db::resource_pool::find_value_in_pool(v6_pool, &pool, &reserved_v6)
                .await
                .unwrap()
                .unwrap()
                .state,
            owner
        );
        assert!(
            db::machine_interface::find_by_mac_address(&pool, intended_mac)
                .await
                .unwrap()
                .is_empty()
        );
        for ip in [IpAddr::V4(reserved), IpAddr::V6(reserved_v6)] {
            assert!(
                db::machine_interface_address::find_by_address(&pool, ip)
                    .await
                    .unwrap()
                    .is_none(),
                "loopback {ip} should not be on a physical interface"
            );
        }
    };

    env.api.patch_expected_machine(patch(vec![])).await.unwrap();
    assert_eq!(reservations_of(&env, id).await, Vec::new());
    assert_live_loopback().await;

    env.api
        .patch_expected_machine(patch(intended.clone()))
        .await
        .unwrap();
    assert_eq!(reservations_of(&env, id).await, intended);
    assert_live_loopback().await;
}

/// The designation rule is enforced on the patch path, not only on insert, and
/// a rejected patch leaves the stored row untouched. The fixture declares no
/// `dpu_bmc`, so the declaration requirement rejects the patch before the
/// allocation rule runs.
#[crate::sqlx_test]
async fn patch_rejects_retain_hbn_config_on_boot_designation_without_a_declared_dpu_bmc(
    pool: PgPool,
) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    env.api
        .add_expected_machine(Request::new(machine(id, 1)))
        .await
        .unwrap();
    let before = machine_row(&env.pool, id).await;

    let error = env
        .api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                host_lifecycle_profile: Some(forge::HostLifecycleProfile {
                    disable_lockdown: None,
                    retain_hbn_config_on_boot: Some(true),
                }),
                ..Default::default()
            }),
            update_mask: mask(&["host_lifecycle_profile.retain_hbn_config_on_boot"]),
        }))
        .await
        .expect_err("an undeclared DPU BMC must reject the designation");

    assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
    assert!(
        error.message().contains("must declare a dpu_bmc interface"),
        "the declaration requirement must be the reason: {error}"
    );
    assert_eq!(
        machine_row(&env.pool, id).await,
        before,
        "a rejected patch must not change the stored row"
    );
}

/// With both DPU roles declared, a Dynamic DPU OS prevents the HBN designation.
/// Selecting Preserved for all management interfaces allows the same designation.
#[crate::sqlx_test]
async fn patch_retain_hbn_config_on_boot_rejects_dynamic_and_accepts_preserved_dpus(pool: PgPool) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    let mut declared = machine(id, 2);
    declared.host_nics.push(forge::ExpectedInterface {
        mac_address: Some("02:00:00:02:59:02".to_string()),
        role: Some(forge::ExpectedInterfaceRole::DpuBmc as i32),
        ip_allocation: Some(forge::ExpectedInterfaceIpAllocation::Retained as i32),
        ..Default::default()
    });
    let mut management_interfaces = declared.host_nics.clone();
    env.api
        .add_expected_machine(Request::new(declared))
        .await
        .unwrap();
    let before = machine_row(&env.pool, id).await;

    let error = env
        .api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                host_lifecycle_profile: Some(forge::HostLifecycleProfile {
                    disable_lockdown: None,
                    retain_hbn_config_on_boot: Some(true),
                }),
                ..Default::default()
            }),
            update_mask: mask(&["host_lifecycle_profile.retain_hbn_config_on_boot"]),
        }))
        .await
        .expect_err("a dynamic DPU OS interface must reject the designation");

    assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
    let message = error.message();
    assert!(
        message.contains("dpu_os") && message.contains("not dynamic"),
        "the allocation rule must be the reason: {error}"
    );
    assert_eq!(
        machine_row(&env.pool, id).await,
        before,
        "a rejected patch must not change the stored row"
    );

    for interface in &mut management_interfaces {
        interface.ip_allocation = Some(forge::ExpectedInterfaceIpAllocation::Preserved as i32);
    }
    env.api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                host_nics: management_interfaces,
                host_lifecycle_profile: Some(forge::HostLifecycleProfile {
                    retain_hbn_config_on_boot: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            update_mask: mask(&[
                "host_nics",
                "host_lifecycle_profile.retain_hbn_config_on_boot",
            ]),
        }))
        .await
        .unwrap();
    let stored = db::expected_machine::find_by_id(&env.pool, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.data.host_lifecycle_profile.retain_hbn_config_on_boot,
        Some(true)
    );
    assert_eq!(
        stored.data.bmc_ip_allocation,
        BmcIpAllocationType::Preserved
    );
    for role in [
        model::expected_machine::ExpectedInterfaceRole::DpuOs,
        model::expected_machine::ExpectedInterfaceRole::DpuBmc,
    ] {
        assert_eq!(
            stored
                .data
                .interfaces
                .iter()
                .find(|interface| interface.role == role)
                .unwrap()
                .ip_allocation,
            Some(ExpectedInterfaceIpAllocation::Preserved),
            "{role}"
        );
    }
}

#[crate::sqlx_test]
async fn patch_expected_machine_sets_preserves_and_clears_server_name(pool: PgPool) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    env.api
        .add_expected_machine(Request::new(machine(id, 1)))
        .await
        .unwrap();
    let mut expected = machine_row(&env.pool, id).await;
    // The fixture does not supply a server name, so it starts absent.
    assert_eq!(expected["server_name"], json!(null));

    // Selecting server_name applies the supplied value.
    env.api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                server_name: Some("lldp-name".to_string()),
                ..Default::default()
            }),
            update_mask: mask(&["server_name"]),
        }))
        .await
        .unwrap();
    expected["server_name"] = json!("lldp-name");
    assert_eq!(machine_row(&env.pool, id).await, expected);

    // An unrelated patch that omits server_name from the mask preserves it.
    env.api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                metadata: Some(forge::Metadata {
                    name: "renamed".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            update_mask: mask(&["metadata.name"]),
        }))
        .await
        .unwrap();
    expected["metadata_name"] = json!("renamed");
    assert_eq!(machine_row(&env.pool, id).await, expected);

    // Selecting server_name with an absent value clears it.
    env.api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                server_name: None,
                ..Default::default()
            }),
            update_mask: mask(&["server_name"]),
        }))
        .await
        .unwrap();
    expected["server_name"] = json!(null);
    assert_eq!(machine_row(&env.pool, id).await, expected);
}

/// A native sparse PATCH cannot silently replace a scalar-only Preserved
/// BMC policy with inferred Fixed. The unselected stored policy still applies.
#[crate::sqlx_test]
async fn address_only_patch_keeps_scalar_preserved_host_bmc_policy(pool: PgPool) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    let mut fixture = machine(id, 71);
    fixture.host_nics.clear();
    fixture.bmc_ip_allocation = Some(forge::BmcIpAllocationType::Preserved as i32);
    env.api
        .add_expected_machine(Request::new(fixture))
        .await
        .unwrap();
    let before = machine_row(&env.pool, id).await;
    assert_eq!(before["host_nics"], json!([]));
    assert_eq!(
        before["bmc_ip_allocation"],
        json!(BmcIpAllocationType::Preserved)
    );

    let error = env
        .api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                bmc_ip_address: Some("192.0.2.240".to_string()),
                ..Default::default()
            }),
            update_mask: mask(&["bmc_ip_address"]),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(machine_row(&env.pool, id).await, before);
}

#[crate::sqlx_test]
async fn patch_expected_machine_sets_and_clears_nested_host_bmc_address(pool: PgPool) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    let mut fixture = machine(id, 7);
    fixture.interfaces_mut()[0].ip_allocation =
        Some(forge::ExpectedInterfaceIpAllocation::Dynamic as i32);
    env.api
        .add_expected_machine(Request::new(fixture))
        .await
        .unwrap();
    let original = machine_row(&env.pool, id).await;
    assert_eq!(
        original["bmc_ip_allocation"],
        json!(BmcIpAllocationType::Dynamic)
    );

    let error = env
        .api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                bmc_ip_address: Some("192.0.2.240".to_string()),
                metadata: Some(forge::Metadata {
                    name: "must not change".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            update_mask: mask(&["bmc_ip_address", "metadata.name"]),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(machine_row(&env.pool, id).await, original);

    struct Case {
        name: &'static str,
        address: &'static str,
        allocation: Option<i32>,
        expected_address: Option<&'static str>,
        expected_allocation: BmcIpAllocationType,
        expected_nested_allocation: Option<ExpectedInterfaceIpAllocation>,
    }
    for case in [
        Case {
            name: "clearing an address preserves unselected Dynamic allocation",
            address: "",
            allocation: None,
            expected_address: None,
            expected_allocation: BmcIpAllocationType::Dynamic,
            expected_nested_allocation: Some(ExpectedInterfaceIpAllocation::Dynamic),
        },
        Case {
            name: "setting an address succeeds with selected compatible allocation",
            address: "192.0.2.240",
            allocation: Some(forge::BmcIpAllocationType::Auto as i32),
            expected_address: Some("192.0.2.240"),
            expected_allocation: BmcIpAllocationType::Auto,
            expected_nested_allocation: None,
        },
        Case {
            name: "clearing an address preserves unselected Auto allocation",
            address: "",
            allocation: None,
            expected_address: None,
            expected_allocation: BmcIpAllocationType::Auto,
            expected_nested_allocation: None,
        },
    ] {
        let mut paths = vec!["bmc_ip_address"];
        if case.allocation.is_some() {
            paths.push("bmc_ip_allocation");
        }
        env.api
            .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
                expected_machine: Some(forge::ExpectedMachine {
                    id: rpc_id(id),
                    bmc_ip_address: Some(case.address.to_string()),
                    bmc_ip_allocation: case.allocation,
                    ..Default::default()
                }),
                update_mask: mask(&paths),
            }))
            .await
            .unwrap_or_else(|error| panic!("case {}: {error}", case.name));

        let mut expected = original.clone();
        let mut interfaces: Vec<ExpectedInterface> =
            serde_json::from_value(original["host_nics"].clone()).unwrap();
        interfaces[0].fixed_ip = case
            .expected_address
            .map(|address| address.parse().unwrap());
        interfaces[0].ip_allocation = case.expected_nested_allocation;
        expected["bmc_ip_address"] = json!(case.expected_address);
        expected["bmc_ip_allocation"] = json!(case.expected_allocation);
        expected["host_nics"] = json!(interfaces);
        assert_eq!(
            machine_row(&env.pool, id).await,
            expected,
            "case: {}",
            case.name
        );
    }
}

#[crate::sqlx_test]
async fn patch_expected_machine_replaces_interfaces_and_applies_selected_bmc_fields(pool: PgPool) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    let fixture = machine(id, 9);
    let bmc_mac = fixture.bmc_mac_address.clone();
    let dpu_mac = fixture.interfaces()[1].mac_address.clone();
    env.api
        .add_expected_machine(Request::new(fixture))
        .await
        .unwrap();
    let original = machine_row(&env.pool, id).await;
    let interfaces: Vec<ExpectedInterface> =
        serde_json::from_value(original["host_nics"].clone()).unwrap();
    let mut reordered = vec![interfaces[1].clone(), interfaces[0].clone()];
    reordered[0].nic_type = Some("updated".to_string());
    let mut dynamic_bmc = interfaces[0].clone();
    dynamic_bmc.ip_allocation = Some(ExpectedInterfaceIpAllocation::Dynamic);
    let mut inferred_bmc = interfaces[0].clone();
    inferred_bmc.ip_allocation = None;
    let external = "203.0.113.245";
    let mut fixed_bmc = inferred_bmc.clone();
    fixed_bmc.fixed_ip = Some(external.parse().unwrap());
    // Exercise the redundant top-level form on a different BMC so its
    // preallocation cannot satisfy the later nested-only PATCH.
    let compat_id = Uuid::new_v4();
    let compat_machine = machine(compat_id, 10);
    let compat_mac = compat_machine.bmc_mac_address.parse().unwrap();
    env.api
        .add_expected_machine(Request::new(compat_machine))
        .await
        .unwrap();
    let original_compat = machine_row(&env.pool, compat_id).await;
    let mut matching_fixed = forge::ExpectedMachine {
        id: rpc_id(compat_id),
        host_nics: vec![
            ExpectedInterface {
                mac_address: Some(compat_mac),
                ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
                ..fixed_bmc.clone()
            }
            .into(),
        ],
        ..Default::default()
    };
    let error = env
        .api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(matching_fixed.clone()),
            update_mask: mask(&["host_nics"]),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert!(
        error
            .message()
            .contains("not within a configured network segment"),
        "{error}"
    );
    assert_eq!(machine_row(&env.pool, compat_id).await, original_compat);
    assert!(
        db::machine_interface::find_by_ip(&env.pool, external.parse().unwrap())
            .await
            .unwrap()
            .is_none()
    );

    // REST selects the compatibility fields when the same address is also
    // supplied at the top level. Auto must win over the nested Fixed.
    matching_fixed.bmc_ip_address = Some(external.into());
    matching_fixed.bmc_ip_allocation = Some(forge::BmcIpAllocationType::Auto as i32);
    env.api
        .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(matching_fixed),
            update_mask: mask(&["bmc_ip_address", "bmc_ip_allocation", "host_nics"]),
        }))
        .await
        .unwrap();
    let compat_row = machine_row(&env.pool, compat_id).await;
    assert_eq!(
        compat_row["bmc_ip_allocation"],
        json!(BmcIpAllocationType::Auto)
    );
    let assigned = db::machine_interface::find_by_ip(&env.pool, external.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(assigned.mac_address, compat_mac);
    let fallback_segment = db::network_segment::static_assignments(&env.pool)
        .await
        .unwrap()
        .id;
    assert_eq!(assigned.segment_id, fallback_segment);
    let nested_address = "203.0.113.246";
    fixed_bmc.fixed_ip = Some(nested_address.parse().unwrap());
    assert!(
        db::machine_interface::find_by_ip(&env.pool, nested_address.parse().unwrap())
            .await
            .unwrap()
            .is_none()
    );

    struct Case {
        name: &'static str,
        patch: forge::ExpectedMachine,
        paths: &'static [&'static str],
        interfaces: Vec<ExpectedInterface>,
        allocation: BmcIpAllocationType,
    }

    for case in [
        Case {
            name: "reordered interfaces retain omitted role and allocation by MAC",
            patch: forge::ExpectedMachine {
                host_nics: vec![
                    forge::ExpectedInterface {
                        mac_address: dpu_mac,
                        nic_type: Some("updated".to_string()),
                        ..Default::default()
                    },
                    forge::ExpectedInterface {
                        mac_address: Some(bmc_mac.clone()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            paths: &["host_nics"],
            interfaces: reordered,
            allocation: BmcIpAllocationType::Retained,
        },
        Case {
            name: "replacement changes nested allocation and ignores unselected top-level value",
            patch: forge::ExpectedMachine {
                host_nics: vec![forge::ExpectedInterface {
                    mac_address: Some(bmc_mac.clone()),
                    role: Some(forge::ExpectedInterfaceRole::HostBmc as i32),
                    ip_allocation: Some(forge::ExpectedInterfaceIpAllocation::Dynamic as i32),
                    ..Default::default()
                }],
                bmc_ip_allocation: Some(forge::BmcIpAllocationType::Retained as i32),
                ..Default::default()
            },
            paths: &["host_nics"],
            interfaces: vec![dynamic_bmc.clone()],
            allocation: BmcIpAllocationType::Dynamic,
        },
        Case {
            name: "selected top-level allocation overrides the list even when unchanged",
            patch: forge::ExpectedMachine {
                host_nics: vec![forge::ExpectedInterface {
                    mac_address: Some(bmc_mac.clone()),
                    role: Some(forge::ExpectedInterfaceRole::HostBmc as i32),
                    ip_allocation: Some(forge::ExpectedInterfaceIpAllocation::Retained as i32),
                    ..Default::default()
                }],
                bmc_ip_allocation: Some(forge::BmcIpAllocationType::Dynamic as i32),
                ..Default::default()
            },
            paths: &["host_nics", "bmc_ip_allocation"],
            interfaces: vec![dynamic_bmc.clone()],
            allocation: BmcIpAllocationType::Dynamic,
        },
        Case {
            name: "explicit allocation reset ignores an unselected interface list",
            patch: forge::ExpectedMachine {
                host_nics: vec![forge::ExpectedInterface {
                    mac_address: Some("invalid unselected MAC".to_string()),
                    ..Default::default()
                }],
                bmc_ip_allocation: Some(forge::BmcIpAllocationType::Unspecified as i32),
                ..Default::default()
            },
            paths: &["bmc_ip_allocation"],
            interfaces: vec![inferred_bmc.clone()],
            allocation: BmcIpAllocationType::Auto,
        },
        Case {
            name: "nested address ignores an unselected top-level address",
            patch: forge::ExpectedMachine {
                host_nics: vec![forge::ExpectedInterface {
                    mac_address: Some(bmc_mac.clone()),
                    role: Some(forge::ExpectedInterfaceRole::HostBmc as i32),
                    fixed_ip: Some(nested_address.into()),
                    ..Default::default()
                }],
                bmc_ip_address: Some("invalid unselected address".to_string()),
                ..Default::default()
            },
            paths: &["host_nics"],
            interfaces: vec![fixed_bmc],
            allocation: BmcIpAllocationType::Auto,
        },
        Case {
            name: "selected dynamic allocation clears the persisted fixed address",
            patch: forge::ExpectedMachine {
                bmc_ip_allocation: Some(forge::BmcIpAllocationType::Dynamic as i32),
                ..Default::default()
            },
            paths: &["bmc_ip_allocation"],
            interfaces: vec![dynamic_bmc],
            allocation: BmcIpAllocationType::Dynamic,
        },
        Case {
            name: "selected empty top-level address clears a new nested address",
            patch: forge::ExpectedMachine {
                host_nics: vec![forge::ExpectedInterface {
                    mac_address: Some(bmc_mac),
                    role: Some(forge::ExpectedInterfaceRole::HostBmc as i32),
                    fixed_ip: Some("192.0.2.245".to_string()),
                    ..Default::default()
                }],
                bmc_ip_address: Some(String::new()),
                ..Default::default()
            },
            paths: &["host_nics", "bmc_ip_address"],
            interfaces: vec![inferred_bmc],
            allocation: BmcIpAllocationType::Auto,
        },
        Case {
            name: "selected empty interface list removes every declaration",
            patch: forge::ExpectedMachine::default(),
            paths: &["host_nics"],
            interfaces: vec![],
            allocation: BmcIpAllocationType::Auto,
        },
    ] {
        env.api
            .patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
                expected_machine: Some(forge::ExpectedMachine {
                    id: rpc_id(id),
                    ..case.patch
                }),
                update_mask: mask(case.paths),
            }))
            .await
            .unwrap_or_else(|error| panic!("case {}: {error}", case.name));

        let mut expected = original.clone();
        expected["bmc_ip_address"] = json!(
            case.interfaces
                .iter()
                .find(|interface| interface.role.is_host_bmc())
                .and_then(|interface| interface.fixed_ip)
        );
        expected["host_nics"] = json!(case.interfaces);
        expected["bmc_ip_allocation"] = json!(case.allocation);
        assert_eq!(
            machine_row(&env.pool, id).await,
            expected,
            "case: {}",
            case.name
        );
        if let Some((address, mac)) = case
            .interfaces
            .iter()
            .find_map(|interface| Some((interface.fixed_ip?, interface.mac_address?)))
        {
            let active = db::machine_interface::find_by_ip(&env.pool, address)
                .await
                .unwrap()
                .expect("the compatibility address was preallocated");
            assert_eq!(active.mac_address, mac);
            assert_eq!(active.segment_id, fallback_segment);
        }
    }
}

#[crate::sqlx_test]
async fn patch_expected_power_shelf_preserves_unselected_fields(pool: PgPool) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    env.api
        .add_expected_power_shelf(Request::new(forge::ExpectedPowerShelf {
            expected_power_shelf_id: rpc_id(id),
            bmc_mac_address: "02:00:00:00:59:02".to_string(),
            bmc_username: "shelf-user".to_string(),
            bmc_password: "shelf-password".to_string(),
            shelf_serial_number: "SHELF-002".to_string(),
            bmc_retain_credentials: Some(true),
            metadata: Some(forge::Metadata {
                description: "keep description".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
    let mut expected = power_shelf_row(&env.pool, id).await;
    env.api
        .patch_expected_power_shelf(Request::new(forge::PatchExpectedPowerShelfRequest {
            expected_power_shelf: Some(forge::ExpectedPowerShelf {
                expected_power_shelf_id: rpc_id(id),
                metadata: Some(forge::Metadata {
                    name: "after".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            update_mask: mask(&["metadata.name"]),
        }))
        .await
        .unwrap();
    expected["metadata_name"] = json!("after");
    assert_eq!(power_shelf_row(&env.pool, id).await, expected);

    env.api
        .patch_expected_power_shelf(Request::new(forge::PatchExpectedPowerShelfRequest {
            expected_power_shelf: Some(forge::ExpectedPowerShelf {
                expected_power_shelf_id: rpc_id(id),
                bmc_retain_credentials: Some(false),
                ..Default::default()
            }),
            update_mask: mask(&["bmc_retain_credentials"]),
        }))
        .await
        .unwrap();
    expected["bmc_retain_credentials"] = json!(false);
    assert_eq!(power_shelf_row(&env.pool, id).await, expected);

    for (path, patch, updated) in [
        (
            "bmc_username",
            forge::ExpectedPowerShelf {
                bmc_username: "corrected-user".to_string(),
                ..Default::default()
            },
            "corrected-user",
        ),
        (
            "bmc_password",
            forge::ExpectedPowerShelf {
                bmc_username: "unselected-user".to_string(),
                bmc_password: "corrected-password".to_string(),
                ..Default::default()
            },
            "corrected-password",
        ),
    ] {
        env.api
            .patch_expected_power_shelf(Request::new(forge::PatchExpectedPowerShelfRequest {
                expected_power_shelf: Some(forge::ExpectedPowerShelf {
                    expected_power_shelf_id: rpc_id(id),
                    ..patch
                }),
                update_mask: mask(&[path]),
            }))
            .await
            .unwrap();
        expected[path] = json!(updated);
        assert_eq!(
            power_shelf_row(&env.pool, id).await,
            expected,
            "selected field: {path}"
        );
    }
}

#[crate::sqlx_test]
async fn patch_expected_switch_preserves_unselected_fields(pool: PgPool) {
    struct Case {
        paths: Vec<&'static str>,
        patch: forge::ExpectedSwitch,
        changed_columns: Vec<(&'static str, Value)>,
    }

    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    env.api
        .add_expected_switch(Request::new(forge::ExpectedSwitch {
            expected_switch_id: rpc_id(id),
            bmc_mac_address: "02:00:00:00:59:03".to_string(),
            bmc_username: "bmc-user".to_string(),
            bmc_password: "bmc-password".to_string(),
            nvos_username: Some("nvos-user".to_string()),
            nvos_password: Some("nvos-password".to_string()),
            nvos_interfaces: vec![forge::ExpectedNvosInterface {
                mac_address: "02:00:00:01:59:03".to_string(),
                is_primary: true,
            }],
            switch_serial_number: "SWITCH-003".to_string(),
            bmc_retain_credentials: Some(true),
            ..Default::default()
        }))
        .await
        .unwrap();
    let mut expected = switch_row(&env.pool, id).await;
    for Case {
        paths,
        patch,
        changed_columns,
    } in [
        Case {
            paths: vec!["metadata.name"],
            patch: forge::ExpectedSwitch {
                metadata: Some(forge::Metadata {
                    name: "after".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            changed_columns: vec![("metadata_name", json!("after"))],
        },
        Case {
            paths: vec!["bmc_username", "bmc_password"],
            patch: forge::ExpectedSwitch {
                bmc_username: "new-bmc-user".to_string(),
                bmc_password: "new-bmc-password".to_string(),
                ..Default::default()
            },
            changed_columns: vec![
                ("bmc_username", json!("new-bmc-user")),
                ("bmc_password", json!("new-bmc-password")),
            ],
        },
        Case {
            paths: vec!["nvos_username", "nvos_password"],
            patch: forge::ExpectedSwitch {
                nvos_username: Some("new-nvos-user".to_string()),
                nvos_password: Some("new-nvos-password".to_string()),
                ..Default::default()
            },
            changed_columns: vec![
                ("nvos_username", json!("new-nvos-user")),
                ("nvos_password", json!("new-nvos-password")),
            ],
        },
        Case {
            paths: vec!["bmc_username"],
            patch: forge::ExpectedSwitch {
                bmc_username: "fixed-bmc-user".to_string(),
                ..Default::default()
            },
            changed_columns: vec![("bmc_username", json!("fixed-bmc-user"))],
        },
        Case {
            paths: vec!["bmc_password"],
            patch: forge::ExpectedSwitch {
                bmc_password: "fixed-bmc-pass".to_string(),
                ..Default::default()
            },
            changed_columns: vec![("bmc_password", json!("fixed-bmc-pass"))],
        },
        Case {
            paths: vec!["nvos_username"],
            patch: forge::ExpectedSwitch {
                nvos_username: Some("fixed-nvos-user".to_string()),
                nvos_password: Some("unselected-password".to_string()),
                ..Default::default()
            },
            changed_columns: vec![("nvos_username", json!("fixed-nvos-user"))],
        },
        Case {
            paths: vec!["nvos_password"],
            patch: forge::ExpectedSwitch {
                nvos_password: Some("corrected-nvos-password".to_string()),
                ..Default::default()
            },
            changed_columns: vec![("nvos_password", json!("corrected-nvos-password"))],
        },
        Case {
            paths: vec!["bmc_retain_credentials"],
            patch: forge::ExpectedSwitch {
                bmc_retain_credentials: Some(false),
                ..Default::default()
            },
            changed_columns: vec![("bmc_retain_credentials", json!(false))],
        },
    ] {
        env.api
            .patch_expected_switch(Request::new(forge::PatchExpectedSwitchRequest {
                expected_switch: Some(forge::ExpectedSwitch {
                    expected_switch_id: rpc_id(id),
                    ..patch
                }),
                update_mask: mask(&paths),
            }))
            .await
            .unwrap();
        for (column, value) in changed_columns {
            expected[column] = value;
        }
        assert_eq!(
            switch_row(&env.pool, id).await,
            expected,
            "selected fields: {paths:?}"
        );
    }
}

#[crate::sqlx_test]
async fn patch_expected_switch_allows_unrelated_updates_on_a_zero_port_row(pool: PgPool) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    // Seed a legacy record directly: new API creates require NVOS ports.
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::expected_switch::create(
        &mut txn,
        model::expected_switch::ExpectedSwitch {
            expected_switch_id: Some(id),
            bmc_mac_address: "02:00:00:00:59:30".parse().unwrap(),
            bmc_username: "bmc-user".to_string(),
            bmc_password: "before".to_string(),
            serial_number: "SWITCH-030".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.api
        .patch_expected_switch(Request::new(forge::PatchExpectedSwitchRequest {
            expected_switch: Some(forge::ExpectedSwitch {
                expected_switch_id: rpc_id(id),
                bmc_password: "after".to_string(),
                ..Default::default()
            }),
            update_mask: mask(&["bmc_password"]),
        }))
        .await
        .unwrap();

    assert_eq!(switch_row(&env.pool, id).await["bmc_password"], "after");
    assert!(nvos_interfaces(&env.pool, id).await.is_empty());
}

#[crate::sqlx_test]
async fn patch_expected_switch_moves_primary_to_a_nonfirst_port(pool: PgPool) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    let first = "02:00:00:01:59:31";
    let second = "02:00:00:01:59:32";
    env.api
        .add_expected_switch(Request::new(forge::ExpectedSwitch {
            expected_switch_id: rpc_id(id),
            bmc_mac_address: "02:00:00:00:59:31".to_string(),
            bmc_username: "bmc-user".to_string(),
            bmc_password: "password".to_string(),
            switch_serial_number: "SWITCH-031".to_string(),
            nvos_interfaces: vec![
                forge::ExpectedNvosInterface {
                    mac_address: first.to_string(),
                    is_primary: true,
                },
                forge::ExpectedNvosInterface {
                    mac_address: second.to_string(),
                    is_primary: false,
                },
            ],
            ..Default::default()
        }))
        .await
        .unwrap();

    env.api
        .patch_expected_switch(Request::new(forge::PatchExpectedSwitchRequest {
            expected_switch: Some(forge::ExpectedSwitch {
                expected_switch_id: rpc_id(id),
                nvos_interfaces: vec![
                    forge::ExpectedNvosInterface {
                        mac_address: first.to_string(),
                        is_primary: false,
                    },
                    forge::ExpectedNvosInterface {
                        mac_address: second.to_string(),
                        is_primary: true,
                    },
                ],
                ..Default::default()
            }),
            update_mask: mask(&["nvos_interfaces"]),
        }))
        .await
        .unwrap();

    assert_eq!(
        nvos_interfaces(&env.pool, id).await,
        vec![(first.to_string(), false), (second.to_string(), true)]
    );
}

#[crate::sqlx_test]
async fn patch_expected_switch_requires_complete_initial_nvos_credentials(pool: PgPool) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    env.api
        .add_expected_switch(Request::new(forge::ExpectedSwitch {
            expected_switch_id: rpc_id(id),
            bmc_mac_address: "02:00:00:00:59:04".to_string(),
            bmc_username: "bmc-user".to_string(),
            bmc_password: "bmc-password".to_string(),
            switch_serial_number: "SWITCH-004".to_string(),
            nvos_interfaces: vec![forge::ExpectedNvosInterface {
                mac_address: "02:00:00:01:59:04".to_string(),
                is_primary: true,
            }],
            ..Default::default()
        }))
        .await
        .unwrap();
    let mut expected = switch_row(&env.pool, id).await;
    let patch = forge::ExpectedSwitch {
        expected_switch_id: rpc_id(id),
        bmc_password: "new-bmc-password".to_string(),
        nvos_username: Some("new-nvos-user".to_string()),
        ..Default::default()
    };

    let error = env
        .api
        .patch_expected_switch(Request::new(forge::PatchExpectedSwitchRequest {
            expected_switch: Some(patch.clone()),
            update_mask: mask(&["bmc_password", "nvos_username"]),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
    assert!(
        error
            .message()
            .contains("nvos_username and nvos_password must be set together"),
        "{error}"
    );
    assert_eq!(switch_row(&env.pool, id).await, expected);

    env.api
        .patch_expected_switch(Request::new(forge::PatchExpectedSwitchRequest {
            expected_switch: Some(forge::ExpectedSwitch {
                nvos_password: Some("new-nvos-password".to_string()),
                ..patch
            }),
            update_mask: mask(&["bmc_password", "nvos_username", "nvos_password"]),
        }))
        .await
        .unwrap();
    expected["bmc_password"] = json!("new-bmc-password");
    expected["nvos_username"] = json!("new-nvos-user");
    expected["nvos_password"] = json!("new-nvos-password");
    assert_eq!(switch_row(&env.pool, id).await, expected);
}

#[crate::sqlx_test]
async fn patch_expected_switch_rejects_dropping_to_zero_nvos_ports(pool: PgPool) {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    env.api
        .add_expected_switch(Request::new(forge::ExpectedSwitch {
            expected_switch_id: rpc_id(id),
            bmc_mac_address: "02:00:00:00:59:08".to_string(),
            bmc_username: "bmc-user".to_string(),
            bmc_password: "bmc-password".to_string(),
            nvos_interfaces: vec![forge::ExpectedNvosInterface {
                mac_address: "02:00:00:01:59:08".to_string(),
                is_primary: true,
            }],
            nvos_ip_address: Some("192.0.2.241".to_string()),
            switch_serial_number: "SWITCH-008".to_string(),
            ..Default::default()
        }))
        .await
        .unwrap();
    let original = switch_row(&env.pool, id).await;

    // A switch must keep at least one NVOS port, so clearing the port set is
    // rejected -- even though doing so would also orphan the stored nvos_ip.
    let error = env
        .api
        .patch_expected_switch(Request::new(forge::PatchExpectedSwitchRequest {
            expected_switch: Some(forge::ExpectedSwitch {
                expected_switch_id: rpc_id(id),
                ..Default::default()
            }),
            update_mask: mask(&["nvos_interfaces"]),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
    assert!(
        error.message().contains("at least one NVOS ethernet port"),
        "{error}"
    );
    assert_eq!(switch_row(&env.pool, id).await, original);

    // Clearing the port set together with nvos_ip is still rejected: the switch
    // would be left with zero ports, which create/update/PATCH never allow.
    let error = env
        .api
        .patch_expected_switch(Request::new(forge::PatchExpectedSwitchRequest {
            expected_switch: Some(forge::ExpectedSwitch {
                expected_switch_id: rpc_id(id),
                ..Default::default()
            }),
            update_mask: mask(&["nvos_ip_address", "nvos_interfaces"]),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
    assert!(
        error.message().contains("at least one NVOS ethernet port"),
        "{error}"
    );
    assert_eq!(switch_row(&env.pool, id).await, original);
    // The original port survives the rejected clears.
    assert_eq!(
        nvos_interface_macs(&env.pool, id).await,
        vec!["02:00:00:01:59:08".to_string()]
    );
}

#[crate::sqlx_test]
async fn patch_expected_switch_validates_nvos_ip_against_retained_macs(pool: PgPool) {
    struct Case {
        name: &'static str,
        suffix: u8,
        nvos_macs: Vec<&'static str>,
        expected_code: tonic::Code,
    }

    let env = create_test_env(pool).await;
    for Case {
        name,
        suffix,
        nvos_macs,
        expected_code,
    } in [
        Case {
            name: "one retained MAC accepts the new address",
            suffix: 10,
            nvos_macs: vec!["02:00:00:01:59:10"],
            expected_code: tonic::Code::Ok,
        },
        Case {
            name: "multiple retained MACs reject the address and every other field",
            suffix: 11,
            nvos_macs: vec!["02:00:00:01:59:11", "02:00:00:01:59:12"],
            expected_code: tonic::Code::InvalidArgument,
        },
    ] {
        let id = Uuid::new_v4();
        env.api
            .add_expected_switch(Request::new(forge::ExpectedSwitch {
                expected_switch_id: rpc_id(id),
                bmc_mac_address: format!("02:00:00:00:59:{suffix:02x}"),
                bmc_username: "bmc-user".to_string(),
                bmc_password: "bmc-password".to_string(),
                nvos_interfaces: nvos_macs
                    .into_iter()
                    .enumerate()
                    .map(|(index, mac)| forge::ExpectedNvosInterface {
                        mac_address: mac.to_string(),
                        is_primary: index == 0,
                    })
                    .collect(),
                switch_serial_number: format!("SWITCH-{suffix:03}"),
                ..Default::default()
            }))
            .await
            .unwrap();
        let mut expected = switch_row(&env.pool, id).await;
        let result = env
            .api
            .patch_expected_switch(Request::new(forge::PatchExpectedSwitchRequest {
                expected_switch: Some(forge::ExpectedSwitch {
                    expected_switch_id: rpc_id(id),
                    nvos_ip_address: Some("192.0.2.246".to_string()),
                    metadata: Some(forge::Metadata {
                        name: "updated with address".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                update_mask: mask(&["nvos_ip_address", "metadata.name"]),
            }))
            .await;
        match result {
            Ok(_) => {
                assert_eq!(expected_code, tonic::Code::Ok, "case: {name}");
                expected["nvos_ip_address"] = json!("192.0.2.246");
                expected["metadata_name"] = json!("updated with address");
            }
            Err(error) => assert_eq!(error.code(), expected_code, "case {name}: {error}"),
        }
        assert_eq!(switch_row(&env.pool, id).await, expected, "case: {name}");
    }
}

#[crate::sqlx_test]
async fn patch_expected_machines_preserves_distinct_credentials_and_rolls_back(pool: PgPool) {
    let env = create_test_env(pool).await;
    let ids = [Uuid::from_u128(1), Uuid::from_u128(2)];
    for (index, id) in ids.into_iter().enumerate() {
        env.api
            .add_expected_machine(Request::new(machine(id, index as u8 + 4)))
            .await
            .unwrap();
    }
    let mut expected = [
        machine_row(&env.pool, ids[0]).await,
        machine_row(&env.pool, ids[1]).await,
    ];
    let patch_name = |id, name: &str| forge::PatchExpectedMachineRequest {
        expected_machine: Some(forge::ExpectedMachine {
            id: rpc_id(id),
            metadata: Some(forge::Metadata {
                name: name.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        update_mask: mask(&["metadata.name"]),
    };
    env.api
        .patch_expected_machines(Request::new(forge::PatchExpectedMachinesRequest {
            patches: ids
                .into_iter()
                .rev()
                .map(|id| forge::PatchExpectedMachineRequest {
                    expected_machine: Some(forge::ExpectedMachine {
                        id: rpc_id(id),
                        bmc_password: "batch-password".to_string(),
                        ..Default::default()
                    }),
                    update_mask: mask(&["bmc_password"]),
                })
                .collect(),
        }))
        .await
        .unwrap();
    for (id, expected) in ids.into_iter().zip(&mut expected) {
        expected["bmc_password"] = json!("batch-password");
        assert_eq!(machine_row(&env.pool, id).await, *expected);
    }

    // The first write succeeds inside the transaction; a missing later row
    // must roll it back before any caller can observe the new credentials.
    let error = env
        .api
        .patch_expected_machines(Request::new(forge::PatchExpectedMachinesRequest {
            patches: vec![
                forge::PatchExpectedMachineRequest {
                    expected_machine: Some(forge::ExpectedMachine {
                        id: rpc_id(ids[0]),
                        bmc_username: "rollback-user".to_string(),
                        bmc_password: "rollback-password".to_string(),
                        ..Default::default()
                    }),
                    update_mask: mask(&["bmc_username", "bmc_password"]),
                },
                patch_name(Uuid::from_u128(3), "missing"),
            ],
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::NotFound, "{error}");
    for (id, expected) in ids.into_iter().zip(&expected) {
        assert_eq!(machine_row(&env.pool, id).await, *expected);
    }

    for (case, patches) in [
        (
            "empty selected credential",
            vec![
                patch_name(ids[0], "must not change"),
                forge::PatchExpectedMachineRequest {
                    expected_machine: Some(forge::ExpectedMachine {
                        id: rpc_id(ids[1]),
                        ..Default::default()
                    }),
                    update_mask: mask(&["bmc_username"]),
                },
            ],
        ),
        ("empty batch", vec![]),
        (
            "duplicate machine IDs",
            vec![
                patch_name(ids[0], "first duplicate"),
                patch_name(ids[0], "second duplicate"),
            ],
        ),
    ] {
        let error = env
            .api
            .patch_expected_machines(Request::new(forge::PatchExpectedMachinesRequest {
                patches,
            }))
            .await
            .unwrap_err();
        assert_eq!(
            error.code(),
            tonic::Code::InvalidArgument,
            "case {case}: {error}"
        );
        for (id, expected) in ids.into_iter().zip(&expected) {
            assert_eq!(machine_row(&env.pool, id).await, *expected, "case: {case}");
        }
    }
}

#[crate::sqlx_test]
async fn patch_expected_machine_merges_after_a_concurrent_writer_commits(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    env.api
        .add_expected_machine(Request::new(machine(id, 6)))
        .await?;
    let mut expected = machine_row(&env.pool, id).await;

    let mut blocker = env.pool.txn_begin().await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("UPDATE expected_machines SET bmc_username=$1, bmc_password=$2 WHERE id=$3")
        .bind("concurrent-user")
        .bind("concurrent-password")
        .bind(id)
        .execute(&mut *blocker)
        .await?;
    let api = env.api.clone();
    let patch_task = tokio::spawn(async move {
        api.patch_expected_machine(Request::new(forge::PatchExpectedMachineRequest {
            expected_machine: Some(forge::ExpectedMachine {
                id: rpc_id(id),
                bmc_password: "corrected-password".to_string(),
                metadata: Some(forge::Metadata {
                    name: "after lock".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            update_mask: mask(&["bmc_password", "metadata.name"]),
        }))
        .await
    });
    wait_for_blocked_query(&env.pool, blocker_pid, "expected_machines").await;
    blocker.commit().await?;
    tokio::time::timeout(std::time::Duration::from_secs(10), patch_task).await???;

    expected["bmc_username"] = json!("concurrent-user");
    expected["bmc_password"] = json!("corrected-password");
    expected["metadata_name"] = json!("after lock");
    assert_eq!(machine_row(&env.pool, id).await, expected);
    Ok(())
}

#[crate::sqlx_test]
async fn expected_power_shelf_update_locks_inventory_before_interface(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    let fixture = forge::ExpectedPowerShelf {
        expected_power_shelf_id: rpc_id(id),
        bmc_mac_address: "02:00:00:00:59:20".to_string(),
        bmc_username: "before".to_string(),
        bmc_password: "password".to_string(),
        shelf_serial_number: "SHELF-LOCK".to_string(),
        bmc_ip_address: "192.0.2.230".to_string(),
        ..Default::default()
    };
    env.api
        .add_expected_power_shelf(Request::new(fixture.clone()))
        .await?;
    let interface_id =
        addressless_interface(&env, &fixture.bmc_mac_address, &fixture.bmc_ip_address).await;
    let mut expected = power_shelf_row(&env.pool, id).await;

    let mut blocker = env.pool.txn_begin().await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    db::expected_power_shelf::find_by_id_for_update(&mut blocker, id)
        .await?
        .expect("expected shelf exists");
    let api = env.api.clone();
    let update = tokio::spawn(async move {
        api.update_expected_power_shelf(Request::new(forge::ExpectedPowerShelf {
            bmc_username: "after lock".to_string(),
            ..fixture
        }))
        .await
    });
    wait_for_blocked_query(&env.pool, blocker_pid, "expected_power_shelves").await;

    // PATCH already owns the inventory lock. A legacy update waiting for
    // that lock must not hold the interface lock PATCH acquires next.
    let mut probe = env.pool.txn_begin().await?;
    let interface_lock: Result<MachineInterfaceId, _> =
        sqlx::query_scalar("SELECT id FROM machine_interfaces WHERE id=$1 FOR UPDATE NOWAIT")
            .bind(interface_id)
            .fetch_one(&mut *probe)
            .await;
    probe.rollback().await?;
    blocker.commit().await?;
    tokio::time::timeout(std::time::Duration::from_secs(10), update).await???;
    assert!(interface_lock.is_ok(), "{interface_lock:?}");

    expected["bmc_username"] = json!("after lock");
    assert_eq!(power_shelf_row(&env.pool, id).await, expected);
    let addresses =
        db::machine_interface_address::find_for_interface(&env.pool, interface_id).await?;
    assert_eq!(addresses.len(), 1);
    assert_eq!(
        addresses[0].address,
        "192.0.2.230".parse::<std::net::IpAddr>()?
    );
    assert_eq!(addresses[0].allocation_type, AllocationType::Static);
    Ok(())
}

#[crate::sqlx_test]
async fn expected_switch_update_locks_inventory_before_interface(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    let fixture = forge::ExpectedSwitch {
        expected_switch_id: rpc_id(id),
        bmc_mac_address: "02:00:00:00:59:21".to_string(),
        bmc_username: "before".to_string(),
        bmc_password: "password".to_string(),
        switch_serial_number: "SWITCH-LOCK".to_string(),
        bmc_ip_address: "192.0.2.231".to_string(),
        nvos_interfaces: vec![forge::ExpectedNvosInterface {
            mac_address: "02:00:00:01:59:21".to_string(),
            is_primary: true,
        }],
        ..Default::default()
    };
    env.api
        .add_expected_switch(Request::new(fixture.clone()))
        .await?;
    let interface_id =
        addressless_interface(&env, &fixture.bmc_mac_address, &fixture.bmc_ip_address).await;
    let mut expected = switch_row(&env.pool, id).await;

    let mut blocker = env.pool.txn_begin().await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    db::expected_switch::find_for_update(
        &mut blocker,
        &model::expected_switch::ExpectedSwitchRequest {
            expected_switch_id: Some(id),
            bmc_mac_address: None,
        },
    )
    .await?
    .expect("expected switch exists");
    let api = env.api.clone();
    let update = tokio::spawn(async move {
        api.update_expected_switch(Request::new(forge::ExpectedSwitch {
            bmc_username: "after lock".to_string(),
            ..fixture
        }))
        .await
    });
    wait_for_blocked_query(&env.pool, blocker_pid, "expected_switches:write").await;

    let mut probe = env.pool.txn_begin().await?;
    let interface_lock: Result<MachineInterfaceId, _> =
        sqlx::query_scalar("SELECT id FROM machine_interfaces WHERE id=$1 FOR UPDATE NOWAIT")
            .bind(interface_id)
            .fetch_one(&mut *probe)
            .await;
    probe.rollback().await?;
    blocker.commit().await?;
    tokio::time::timeout(std::time::Duration::from_secs(10), update).await???;
    assert!(interface_lock.is_ok(), "{interface_lock:?}");

    expected["bmc_username"] = json!("after lock");
    assert_eq!(switch_row(&env.pool, id).await, expected);
    let addresses =
        db::machine_interface_address::find_for_interface(&env.pool, interface_id).await?;
    assert_eq!(addresses.len(), 1);
    assert_eq!(
        addresses[0].address,
        "192.0.2.231".parse::<std::net::IpAddr>()?
    );
    assert_eq!(addresses[0].allocation_type, AllocationType::Static);
    Ok(())
}

#[crate::sqlx_test]
async fn patch_expected_power_shelf_rolls_back_when_address_is_occupied(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    let bmc_mac = "02:00:00:00:59:22";
    let occupied_address = "192.0.2.232";
    let owner_id = static_interface(&env.pool, "02:00:00:01:59:22", occupied_address).await;
    let target_id = addressless_interface(&env, bmc_mac, "192.0.2.233").await;
    env.api
        .add_expected_power_shelf(Request::new(forge::ExpectedPowerShelf {
            expected_power_shelf_id: rpc_id(id),
            bmc_mac_address: bmc_mac.to_string(),
            bmc_username: "before".to_string(),
            bmc_password: "password".to_string(),
            shelf_serial_number: "SHELF-ROLLBACK".to_string(),
            ..Default::default()
        }))
        .await?;
    let original = power_shelf_row(&env.pool, id).await;

    let error = env
        .api
        .patch_expected_power_shelf(Request::new(forge::PatchExpectedPowerShelfRequest {
            expected_power_shelf: Some(forge::ExpectedPowerShelf {
                expected_power_shelf_id: rpc_id(id),
                bmc_ip_address: occupied_address.to_string(),
                metadata: Some(forge::Metadata {
                    name: "must roll back".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            update_mask: mask(&["bmc_ip_address", "metadata.name"]),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition, "{error}");
    assert!(
        error.message().contains("address already in use"),
        "{error}"
    );
    assert_eq!(power_shelf_row(&env.pool, id).await, original);
    assert!(
        db::machine_interface::find_one(&env.pool, target_id)
            .await?
            .addresses
            .is_empty()
    );
    assert_eq!(
        db::machine_interface::find_one(&env.pool, owner_id)
            .await?
            .addresses,
        vec![occupied_address.parse::<std::net::IpAddr>()?]
    );
    Ok(())
}

/// A metadata batch waiting for one of its rows must not stop first-contact
/// DHCP from reading the policy for a different machine.
#[crate::sqlx_test]
async fn metadata_batch_leaves_unrelated_dhcp_lookup_available(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;
    let first = machine(Uuid::from_u128(1), 1);
    let later = machine(Uuid::from_u128(2), 2);
    let unrelated = machine(Uuid::from_u128(3), 3);
    for machine in [&first, &later, &unrelated] {
        env.api
            .add_expected_machine(Request::new(machine.clone()))
            .await?;
    }
    let mut blocker = env.pool.txn_begin().await?;
    let blocker_pid =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM expected_machines WHERE id=$1 FOR UPDATE")
            .bind(Uuid::from_u128(2))
            .fetch_one(&mut *blocker)
            .await?;
    let patches = [first, later]
        .into_iter()
        .map(|mut machine| {
            machine.metadata.as_mut().unwrap().name = "renamed".into();
            forge::PatchExpectedMachineRequest {
                expected_machine: Some(machine),
                update_mask: mask(&["metadata.name"]),
            }
        })
        .collect();
    let batch =
        env.api
            .patch_expected_machines(Request::new(forge::PatchExpectedMachinesRequest {
                patches,
            }));
    tokio::pin!(batch);
    tokio::select! {
        result = &mut batch => panic!("batch did not wait for its target: {result:?}"),
        _ = wait_for_blocked_query(&env.pool, blocker_pid, "expected_machines") => {}
    }
    let mut dhcp = env.pool.txn_begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '3s'")
        .execute(&mut *dhcp)
        .await?;
    let owner = db::expected_machine::find_for_dhcp(&mut dhcp, unrelated.bmc_mac_address.parse()?)
        .await?
        .expect("the unrelated DHCP owner is visible while the batch is blocked");
    assert_eq!(owner.id, Some(Uuid::from_u128(3)));
    dhcp.commit().await?;
    blocker.commit().await?;
    batch.await?;
    for id in [1, 2] {
        assert_eq!(
            machine_row(&env.pool, Uuid::from_u128(id)).await["metadata_name"],
            "renamed"
        );
    }
    Ok(())
}

#[crate::sqlx_test]
async fn first_dhcp_lookup_follows_interface_moved_by_atomic_batch(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;
    // Masked PATCH and legacy full updates acquire the transfer lock in separate handlers.
    for (masked_patch, suffix) in [(true, 1u8), (false, 3)] {
        let source_id = Uuid::from_u128(suffix.into());
        let destination_id = Uuid::from_u128((suffix + 1).into());
        let mac: mac_address::MacAddress = format!("02:00:00:00:5a:{suffix:02x}").parse()?;
        let host_nic = forge::ExpectedInterface {
            mac_address: Some(mac.to_string()),
            role: Some(forge::ExpectedInterfaceRole::Host as i32),
            ip_allocation: Some(forge::ExpectedInterfaceIpAllocation::Preserved as i32),
            ..Default::default()
        };
        let mut source = machine(source_id, suffix);
        source.host_nics = vec![host_nic];
        let mut destination = machine(destination_id, suffix + 1);
        destination.host_nics.clear();
        for machine in [&source, &destination] {
            env.api
                .add_expected_machine(Request::new(machine.clone()))
                .await?;
        }
        destination.host_nics = std::mem::take(&mut source.host_nics);

        // Hold the destination so the transfer cannot finish. A concurrent DHCP
        // lookup must wait and read the new owner after the batch commits.
        let mut blocker = env.pool.txn_begin().await?;
        let blocker_pid = sqlx::query_scalar(
            "SELECT pg_backend_pid() FROM expected_machines WHERE id=$1 FOR UPDATE",
        )
        .bind(destination_id)
        .fetch_one(&mut *blocker)
        .await?;
        let patch = async {
            if masked_patch {
                let patches = [source, destination]
                    .into_iter()
                    .map(|machine| forge::PatchExpectedMachineRequest {
                        expected_machine: Some(machine),
                        update_mask: mask(&["host_nics"]),
                    })
                    .collect();
                env.api
                    .patch_expected_machines(Request::new(forge::PatchExpectedMachinesRequest {
                        patches,
                    }))
                    .await?;
            } else {
                // The empty list on the source is a removal, not an older client's omission.
                source.replace_host_nics = true;
                env.api
                    .update_expected_machines(Request::new(
                        forge::BatchExpectedMachineOperationRequest {
                            expected_machines: Some(forge::ExpectedMachineList {
                                expected_machines: vec![source, destination],
                            }),
                            accept_partial_results: false,
                        },
                    ))
                    .await?;
            }
            Ok::<(), tonic::Status>(())
        };
        tokio::pin!(patch);
        let patch_pid = tokio::select! {
            result = &mut patch => panic!("batch did not wait for its destination: {result:?}"),
            pid = wait_for_blocked_query(&env.pool, blocker_pid, "expected_machines") => pid,
        };
        let mut reader = env.pool.txn_begin().await?;
        let lookup = db::expected_machine::find_for_dhcp(&mut reader, mac);
        tokio::pin!(lookup);
        tokio::select! {
            result = &mut lookup => panic!(
                "DHCP did not wait for the transfer: {:?}",
                result.map(|owner| owner.map(|machine| machine.bmc_mac_address))
            ),
            _ = wait_for_blocked_query(&env.pool, patch_pid, "expected_machines") => {}
        }
        blocker.commit().await?;
        patch.await?;
        let owner = lookup
            .await?
            .expect("the MAC stayed declared throughout the batch");
        assert_eq!(owner.id, Some(destination_id));
    }
    Ok(())
}

#[crate::sqlx_test]
async fn batch_patch_waits_for_later_dhcp_before_claiming_a_parked_address(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;
    let mut first = machine(Uuid::from_u128(1), 1);
    let later = machine(Uuid::from_u128(2), 2);
    for machine in [&first, &later] {
        env.api
            .add_expected_machine(Request::new(machine.clone()))
            .await?;
    }
    let mac = first.bmc_mac_address.parse()?;
    let address = "192.0.2.214".parse()?;
    let mut setup = env.pool.txn_begin().await?;
    db::machine_interface_address::insert_reserved(
        &mut setup,
        mac,
        address,
        AllocationType::Static,
    )
    .await?;
    setup.commit().await?;
    first.host_nics[0].ip_allocation = Some(forge::ExpectedInterfaceIpAllocation::Fixed as i32);
    first.host_nics[0].fixed_ip = Some(address.to_string());

    // DHCP owns the later inventory row but has not taken its segment lock.
    let mut dhcp = env.pool.txn_begin().await?;
    db::expected_machine::find_for_dhcp(&mut dhcp, later.bmc_mac_address.parse()?)
        .await?
        .expect("DHCP found the later machine");
    let dhcp_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *dhcp)
        .await?;
    let patches = [(first, "host_nics"), (later, "metadata.name")]
        .into_iter()
        .map(|(machine, field)| forge::PatchExpectedMachineRequest {
            expected_machine: Some(machine),
            update_mask: mask(&[field]),
        })
        .collect();
    let batch =
        env.api
            .patch_expected_machines(Request::new(forge::PatchExpectedMachinesRequest {
                patches,
            }));
    tokio::pin!(batch);
    tokio::select! {
        result = &mut batch => panic!("batch did not wait for DHCP: {result:?}"),
        _ = wait_for_blocked_query(&env.pool, dhcp_pid, "expected_machines") => {}
    }
    db::machine_interface::lock_network_segments_shared(&mut dhcp, &[env.admin_segment()]).await?;
    dhcp.commit().await?;
    batch.await?;
    let owner = db::machine_interface::find_by_mac_address(&env.pool, mac).await?;
    assert_eq!(owner[0].addresses, [address]);
    Ok(())
}

#[crate::sqlx_test]
async fn patch_expected_switch_rolls_back_bmc_allocation_when_nvos_address_is_occupied(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;
    let id = Uuid::new_v4();
    let bmc_mac = "02:00:00:00:59:23";
    let nvos_mac = "02:00:00:01:59:23";
    let occupied_address = "192.0.2.236";
    let owner_id = static_interface(&env.pool, "02:00:00:02:59:23", occupied_address).await;
    let bmc_id = addressless_interface(&env, bmc_mac, "192.0.2.234").await;
    let nvos_id = addressless_interface(&env, nvos_mac, "192.0.2.235").await;
    env.api
        .add_expected_switch(Request::new(forge::ExpectedSwitch {
            expected_switch_id: rpc_id(id),
            bmc_mac_address: bmc_mac.to_string(),
            bmc_username: "before".to_string(),
            bmc_password: "password".to_string(),
            switch_serial_number: "SWITCH-ROLLBACK".to_string(),
            nvos_interfaces: vec![forge::ExpectedNvosInterface {
                mac_address: nvos_mac.to_string(),
                is_primary: true,
            }],
            ..Default::default()
        }))
        .await?;
    let original = switch_row(&env.pool, id).await;

    let error = env
        .api
        .patch_expected_switch(Request::new(forge::PatchExpectedSwitchRequest {
            expected_switch: Some(forge::ExpectedSwitch {
                expected_switch_id: rpc_id(id),
                bmc_ip_address: "192.0.2.234".to_string(),
                nvos_ip_address: Some(occupied_address.to_string()),
                metadata: Some(forge::Metadata {
                    name: "must roll back".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            update_mask: mask(&["bmc_ip_address", "nvos_ip_address", "metadata.name"]),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition, "{error}");
    assert!(error.message().contains(occupied_address), "{error}");
    assert_eq!(switch_row(&env.pool, id).await, original);
    for interface_id in [bmc_id, nvos_id] {
        assert!(
            db::machine_interface::find_one(&env.pool, interface_id)
                .await?
                .addresses
                .is_empty()
        );
    }
    assert_eq!(
        db::machine_interface::find_one(&env.pool, owner_id)
            .await?
            .addresses,
        vec![occupied_address.parse::<std::net::IpAddr>()?]
    );
    Ok(())
}
