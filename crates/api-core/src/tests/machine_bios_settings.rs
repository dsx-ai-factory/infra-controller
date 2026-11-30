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

use std::collections::HashMap;

use carbide_redfish::libredfish::test_support::{RedfishSimAction, RedfishSimTimepoint};
use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
use libredfish::BiosProfileType;
use libredfish::model::service_root::RedfishVendor;
use model::machine::{
    HostPlatformConfigurationState, InstanceState, ManagedHostState, ReadyBootConfigState,
};
use model::test_support::ManagedHostConfig;
use prost_types::value::Kind;
use rpc::forge::forge_server::Forge;
use rpc::forge::{
    GetMachineBiosSettingsRequest, InstancePowerRequest, InstanceReleaseRequest,
    MachineBiosSetting, MachineBiosSettingState, MachineBiosSettings,
    SetMachineBiosSettingsRequest,
};
use serde_json::json;
use tonic::{Code, Request};

use crate::test_support::fixture_config::ManagedHostConfigExt;
use crate::tests::common::api_fixtures::{
    TestEnv, TestEnvOverrides, TestManagedHost, create_managed_host,
    create_managed_host_with_config, create_test_env,
};
use crate::tests::machine_states::create_zero_dpu_test_env_with_overrides;

const MODEL: &str = "PowerEdge R760";

fn text(value: &str) -> prost_types::Value {
    prost_types::Value {
        kind: Some(Kind::StringValue(value.to_string())),
    }
}

fn dell_host_bios(env: &TestEnv, attributes: serde_json::Value) {
    env.redfish_sim
        .set_service_root_vendor(Some("Dell".to_string()));
    env.redfish_sim.set_system_model(MODEL);
    env.redfish_sim
        .set_bios_attributes(HashMap::from([("Attributes".to_string(), attributes)]));
    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(true);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Enabled);
}

async fn set_settings(
    env: &TestEnv,
    machine_id: MachineId,
    settings: &[(&str, &str)],
) -> Result<MachineBiosSettings, tonic::Status> {
    env.api
        .set_machine_bios_settings(Request::new(SetMachineBiosSettingsRequest {
            machine_id: Some(machine_id),
            settings: settings
                .iter()
                .map(|(name, value)| (name.to_string(), text(value)))
                .collect(),
        }))
        .await
        .map(tonic::Response::into_inner)
}

async fn get_settings(env: &TestEnv, machine_id: MachineId) -> MachineBiosSettings {
    env.api
        .get_machine_bios_settings(Request::new(GetMachineBiosSettingsRequest {
            machine_id: Some(machine_id),
        }))
        .await
        .unwrap()
        .into_inner()
}

fn setting<'a>(settings: &'a MachineBiosSettings, name: &str) -> &'a MachineBiosSetting {
    settings
        .settings
        .iter()
        .find(|setting| setting.name == name)
        .unwrap_or_else(|| panic!("{name} is reported: {settings:?}"))
}

fn string_of(value: Option<&prost_types::Value>) -> Option<&str> {
    match value?.kind.as_ref()? {
        Kind::StringValue(text) => Some(text),
        _ => None,
    }
}

fn written_bios_settings(
    env: &TestEnv,
    since: &RedfishSimTimepoint,
) -> Vec<HashMap<String, serde_json::Value>> {
    env.redfish_sim
        .actions_since(since)
        .all_hosts()
        .into_iter()
        .filter_map(|action| match action {
            RedfishSimAction::MachineSetup { bios_profiles, .. } => bios_profiles
                .get(&RedfishVendor::Dell)
                .and_then(|models| models.get(&libredfish::model_coerce(MODEL)))
                .and_then(|profiles| profiles.get(&BiosProfileType::Performance))
                .cloned(),
            _ => None,
        })
        .collect()
}

