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

use std::str::FromStr;

use carbide_test_support::{Case, Outcome, check_cases_async};
use carbide_uuid::device::DeviceId;
use carbide_uuid::firmware_baseline::FirmwareBaselineId;
use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
use carbide_uuid::rack::{RackId, RackProfileId};
use carbide_uuid::switch::SwitchId;
use db::TransactionVending as _;
use model::firmware_baseline::FirmwareBaselineScope as DbScope;
use prost::Message as _;
use rpc::forge::firmware_baseline_scope::Scope;
use rpc::forge::forge_server::Forge;
use rpc::forge::{
    AdminForceDeleteMachineRequest, AdminForceDeletePowerShelfRequest, AdminForceDeleteRackRequest,
    AdminForceDeleteSwitchRequest, DeleteRackRequest, FirmwareBaselineAssignmentChange as Change,
    FirmwareBaselineScope, FirmwareBaselineVendorModel, PowerShelfDeletionRequest,
    RackCapabilityType, SetFirmwareBaselineRequest, SetFirmwareBaselineResponse,
    SwitchDeletionRequest,
};
use serde_json::json;
use tonic::{Code, Request};

use crate::tests::common::api_fixtures::site_explorer::{TestRackDbBuilder, new_switch};
use crate::tests::common::api_fixtures::{
    TEST_RMS_RACK_PROFILE_ID, TestEnv, TestEnvOverrides, create_managed_host,
    create_test_env_with_overrides, get_config_with_rack_profiles,
};

const PRODUCT: &str = "GB200NVL_72x1";
const COMPUTE: &str = "Compute Node";
const SWITCH: &str = "Switch Tray";
const POWER_SHELF: &str = "Power Shelf";

/// An SOT for `milestone` with one board per `board_types` entry, each with a
/// BMC at `version`.
fn manifest(milestone: &str, version: &str, board_types: &[&str]) -> String {
    manifest_with_stubs(milestone, version, board_types, &[])
}

/// An SOT for `milestone` with versioned boards and empty stub boards.
fn manifest_with_stubs(
    milestone: &str,
    version: &str,
    board_types: &[&str],
    stub_types: &[&str],
) -> String {
    let boards: Vec<_> = board_types
        .iter()
        .map(|board_type| {
            let component = if *board_type == POWER_SHELF {
                "PMC"
            } else {
                "BMC"
            };
            json!({
                "Name": board_type,
                "Type": board_type,
                "Components": {
                    "Firmware": [{ "Component": component, "Version": version, "Type": "Prod" }]
                }
            })
        })
        .chain(stub_types.iter().map(|board_type| {
            json!({
                "Name": board_type,
                "Type": board_type,
                "Components": {}
            })
        }))
        .collect();
    json!({
        "ProductName": PRODUCT,
        "Milestones": [{ "Name": milestone, "BoardSKUs": boards }]
    })
    .to_string()
}

fn request(manifest: String, scope: Scope) -> Request<SetFirmwareBaselineRequest> {
    Request::new(SetFirmwareBaselineRequest {
        manifest,
        scope: Some(FirmwareBaselineScope { scope: Some(scope) }),
    })
}

fn rack_profile_scope() -> Scope {
    Scope::RackProfileId(RackProfileId::new(TEST_RMS_RACK_PROFILE_ID))
}

async fn env(pool: sqlx::PgPool) -> TestEnv {
    create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(get_config_with_rack_profiles()),
    )
    .await
}

/// Each assignment result as (device type, change, baseline, previous baseline).
fn changes(
    response: &SetFirmwareBaselineResponse,
) -> Vec<(RackCapabilityType, Change, String, Option<String>)> {
    response
        .assignments
        .iter()
        .map(|result| {
            (
                result.device_type(),
                result.change(),
                result.baseline_id.as_ref().unwrap().to_string(),
                result
                    .previous_baseline_id
                    .as_ref()
                    .map(ToString::to_string),
            )
        })
        .collect()
}

