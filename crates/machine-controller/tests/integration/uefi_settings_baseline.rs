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

use std::sync::{Arc, Mutex};

use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::map_response;
use axum::response::Response;
use axum::routing::{patch, post};
use axum::{Json, Router};
use bmc_mock::injection::{Action, InjectionStore, Rule, RuleId, Selector, injection_router};
use bmc_mock::test_support::{lenovo_thinksystem_sr670_router, serve_https};
use carbide_test_harness::prelude::*;
use carbide_test_harness::test_support::fixture_config::FixtureDefault as _;
use model::machine::{MachineState, ManagedHostState};
use model::test_support::ManagedHostConfig;
use model::uefi_settings::UefiSettingsDocument;
use serde_json::{Value, json};

use crate::env::Env;

const CLASS: &str = "lenovo_thinksystem-sr670";
const BIOS_SETTINGS: &str = "/redfish/v1/Systems/1/Bios/Pending";
const SYSTEM_SETTINGS: &str = "/redfish/v1/Systems/1/Pending";

type Writes = Arc<Mutex<Vec<Value>>>;

async fn as_json(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

fn pending(path: &str) -> Value {
    json!({"@odata.id": path, "Id": "Pending", "Name": "Pending"})
}

fn recorded() -> Router {
    lenovo_thinksystem_sr670_router().layer(map_response(as_json))
}

fn lenovo_xcc(writes: Writes) -> Router {
    let injection = Arc::new(InjectionStore::new());
    for (path, unlocked) in [
        (
            "/redfish/v1/Managers/1",
            json!({"Oem": {"Lenovo": {"KCSEnabled": true}}}),
        ),
        (
            "/redfish/v1/Managers/1/Oem/Lenovo/Security",
            json!({"Configurator": {"FWRollback": "Enabled"}}),
        ),
        (
            "/redfish/v1/Managers/1/EthernetInterfaces/ToHost",
            json!({"InterfaceEnabled": true}),
        ),
        (
            "/redfish/v1/Systems/1",
            json!({"Oem": {"Lenovo": {"FrontPanelUSB": {"FPMode": "Shared"}}}}),
        ),
    ] {
        injection.upsert(Rule {
            id: RuleId::from(path),
            selector: Selector::Path {
                method: None,
                glob: path.to_string(),
            },
            action: Action::JsonMerge(unlocked),
            remaining: None,
        });
    }
    let router = Router::new()
        .route(
            BIOS_SETTINGS,
            patch(move |Json(body): Json<Value>| async move {
                writes.lock().unwrap().push(body);
                Json(pending(BIOS_SETTINGS))
            })
            .fallback_service(recorded()),
        )
        .route(
            SYSTEM_SETTINGS,
            patch(|| async { Json(pending(SYSTEM_SETTINGS)) }).fallback_service(recorded()),
        )
        .route(
            "/redfish/v1/Systems/1/Actions/ComputerSystem.Reset",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .fallback_service(recorded());
    injection_router(router, injection)
}

fn driver_connector(port: u16) -> bmc_backend::BmcConnector {
    let pool =
        carbide_redfish::nv_redfish::new_pool(Arc::new(arc_swap::ArcSwap::from_pointee(Some(
            carbide_utils::HostPortPair::HostAndPort("127.0.0.1".into(), port),
        ))));
    let credentials = Arc::new(
        carbide_secrets::test_support::credentials::TestCredentialManager::new(
            carbide_secrets::credentials::Credentials::UsernamePassword {
                username: "root".into(),
                password: "password".into(),
            },
        ),
    );
    let connector = bmc_runtime::DriverConnector::new(
        bmc_runtime::DriverPools {
            routed: pool.clone(),
            direct: pool,
        },
        credentials,
        "uefi-settings-baseline-test",
        bmc_drivers::built_in_rules(),
        carbide_ipmi::test_support(),
        carbide_instrument::Instrumentation::noop(),
    )
    .unwrap();
    bmc_backend::BmcConnector::Drivers(Arc::new(connector))
}

async fn record_lenovo_endpoint(env: &Env, address: std::net::IpAddr) {
    let mut txn = env.test_harness.db_txn().await;
    let endpoint = db::explored_endpoints::find_by_ips(txn.as_mut(), vec![address])
        .await
        .unwrap()
        .pop()
        .unwrap();
    let mut report = endpoint.report;
    report.hardware_class = Some(CLASS.to_string());
    report
        .service_root
        .get_or_insert_with(Default::default)
        .vendor = Some("Lenovo".into());
    for manager in &mut report.managers {
        manager.id = "1".into();
    }
    report.systems = vec![model::site_explorer::ComputerSystem {
        id: "1".into(),
        manufacturer: Some("Lenovo".into()),
        model: Some("ThinkSystem SR670".into()),
        ..Default::default()
    }];
    assert_eq!(
        db::explored_endpoints::try_update(
            address,
            endpoint.report_version,
            &report,
            endpoint.waiting_for_explorer_refresh,
            txn.as_mut(),
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();
}

#[sqlx_test]
async fn a_free_host_gets_its_baseline_through_the_drivers(pool: PgPool) {
    let writes = Writes::default();
    let (_bmc, url) = serve_https("uefi-settings-baseline", lenovo_xcc(writes.clone()));
    let mut env = Env::builder(pool)
        .with_bmc_connector(driver_connector(url.port().unwrap()))
        .build()
        .await;

    let domain = env.test_harness.test_domain().await;
    let network = env.test_harness.network_controller();
    let underlay = network.create_underlay_segment(&domain).await;
    network.create_admin_segment(&domain).await;
    let explorer = env.test_harness.default_test_site_explorer();
    let mh = env
        .test_harness
        .managed_host_builder(&explorer, underlay)
        .with_config(ManagedHostConfig {
            vendor: Some(bmc_vendor::BMCVendor::Lenovo),
            ..ManagedHostConfig::default()
        })
        .build()
        .await
        .0;
    let host = mh.host.machine().await;
    record_lenovo_endpoint(&env, host.status.bmc_info.ip.unwrap()).await;

    let mut txn = env.test_harness.db_txn().await;
    db::uefi_settings_baseline::create(
        txn.as_mut(),
        CLASS,
        &UefiSettingsDocument {
            attributes: serde_json::from_value(json!({
                "Processors_SNC": "Enabled",
                "OperatingModes_ChooseOperatingMode": "MaximumPerformance",
                "BootModes_SystemBootMode": "LegacyMode",
                "Vendor_SettingThisBiosLacks": "On",
            }))
            .unwrap(),
        },
        "test",
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    mh.advance_state(ManagedHostState::HostInit {
        machine_state: MachineState::WaitingForPlatformConfiguration { retry_count: 0 },
    })
    .await;
    env.run_single_iteration().await;
    assert_ne!(
        mh.host.machine().await.state.value,
        ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForPlatformConfiguration { retry_count: 0 },
        },
        "the platform settings were applied"
    );

    let written: serde_json::Map<String, Value> = writes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|body| body["Attributes"].as_object().cloned())
        .flatten()
        .collect();
    assert_eq!(written.get("Processors_SNC"), Some(&json!("Enabled")));
    assert_eq!(
        written.get("OperatingModes_ChooseOperatingMode"),
        Some(&json!("MaximumPerformance"))
    );
    assert!(!written.contains_key("Vendor_SettingThisBiosLacks"));
    assert_ne!(
        written.get("BootModes_SystemBootMode"),
        Some(&json!("LegacyMode"))
    );
}