#[crate::sqlx_test]
async fn a_free_host_applies_new_bios_settings_in_boot_configuring(
    pool: sqlx::PgPool,
) -> eyre::Result<()> {
    let env = create_zero_dpu_test_env_with_overrides(pool, TestEnvOverrides::default()).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let machine_id: MachineId = mh.id.into();
    dell_host_bios(&env, json!({"LogicalProc": "Enabled", "Other": "Kept"}));
    let checkpoint = env.redfish_sim.timepoint();

    let set = set_settings(&env, machine_id, &[("LogicalProc", "Disabled")]).await?;
    let desired_version = set
        .desired_version
        .clone()
        .expect("a new map creates a version");
    assert_eq!(set.applied_version, None);
    let logical_proc = setting(&set, "LogicalProc");
    assert_eq!(string_of(logical_proc.desired.as_ref()), Some("Disabled"));
    assert_eq!(logical_proc.current, None);
    assert_eq!(logical_proc.state(), MachineBiosSettingState::Pending);
    let logical_proc = setting(&get_settings(&env, machine_id).await, "LogicalProc").clone();
    assert_eq!(string_of(logical_proc.current.as_ref()), Some("Enabled"));
    assert_eq!(logical_proc.state(), MachineBiosSettingState::Pending);
    assert_eq!(
        set_settings(&env, machine_id, &[("LogicalProc", "Disabled")])
            .await?
            .desired_version,
        Some(desired_version.clone()),
        "the same map creates no new version"
    );

    env.run_machine_state_controller_iteration().await;
    assert!(matches!(
        mh.host().db_machine(&env.pool).await.current_state(),
        ManagedHostState::BootConfiguring {
            boot_config_state: ReadyBootConfigState::Prepare,
            ..
        }
    ));
    env.run_machine_state_controller_iteration_until_state_matches(
        &mh.id,
        30,
        ManagedHostState::Ready,
    )
    .await;

    assert!(
        written_bios_settings(&env, &checkpoint)
            .iter()
            .any(|written| written.get("LogicalProc") == Some(&json!("Disabled"))),
        "ConfigureBios writes the API setting through machine_setup"
    );
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|state| *state == libredfish::EnabledDisabled::Enabled),
        "the host is locked again when the version is applied"
    );
    let applied = get_settings(&env, machine_id).await;
    assert_eq!(applied.desired_version, Some(desired_version.clone()));
    assert_eq!(applied.applied_version, Some(desired_version));
    let logical_proc = setting(&applied, "LogicalProc");
    assert_eq!(string_of(logical_proc.current.as_ref()), Some("Disabled"));
    assert_eq!(logical_proc.state(), MachineBiosSettingState::Applied);

    let checkpoint = env.redfish_sim.timepoint();
    let cleared = set_settings(&env, machine_id, &[]).await?;
    assert_ne!(cleared.desired_version, applied.desired_version);
    assert!(cleared.settings.iter().all(|setting| setting.owned));
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration_until_state_matches(
        &mh.id,
        10,
        ManagedHostState::Ready,
    )
    .await;
    let cleared = get_settings(&env, machine_id).await;
    assert_eq!(cleared.applied_version, cleared.desired_version);
    assert!(
        written_bios_settings(&env, &checkpoint).is_empty(),
        "clearing settings that the host already matches writes nothing"
    );
    Ok(())
}

#[crate::sqlx_test]
async fn put_never_reads_the_bmc_and_get_falls_back_when_it_cannot(
    pool: sqlx::PgPool,
) -> eyre::Result<()> {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;
    let machine_id: MachineId = mh.id.into();
    dell_host_bios(&env, json!({"LogicalProc": "Enabled"}));
    env.redfish_sim.set_create_client_error("the BMC is down");
    let client_calls = env.redfish_sim.create_client_calls().len();

    let set = set_settings(&env, machine_id, &[("LogicalProc", "Disabled")]).await?;
    assert_eq!(
        env.redfish_sim.create_client_calls().len(),
        client_calls,
        "PUT answers from the stored versions without connecting to the BMC"
    );
    let logical_proc = setting(&set, "LogicalProc");
    assert_eq!(logical_proc.current, None);
    assert_eq!(logical_proc.state(), MachineBiosSettingState::Pending);
    assert_eq!(logical_proc.message, None);

    let got = get_settings(&env, machine_id).await;
    assert_eq!(got.desired_version, set.desired_version);
    let logical_proc = setting(&got, "LogicalProc");
    assert_eq!(logical_proc.current, None);
    assert_eq!(logical_proc.state(), MachineBiosSettingState::Pending);
    assert!(
        logical_proc
            .message
            .as_deref()
            .is_some_and(
                |message| message.starts_with("could not read current values: ")
                    && message.contains("the BMC is down")
            ),
        "{logical_proc:?}"
    );
    env.redfish_sim.clear_create_client_error();
    Ok(())
}