/// The device types of the assignment results.
fn assigned_types(response: &SetFirmwareBaselineResponse) -> Vec<RackCapabilityType> {
    response
        .assignments
        .iter()
        .map(|result| result.device_type())
        .collect()
}

/// Each overriding assignment as (scope, device type).
fn overrides(response: &SetFirmwareBaselineResponse) -> Vec<(Scope, RackCapabilityType)> {
    response
        .overriding_assignments
        .iter()
        .map(|assignment| {
            (
                assignment.scope.clone().unwrap().scope.unwrap(),
                assignment.device_type(),
            )
        })
        .collect()
}

#[crate::sqlx_test]
async fn set_firmware_baseline_reports_changes_per_device_type(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    struct Step {
        name: &'static str,
        manifest: String,
        changes: Vec<(RackCapabilityType, Change, String, Option<String>)>,
        warnings: Vec<&'static str>,
    }

    let env = env(pool).await;
    let a = format!("{PRODUCT}_A");
    let b = format!("{PRODUCT}_B");
    let c = format!("{PRODUCT}_C");
    let manifest_a = manifest("A", "1", &[COMPUTE, SWITCH, POWER_SHELF, "Mystery Tray"]);
    let steps = [
        Step {
            name: "first baseline sets every type it has",
            manifest: manifest_a.clone(),
            changes: vec![
                (RackCapabilityType::Compute, Change::Set, a.clone(), None),
                (RackCapabilityType::Switch, Change::Set, a.clone(), None),
                (RackCapabilityType::PowerShelf, Change::Set, a.clone(), None),
            ],
            warnings: vec![r#"Mystery Tray: skipped the board: unsupported Type "Mystery Tray""#],
        },
        Step {
            name: "a baseline without switches or power shelves keeps their assignments",
            manifest: manifest("B", "2", &[COMPUTE]),
            changes: vec![
                (
                    RackCapabilityType::Compute,
                    Change::Replaced,
                    b.clone(),
                    Some(a.clone()),
                ),
                (RackCapabilityType::Switch, Change::Kept, a.clone(), None),
                (
                    RackCapabilityType::PowerShelf,
                    Change::Kept,
                    a.clone(),
                    None,
                ),
            ],
            warnings: vec![],
        },
        Step {
            name: "sending the same baseline again changes nothing",
            manifest: manifest("B", "2", &[COMPUTE]),
            changes: vec![
                (
                    RackCapabilityType::Compute,
                    Change::Unchanged,
                    b.clone(),
                    None,
                ),
                (RackCapabilityType::Switch, Change::Kept, a.clone(), None),
                (
                    RackCapabilityType::PowerShelf,
                    Change::Kept,
                    a.clone(),
                    None,
                ),
            ],
            warnings: vec![],
        },
        Step {
            name: "a stub board keeps the earlier assignment and warns",
            manifest: manifest_with_stubs("C", "3", &[COMPUTE], &[SWITCH]),
            changes: vec![
                (
                    RackCapabilityType::Compute,
                    Change::Replaced,
                    c.clone(),
                    Some(b.clone()),
                ),
                (RackCapabilityType::Switch, Change::Kept, a.clone(), None),
                (
                    RackCapabilityType::PowerShelf,
                    Change::Kept,
                    a.clone(),
                    None,
                ),
            ],
            warnings: vec!["Switch Tray: skipped the board: no component has a version"],
        },
    ];

    for step in steps {
        let response = env
            .api
            .set_firmware_baseline(request(
                step.manifest,
                Scope::RackProfileId(RackProfileId::new(format!(" {TEST_RMS_RACK_PROFILE_ID} "))),
            ))
            .await?
            .into_inner();
        assert_eq!(changes(&response), step.changes, "{}", step.name);
        assert_eq!(response.warnings, step.warnings, "{}", step.name);
    }

    let stored = db::firmware_baseline::get(&env.pool, &FirmwareBaselineId::new(PRODUCT, "A"))
        .await?
        .unwrap();
    assert_eq!(
        stored.manifest, manifest_a,
        "the manifest is stored as sent"
    );
    Ok(())
}

#[crate::sqlx_test]
async fn set_firmware_baseline_rejects_invalid_requests(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = env(pool).await;
    let host = create_managed_host(&env).await;
    let dpu_id: MachineId = host.dpu_ids[0].into();
    let predicted_host_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [1; 32],
        MachineType::PredictedHost,
    );
    let deleted_switch_id = new_switch(&env, None, None).await?;
    let mut txn = env.pool.txn_begin().await?;
    let deleted_power_shelf_id =
        db::test_support::power_shelf::create_seeded(&mut txn, 2, "baseline-soft-deleted")
            .await?
            .id;
    let deleted_rack_id = TestRackDbBuilder::new()
        .with_rack_profile_id(TEST_RMS_RACK_PROFILE_ID)
        .persist(txn.as_mut())
        .await?;
    txn.commit().await?;
    env.api
        .delete_rack(Request::new(DeleteRackRequest {
            id: deleted_rack_id.to_string(),
        }))
        .await?;
    env.api
        .delete_switch(Request::new(SwitchDeletionRequest {
            id: Some(deleted_switch_id),
        }))
        .await?;
    env.api
        .delete_power_shelf(Request::new(PowerShelfDeletionRequest {
            id: Some(deleted_power_shelf_id),
        }))
        .await?;

    let compute = manifest("A", "1", &[COMPUTE]);
    let all = manifest("A", "1", &[COMPUTE, SWITCH, POWER_SHELF]);
    let switch = SwitchId::from_str("sw100nsner0op5osl6n85t7772j010jmhafm934n7oej4mlome3okrn9b60")?;
    env.api
        .set_firmware_baseline(request(compute.clone(), rack_profile_scope()))
        .await?;

    let case = |scenario, input, code| Case {
        scenario,
        input,
        expect: Outcome::FailsWith(code),
    };
    check_cases_async(
        [
            case(
                "missing scope",
                Request::new(SetFirmwareBaselineRequest {
                    manifest: compute.clone(),
                    scope: None,
                }),
                Code::InvalidArgument,
            ),
            case(
                "unknown rack profile",
                request(
                    compute.clone(),
                    Scope::RackProfileId(RackProfileId::new("NO_SUCH_PROFILE")),
                ),
                Code::NotFound,
            ),
            case(
                "blank rack ID",
                request(compute.clone(), Scope::RackId(RackId::new(" "))),
                Code::InvalidArgument,
            ),
            case(
                "unknown rack",
                request(compute.clone(), Scope::RackId(RackId::new("no-such-rack"))),
                Code::NotFound,
            ),
            case(
                "soft-deleted rack",
                request(all.clone(), Scope::RackId(deleted_rack_id)),
                Code::NotFound,
            ),
            case(
                "empty device ID",
                request(all.clone(), Scope::DeviceId(DeviceId::decode(&[][..])?)),
                Code::InvalidArgument,
            ),
            case(
                "unknown switch",
                request(all.clone(), Scope::DeviceId(DeviceId::Switch(switch))),
                Code::NotFound,
            ),
            case(
                "soft-deleted switch",
                request(
                    all.clone(),
                    Scope::DeviceId(DeviceId::Switch(deleted_switch_id)),
                ),
                Code::NotFound,
            ),
            case(
                "soft-deleted power shelf",
                request(
                    all.clone(),
                    Scope::DeviceId(DeviceId::PowerShelf(deleted_power_shelf_id)),
                ),
                Code::NotFound,
            ),
            case(
                "device type the manifest has no board for",
                request(compute.clone(), Scope::DeviceId(DeviceId::Switch(switch))),
                Code::InvalidArgument,
            ),
            case(
                "DPU",
                request(compute.clone(), Scope::DeviceId(DeviceId::Machine(dpu_id))),
                Code::InvalidArgument,
            ),
            case(
                "predicted host",
                request(
                    compute.clone(),
                    Scope::DeviceId(DeviceId::Machine(predicted_host_id)),
                ),
                Code::InvalidArgument,
            ),
            case(
                "invalid manifest",
                request("{}".to_string(), rack_profile_scope()),
                Code::InvalidArgument,
            ),
            case(
                "stored baseline ID with different content",
                request(manifest("A", "2", &[COMPUTE]), rack_profile_scope()),
                Code::AlreadyExists,
            ),
        ],
        |request| async {
            env.api
                .set_firmware_baseline(request)
                .await
                .map(drop)
                .map_err(|status| status.code())
        },
    )
    .await;
    Ok(())
}

