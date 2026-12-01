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

use ::rpc::forge as rpc;
use ::rpc::forge::forge_server::Forge;
use model::site_explorer::{EndpointExplorationReport, ServiceRoot};
use prost_types::value::Kind;
use tonic::{Code, Request};

use crate::cfg::file::BmcBackend;
use crate::test_support::fixture_config::MOCK_HOST_HARDWARE_CLASS;
use crate::tests::common::api_fixtures::instance::{
    default_os_config, default_tenant_config, single_interface_network_config,
};
use crate::tests::common::api_fixtures::{
    TestEnv, TestEnvOverrides, create_managed_host, create_test_env_with_overrides, get_config,
};

const CLASS: &str = "lenovo_thinksystem-sr675-v3";

async fn test_env(pool: sqlx::PgPool, bmc_backend: BmcBackend) -> TestEnv {
    let mut config = get_config();
    config.bmc_backend = bmc_backend;
    create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await
}

async fn explored(env: &TestEnv, address: &str, hardware_class: &str, vendor: Option<&str>) {
    let report = EndpointExplorationReport {
        hardware_class: Some(hardware_class.to_string()),
        service_root: vendor.map(|vendor| ServiceRoot {
            vendor: Some(vendor.to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut txn = env.db_txn().await;
    db::explored_endpoints::insert(address.parse().unwrap(), &report, false, &mut txn)
        .await
        .unwrap();
    txn.commit().await.unwrap();
}

fn settings(entries: &[(&str, Kind)]) -> HashMap<String, prost_types::Value> {
    entries
        .iter()
        .map(|(name, kind)| {
            (
                name.to_string(),
                prost_types::Value {
                    kind: Some(kind.clone()),
                },
            )
        })
        .collect()
}

fn numa() -> HashMap<String, prost_types::Value> {
    settings(&[
        (
            "Memory_NUMANodesPerSocket",
            Kind::StringValue("NPS4".into()),
        ),
        ("Processors_SMT", Kind::BoolValue(true)),
        ("Power_CStateLimit", Kind::NumberValue(2.0)),
    ])
}

async fn create(
    env: &TestEnv,
    hardware_class: &str,
    settings: HashMap<String, prost_types::Value>,
) -> Result<rpc::UefiSettingsBaseline, tonic::Status> {
    env.api
        .create_uefi_settings_baseline(Request::new(rpc::CreateUefiSettingsBaselineRequest {
            hardware_class: hardware_class.to_string(),
            settings,
        }))
        .await
        .map(tonic::Response::into_inner)
}

async fn update(
    env: &TestEnv,
    hardware_class: &str,
    settings: HashMap<String, prost_types::Value>,
    if_version_match: Option<String>,
) -> Result<rpc::UefiSettingsBaseline, tonic::Status> {
    env.api
        .update_uefi_settings_baseline(Request::new(rpc::UpdateUefiSettingsBaselineRequest {
            hardware_class: hardware_class.to_string(),
            settings,
            if_version_match,
        }))
        .await
        .map(tonic::Response::into_inner)
}

async fn delete(
    env: &TestEnv,
    hardware_class: &str,
    if_version_match: Option<String>,
) -> Result<(), tonic::Status> {
    env.api
        .delete_uefi_settings_baseline(Request::new(rpc::DeleteUefiSettingsBaselineRequest {
            hardware_class: hardware_class.to_string(),
            if_version_match,
        }))
        .await
        .map(|_| ())
}

async fn fixed(
    env: &TestEnv,
    hardware_class: &str,
) -> Result<rpc::UefiSettingsFixedSettings, tonic::Status> {
    env.api
        .get_uefi_settings_fixed_settings(Request::new(rpc::GetUefiSettingsFixedSettingsRequest {
            hardware_class: hardware_class.to_string(),
        }))
        .await
        .map(tonic::Response::into_inner)
}

fn exact(name: &str) -> rpc::UefiSettingPattern {
    rpc::UefiSettingPattern {
        kind: rpc::UefiSettingPatternKind::Exact.into(),
        value: name.to_string(),
    }
}

#[crate::sqlx_test]
async fn a_baseline_round_trips_and_honours_the_version_the_caller_read(pool: sqlx::PgPool) {
    let env = test_env(pool, BmcBackend::Drivers).await;
    explored(&env, "192.0.2.10", CLASS, Some("Lenovo")).await;

    let created = create(&env, CLASS, numa()).await.unwrap();
    assert_eq!(created.hardware_class, CLASS);
    assert_eq!(created.settings, numa());
    assert!(!created.version.is_empty());
    assert!(!created.updated_by.is_empty());
    assert_eq!(
        create(&env, CLASS, numa()).await.unwrap_err().code(),
        Code::AlreadyExists
    );

    let fetched = env
        .api
        .get_uefi_settings_baseline(Request::new(rpc::GetUefiSettingsBaselineRequest {
            hardware_class: CLASS.to_string(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(fetched, created);
    let listed = env
        .api
        .list_uefi_settings_baselines(Request::new(()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.baselines, std::slice::from_ref(&created));

    let replacement = settings(&[(
        "Memory_NUMANodesPerSocket",
        Kind::StringValue("NPS1".into()),
    )]);
    let updated = update(&env, CLASS, replacement.clone(), None)
        .await
        .unwrap();
    assert_eq!(updated.settings, replacement);
    assert_ne!(updated.version, created.version);
    assert_eq!(
        update(&env, CLASS, numa(), Some(created.version.clone()))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    let current = update(&env, CLASS, numa(), Some(updated.version.clone()))
        .await
        .unwrap();
    assert_eq!(current.settings, numa());

    assert_eq!(
        delete(&env, CLASS, Some(updated.version))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    delete(&env, CLASS, Some(current.version)).await.unwrap();
    assert_eq!(
        delete(&env, CLASS, None).await.unwrap_err().code(),
        Code::NotFound
    );
    assert!(
        env.api
            .list_uefi_settings_baselines(Request::new(()))
            .await
            .unwrap()
            .into_inner()
            .baselines
            .is_empty()
    );
}

#[crate::sqlx_test]
async fn settings_the_drivers_own_are_refused(pool: sqlx::PgPool) {
    let env = test_env(pool, BmcBackend::Drivers).await;
    explored(&env, "192.0.2.10", CLASS, Some("Lenovo")).await;

    for (owner, name) in [
        ("BIOS", "BootModes_SystemBootMode"),
        ("BIOS TPM clear", "TrustedComputingGroup_DeviceOperation"),
        ("console", "DevicesandIOPorts_SPRedirection"),
    ] {
        let mut refused = numa();
        refused.insert(
            name.to_string(),
            prost_types::Value {
                kind: Some(Kind::StringValue("x".into())),
            },
        );
        let error = create(&env, CLASS, refused).await.unwrap_err();
        assert_eq!(error.code(), Code::InvalidArgument, "{owner}");
        assert!(error.message().contains(name), "{owner}: {error:?}");
    }

    create(&env, CLASS, numa()).await.unwrap();
    let error = update(
        &env,
        CLASS,
        settings(&[(
            "BootModes_InfiniteBootRetry",
            Kind::StringValue("Disabled".into()),
        )]),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(error.message().contains("BootModes_InfiniteBootRetry"));
}

#[crate::sqlx_test]
async fn a_bmc_without_a_resolved_driver_refuses_the_baseline(pool: sqlx::PgPool) {
    let mut config = get_config();
    config.bmc_backend = BmcBackend::Drivers;
    config.bmc_driver_rules = ["site-console-a", "site-console-b"]
        .map(|id| {
            serde_json::from_value(serde_json::json!({
                "id": id,
                "matchers": [{
                    "field": "service_root_vendor",
                    "pattern": {"kind": "exact", "value": "Acme"},
                }],
                "selections": {"console": "unsupported"},
            }))
            .unwrap()
        })
        .into();
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    explored(&env, "192.0.2.20", CLASS, Some("Acme")).await;
    let reason = "cannot tell which UEFI settings NICo's drivers own on hardware class \
                  'lenovo_thinksystem-sr675-v3': NICo cannot resolve a driver for console on BMC \
                  192.0.2.20 (vendor Acme, model unknown): ambiguous console selection at \
                  precedence DeploymentOverride: [\"site-console-a\", \"site-console-b\"]. Add a \
                  bmc_driver_rules entry that selects a driver for console; `nico-admin-cli \
                  site-explorer drivers 192.0.2.20` shows how each driver was chosen";

    let error = create(&env, CLASS, numa()).await.unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert_eq!(error.message(), reason);
    let error = fixed(&env, CLASS).await.unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert_eq!(error.message(), reason);
}

#[crate::sqlx_test]
async fn fixed_settings_unite_what_the_drivers_own_across_the_class(pool: sqlx::PgPool) {
    let env = test_env(pool, BmcBackend::Drivers).await;
    explored(&env, "192.0.2.10", CLASS, Some("Lenovo")).await;

    let lenovo = fixed(&env, CLASS).await.unwrap();
    assert_eq!(lenovo.hardware_class, CLASS);
    for name in [
        "BootModes_SystemBootMode",
        "TrustedComputingGroup_DeviceOperation",
        "DevicesandIOPorts_SPRedirection",
    ] {
        assert!(lenovo.settings.contains(&exact(name)), "{name}");
    }
    assert!(
        lenovo
            .settings
            .windows(2)
            .all(|pair| pair[0].value < pair[1].value)
    );

    explored(&env, "192.0.2.11", CLASS, Some("Supermicro")).await;
    let united = fixed(&env, CLASS).await.unwrap();
    assert!(
        lenovo
            .settings
            .iter()
            .all(|setting| united.settings.contains(setting))
    );
    assert!(
        united
            .settings
            .iter()
            .any(|setting| setting.kind() == rpc::UefiSettingPatternKind::Prefix)
    );

    assert_eq!(
        fixed(&env, "dell-inc_poweredge-r750")
            .await
            .unwrap_err()
            .code(),
        Code::NotFound
    );
    for hardware_class in ["any", "unknown_nomodel", "Not A Class"] {
        assert_eq!(
            fixed(&env, hardware_class).await.unwrap_err().code(),
            Code::InvalidArgument,
            "{hardware_class}"
        );
    }
}

#[crate::sqlx_test]
async fn a_baseline_names_one_recorded_and_identified_hardware_class(pool: sqlx::PgPool) {
    let env = test_env(pool, BmcBackend::Drivers).await;
    explored(&env, "192.0.2.10", "unknown_nomodel", None).await;

    for hardware_class in [
        "any",
        "unknown_nomodel",
        "lenovo_thinksystem-sr680a-v3",
        "Not A Class",
    ] {
        assert_eq!(
            create(&env, hardware_class, numa())
                .await
                .unwrap_err()
                .code(),
            Code::InvalidArgument,
            "{hardware_class}"
        );
    }
    assert_eq!(
        update(&env, "unknown_nomodel", numa(), None)
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    assert_eq!(
        create(
            &env,
            CLASS,
            settings(&[("Fraction", Kind::NumberValue(0.5))])
        )
        .await
        .unwrap_err()
        .code(),
        Code::InvalidArgument
    );
}

#[crate::sqlx_test]
async fn a_libredfish_site_does_not_support_baselines(pool: sqlx::PgPool) {
    let env = test_env(pool, BmcBackend::Libredfish).await;
    explored(&env, "192.0.2.10", CLASS, Some("Lenovo")).await;

    for error in [
        create(&env, CLASS, numa()).await.unwrap_err(),
        update(&env, CLASS, numa(), None).await.unwrap_err(),
        delete(&env, CLASS, None).await.unwrap_err(),
        fixed(&env, CLASS).await.unwrap_err(),
    ] {
        assert_eq!(error.code(), Code::Unimplemented);
        assert_eq!(
            error.message(),
            "UEFI settings baselines are not supported on this site: it uses the libredfish \
             BMC backend; set bmc_backend = \"drivers\""
        );
    }
    assert!(
        env.api
            .list_uefi_settings_baselines(Request::new(()))
            .await
            .unwrap()
            .into_inner()
            .baselines
            .is_empty()
    );
}

#[crate::sqlx_test]
async fn delete_waits_for_an_allocated_instance_that_has_not_started(pool: sqlx::PgPool) {
    let env = test_env(pool, BmcBackend::Drivers).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let host = create_managed_host(&env).await;

    env.api
        .allocate_instance(Request::new(rpc::InstanceAllocationRequest {
            instance_id: None,
            machine_id: Some(host.host().id),
            instance_type_id: None,
            config: Some(rpc::InstanceConfig {
                tenant: Some(default_tenant_config()),
                os: Some(default_os_config()),
                network: Some(single_interface_network_config(segment_id)),
                ..Default::default()
            }),
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }))
        .await
        .unwrap();
    create(&env, MOCK_HOST_HARDWARE_CLASS, numa())
        .await
        .unwrap();

    let error = delete(&env, MOCK_HOST_HARDWARE_CLASS, None)
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(error.message().contains("allocated instances"), "{error:?}");
}

#[crate::sqlx_test]
async fn delete_waits_until_a_running_instance_is_released(pool: sqlx::PgPool) {
    let env = test_env(pool, BmcBackend::Drivers).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    create(&env, MOCK_HOST_HARDWARE_CLASS, numa())
        .await
        .unwrap();

    assert_eq!(
        delete(&env, MOCK_HOST_HARDWARE_CLASS, None)
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );

    host.delete_instance(&env, instance.id).await;
    delete(&env, MOCK_HOST_HARDWARE_CLASS, None).await.unwrap();
}
