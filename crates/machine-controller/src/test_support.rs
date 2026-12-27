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

use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::Router;
use bmc_backend::BackendBmc;
use bmc_mock::test_support::serve_https;
use bmc_runtime::{DriverConnector, DriverPools};
use carbide_redfish::nv_redfish::new_pool;
use carbide_secrets::MemoryCredentialStore;
use carbide_secrets::credentials::{CredentialKey, CredentialWriter, Credentials};
use carbide_utils::redfish::BmcAccessInfo;
use mac_address::MacAddress;
use model::site_explorer::EndpointExplorationReport;

pub(crate) const MOCK_BMC_PASSWORD: &str = "bmc-secret";

/// Connects the production driver selector to a test HTTPS endpoint using the
/// identity in `report` and a root credential held only in memory.
pub(crate) async fn connect_drivers_mock(
    name: &str,
    router: Router,
    report: EndpointExplorationReport,
) -> (bmc_mock::CombinedServer, BackendBmc) {
    connect_drivers_mock_with_rules(name, router, report, bmc_drivers::built_in_rules()).await
}

/// Uses the supplied selection rules when the test needs to distinguish a site
/// override from a bound driver's response.
pub(crate) async fn connect_drivers_mock_with_rules(
    name: &str,
    router: Router,
    report: EndpointExplorationReport,
    rules: bmc_drivers::Rules,
) -> (bmc_mock::CombinedServer, BackendBmc) {
    let (server, base_url) = serve_https(name, router);
    let pool = new_pool(Arc::new(ArcSwap::from_pointee(None)));
    let store = Arc::new(MemoryCredentialStore::default());
    let mac = MacAddress::new([2, 0, 0, 0, 0, 42]);
    store
        .set_credentials(
            &CredentialKey::BmcCredentials {
                credential_type: carbide_secrets::credentials::BmcCredentialType::BmcRoot {
                    bmc_mac_address: mac,
                },
            },
            &Credentials::new(bmc_mock::DUMMY_FACTORY_USERNAME, MOCK_BMC_PASSWORD),
        )
        .await
        .expect("seed bmc root");
    let drivers = DriverConnector::new(
        DriverPools {
            routed: pool.clone(),
            direct: pool,
        },
        store,
        name,
        rules,
        carbide_ipmi::test_support(),
        carbide_instrument::Instrumentation::noop(),
    )
    .expect("driver connector builds");
    let access = BmcAccessInfo {
        host: "127.0.0.1".to_string(),
        port: base_url.port(),
        mac_address: mac,
    };
    let connected = drivers
        .connect(&access, &report)
        .await
        .expect("drivers backend connects");
    (server, BackendBmc::from(connected))
}