#[crate::sqlx_test]
async fn set_firmware_baseline_lists_narrower_assignments(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = env(pool).await;
    let host = create_managed_host(&env).await;
    let host_id: MachineId = host.id.into();
    let host_scope = || Scope::DeviceId(DeviceId::Machine(host_id));
    let switch_id = new_switch(&env, None, None).await?;
    let switch_scope = || Scope::DeviceId(DeviceId::Switch(switch_id));
    let mut txn = env.pool.txn_begin().await?;
    let power_shelf_id =
        db::test_support::power_shelf::create_seeded(&mut txn, 3, "baseline-overrides")
            .await?
            .id;
    txn.commit().await?;
    let power_shelf_scope = || Scope::DeviceId(DeviceId::PowerShelf(power_shelf_id));
    let all = manifest("A", "1", &[COMPUTE, SWITCH, POWER_SHELF]);

    let (_, bmc_ip) =
        db::machine_topology::find_machine_bmc_pairs_by_machine_id(&env.pool, vec![host_id])
            .await?
            .pop()
            .unwrap();
    let report = db::explored_endpoints::find_by_ips(&env.pool, vec![bmc_ip.unwrap().parse()?])
        .await?
        .pop()
        .unwrap()
        .report;
    let vendor_model = || {
        Scope::VendorModel(FirmwareBaselineVendorModel {
            vendor: report.vendor.unwrap().to_pascalcase(),
            model: report.model.clone().unwrap().to_lowercase(),
        })
    };
    let set = |scope: Scope| env.api.set_firmware_baseline(request(all.clone(), scope));

    let response = set(host_scope()).await?.into_inner();
    assert_eq!(assigned_types(&response), [RackCapabilityType::Compute]);
    assert_eq!(overrides(&response), []);
    let response = set(vendor_model()).await?.into_inner();
    assert_eq!(assigned_types(&response), [RackCapabilityType::Compute]);
    assert_eq!(
        overrides(&response),
        [(host_scope(), RackCapabilityType::Compute)],
        "vendor and model of a machine outside racks"
    );
    let lenovo = |vendor: &str| {
        Scope::VendorModel(FirmwareBaselineVendorModel {
            vendor: vendor.to_string(),
            model: "ThinkSystem SR675 V3".to_string(),
        })
    };
    set(lenovo("Lenovo")).await?;
    assert_eq!(
        overrides(&set(lenovo("LenovoAMI")).await?.into_inner()),
        [],
        "a Lenovo assignment does not override LenovoAMI"
    );
    assert_eq!(
        overrides(&set(lenovo("Lenovo")).await?.into_inner()),
        [(lenovo("LenovoAMI"), RackCapabilityType::Compute)],
        "a LenovoAMI assignment overrides Lenovo for the same model"
    );
    let response = set(switch_scope()).await?.into_inner();
    assert_eq!(assigned_types(&response), [RackCapabilityType::Switch]);
    let response = set(power_shelf_scope()).await?.into_inner();
    assert_eq!(assigned_types(&response), [RackCapabilityType::PowerShelf]);

    let mut txn = env.pool.txn_begin().await?;
    let rack_id = TestRackDbBuilder::new()
        .with_rack_profile_id(TEST_RMS_RACK_PROFILE_ID)
        .persist(txn.as_mut())
        .await?;
    sqlx::query("UPDATE machines SET rack_id = $1 WHERE id = $2")
        .bind(&rack_id)
        .bind(host_id)
        .execute(txn.as_mut())
        .await?;
    sqlx::query("UPDATE switches SET rack_id = $1 WHERE id = $2")
        .bind(&rack_id)
        .bind(switch_id)
        .execute(txn.as_mut())
        .await?;
    sqlx::query("UPDATE power_shelves SET rack_id = $1 WHERE id = $2")
        .bind(&rack_id)
        .bind(power_shelf_id)
        .execute(txn.as_mut())
        .await?;
    txn.commit().await?;

    assert_eq!(
        overrides(&set(vendor_model()).await?.into_inner()),
        [],
        "vendor and model skip machines in racks"
    );
    let in_rack = [
        (host_scope(), RackCapabilityType::Compute),
        (power_shelf_scope(), RackCapabilityType::PowerShelf),
        (switch_scope(), RackCapabilityType::Switch),
    ];
    assert_eq!(
        overrides(
            &env.api
                .set_firmware_baseline(request(
                    manifest("B", "2", &[COMPUTE]),
                    Scope::RackId(rack_id.clone()),
                ))
                .await?
                .into_inner()
        ),
        [(host_scope(), RackCapabilityType::Compute)],
        "a compute-only manifest omits switch and power shelf overrides"
    );
    assert_eq!(
        overrides(
            &set(Scope::RackId(RackId::new(format!(" {rack_id} "))))
                .await?
                .into_inner()
        ),
        in_rack,
        "rack"
    );
    assert_eq!(
        overrides(&set(rack_profile_scope()).await?.into_inner()),
        [
            [
                (Scope::RackId(rack_id.clone()), RackCapabilityType::Compute),
                (Scope::RackId(rack_id.clone()), RackCapabilityType::Switch),
                (
                    Scope::RackId(rack_id.clone()),
                    RackCapabilityType::PowerShelf
                ),
            ]
            .as_slice(),
            in_rack.as_slice(),
        ]
        .concat(),
        "rack profile"
    );

    env.api
        .delete_switch(Request::new(SwitchDeletionRequest {
            id: Some(switch_id),
        }))
        .await?;
    env.api
        .delete_power_shelf(Request::new(PowerShelfDeletionRequest {
            id: Some(power_shelf_id),
        }))
        .await?;
    assert_eq!(
        overrides(&set(Scope::RackId(rack_id.clone())).await?.into_inner()),
        [(host_scope(), RackCapabilityType::Compute)],
        "rack omits soft-deleted switch and power shelf overrides"
    );
    assert_eq!(
        overrides(&set(rack_profile_scope()).await?.into_inner()),
        [
            (Scope::RackId(rack_id.clone()), RackCapabilityType::Compute),
            (Scope::RackId(rack_id.clone()), RackCapabilityType::Switch),
            (
                Scope::RackId(rack_id.clone()),
                RackCapabilityType::PowerShelf
            ),
            (host_scope(), RackCapabilityType::Compute),
        ],
        "rack profile omits soft-deleted switch and power shelf overrides"
    );

    env.api
        .delete_rack(Request::new(DeleteRackRequest {
            id: rack_id.to_string(),
        }))
        .await?;
    assert_eq!(
        overrides(&set(rack_profile_scope()).await?.into_inner()),
        [],
        "rack profile omits soft-deleted rack and its device overrides"
    );
    Ok(())
}