#[crate::sqlx_test]
async fn bios_settings_requests_are_validated(pool: sqlx::PgPool) -> eyre::Result<()> {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;
    let unknown = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [7u8; 32],
        MachineType::Host,
    );

    let dpu_id: MachineId = mh.dpu().id.into();
    let host_id: MachineId = mh.id.into();
    for (scenario, machine_id, settings, code) in [
        (
            "a missing machine id",
            None,
            HashMap::new(),
            Code::InvalidArgument,
        ),
        (
            "a DPU machine",
            Some(dpu_id),
            HashMap::new(),
            Code::InvalidArgument,
        ),
        (
            "a setting without a value",
            Some(host_id),
            HashMap::from([("LogicalProc".to_string(), prost_types::Value { kind: None })]),
            Code::InvalidArgument,
        ),
        (
            "an unknown machine",
            Some(unknown),
            HashMap::new(),
            Code::NotFound,
        ),
    ] {
        let status = env
            .api
            .set_machine_bios_settings(Request::new(SetMachineBiosSettingsRequest {
                machine_id,
                settings,
            }))
            .await
            .expect_err(scenario);
        assert_eq!(status.code(), code, "{scenario}: {status:?}");
    }
    Ok(())
}

async fn run_until_assigned_ready(env: &TestEnv, mh: &TestManagedHost) {
    for _ in 0..30 {
        if mh.host().db_machine(&env.pool).await.current_state()
            == &(ManagedHostState::Assigned {
                instance_state: InstanceState::Ready,
            })
        {
            return;
        }
        mh.network_configured(env).await;
        env.run_machine_state_controller_iteration().await;
    }
    panic!(
        "the instance did not return to Ready: {:?}",
        mh.host().db_machine(&env.pool).await.current_state()
    );
}

#[crate::sqlx_test]
async fn an_instance_takes_only_the_version_its_tenant_approved(
    pool: sqlx::PgPool,
) -> eyre::Result<()> {
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = create_managed_host(&env).await;
    let (instance, _) = mh
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build_and_return()
        .await;
    let machine_id: MachineId = mh.id.into();
    dell_host_bios(&env, json!({"LogicalProc": "Enabled"}));

    let first = set_settings(&env, machine_id, &[("LogicalProc", "Disabled")]).await?;
    for _ in 0..3 {
        env.run_machine_state_controller_iteration().await;
    }
    assert_eq!(
        mh.host().db_machine(&env.pool).await.current_state(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::Ready,
        },
        "an instance keeps running without the tenant's approval"
    );

    let checkpoint = env.redfish_sim.timepoint();
    let reboot = |apply_updates_on_reboot| {
        Request::new(InstancePowerRequest {
            instance_id: Some(instance.id),
            apply_updates_on_reboot,
            boot_with_custom_ipxe: false,
            operation: 0,
        })
    };
    env.api.invoke_instance_power(reboot(true)).await?;
    let second = set_settings(&env, machine_id, &[("LogicalProc", "Custom")]).await?;
    env.run_machine_state_controller_iteration().await;
    assert!(matches!(
        mh.host().db_machine(&env.pool).await.current_state(),
        ManagedHostState::Assigned {
            instance_state: InstanceState::HostPlatformConfiguration {
                platform_config_state: HostPlatformConfigurationState::UnlockHost { .. },
            },
        }
    ));
    run_until_assigned_ready(&env, &mh).await;

    let written = written_bios_settings(&env, &checkpoint);
    assert!(
        written
            .iter()
            .any(|written| written.get("LogicalProc") == Some(&json!("Disabled"))),
        "the approved version is written: {written:?}"
    );
    assert!(
        !written
            .iter()
            .any(|written| written.get("LogicalProc") == Some(&json!("Custom"))),
        "a version set after the approval waits for its own approval: {written:?}"
    );
    let reported = get_settings(&env, machine_id).await;
    assert_eq!(reported.applied_version, first.desired_version);
    assert_eq!(reported.desired_version, second.desired_version);
    assert_eq!(
        setting(&reported, "LogicalProc").state(),
        MachineBiosSettingState::Pending
    );

    let checkpoint = env.redfish_sim.timepoint();
    env.api
        .release_instance(Request::new(InstanceReleaseRequest {
            id: Some(instance.id),
            issue: None,
            is_repair_tenant: None,
            delete_attribution: None,
        }))
        .await?;
    for _ in 0..15 {
        if !written_bios_settings(&env, &checkpoint).is_empty() {
            break;
        }
        mh.network_configured(&env).await;
        env.run_machine_state_controller_iteration().await;
    }
    assert!(
        written_bios_settings(&env, &checkpoint)
            .iter()
            .any(|written| written.get("LogicalProc") == Some(&json!("Custom"))),
        "the release applies the latest version without an approval"
    );
    Ok(())
}