#[crate::sqlx_test]
async fn admin_force_delete_removes_firmware_baseline_assignments(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = env(pool).await;
    let host_id: MachineId = create_managed_host(&env).await.id.into();
    let switch_id = new_switch(&env, None, None).await?;
    let mut txn = env.pool.txn_begin().await?;
    let power_shelf_id =
        db::test_support::power_shelf::create_seeded(&mut txn, 1, "baseline-force-delete")
            .await?
            .id;
    let rack_id = TestRackDbBuilder::new()
        .with_rack_profile_id(TEST_RMS_RACK_PROFILE_ID)
        .persist(txn.as_mut())
        .await?;
    let other_rack_id = TestRackDbBuilder::new()
        .with_rack_profile_id(TEST_RMS_RACK_PROFILE_ID)
        .persist(txn.as_mut())
        .await?;
    txn.commit().await?;

    let all = manifest("A", "1", &[COMPUTE, SWITCH, POWER_SHELF]);
    let profile_scope = DbScope::RackProfile(RackProfileId::new(TEST_RMS_RACK_PROFILE_ID));
    let rack_scope = DbScope::Rack(rack_id.clone());
    let other_rack_scope = DbScope::Rack(other_rack_id.clone());
    let host_scope = DbScope::Device(DeviceId::Machine(host_id));
    let switch_scope = DbScope::Device(DeviceId::Switch(switch_id));
    let power_shelf_scope = DbScope::Device(DeviceId::PowerShelf(power_shelf_id));

    for scope in [
        rack_profile_scope(),
        Scope::RackId(rack_id.clone()),
        Scope::RackId(other_rack_id),
        Scope::DeviceId(DeviceId::Machine(host_id)),
        Scope::DeviceId(DeviceId::Switch(switch_id)),
        Scope::DeviceId(DeviceId::PowerShelf(power_shelf_id)),
    ] {
        env.api
            .set_firmware_baseline(request(all.clone(), scope))
            .await?;
    }

    env.api
        .admin_force_delete_rack(Request::new(AdminForceDeleteRackRequest {
            rack_id: Some(rack_id),
        }))
        .await?;
    assert!(
        db::firmware_baseline::assignments(&env.pool, &rack_scope)
            .await?
            .is_empty(),
        "force-deleting a rack removes its baseline assignments"
    );
    assert_eq!(
        db::firmware_baseline::assignments(&env.pool, &other_rack_scope)
            .await?
            .len(),
        3,
        "force-deleting a rack keeps another rack's assignments"
    );
    assert_eq!(
        db::firmware_baseline::assignments(&env.pool, &host_scope)
            .await?
            .len(),
        1,
        "force-deleting a rack keeps device-scoped assignments"
    );

    let delete_host = env
        .api
        .admin_force_delete_machine(Request::new(AdminForceDeleteMachineRequest {
            host_query: host_id.to_string(),
            ..Default::default()
        }))
        .await?
        .into_inner();
    assert!(delete_host.all_done);
    assert!(
        db::firmware_baseline::assignments(&env.pool, &host_scope)
            .await?
            .is_empty(),
        "force-deleting a machine removes its baseline assignment"
    );

    env.api
        .admin_force_delete_switch(Request::new(AdminForceDeleteSwitchRequest {
            switch_id: Some(switch_id),
            delete_interfaces: false,
            delete_bmc_suppressions: false,
        }))
        .await?;
    assert!(
        db::firmware_baseline::assignments(&env.pool, &switch_scope)
            .await?
            .is_empty(),
        "force-deleting a switch removes its baseline assignment"
    );

    env.api
        .admin_force_delete_power_shelf(Request::new(AdminForceDeletePowerShelfRequest {
            power_shelf_id: Some(power_shelf_id),
            delete_interfaces: false,
            delete_bmc_suppressions: false,
        }))
        .await?;
    assert!(
        db::firmware_baseline::assignments(&env.pool, &power_shelf_scope)
            .await?
            .is_empty(),
        "force-deleting a power shelf removes its baseline assignment"
    );

    assert_eq!(
        db::firmware_baseline::assignments(&env.pool, &profile_scope)
            .await?
            .len(),
        3,
        "force-deleting hardware keeps unrelated scope assignments"
    );
    assert!(
        db::firmware_baseline::get(&env.pool, &FirmwareBaselineId::new(PRODUCT, "A"))
            .await?
            .is_some(),
        "force-deleting hardware keeps the stored baseline"
    );
    Ok(())
}
