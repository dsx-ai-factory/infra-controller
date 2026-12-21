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
use std::sync::Arc;
use std::sync::atomic::Ordering;

use carbide_redfish::libredfish::test_support::RedfishSim;
use carbide_secrets::credentials::{
    BmcCredentialType, CredentialKey, CredentialReader, CredentialWriter, Credentials,
};
use carbide_test_harness::MockEndpointExplorer;
use carbide_test_harness::prelude::*;
use carbide_test_harness::test_support::fixture_config::FixtureDefault as _;
use mac_address::MacAddress;
use model::expected_machine::{ExpectedMachine, ExpectedMachineData};
use model::site_explorer::{EndpointExplorationError, ExploredEndpoint};
use model::test_support::{DpuConfig, ManagedHostConfig};
use tonic::Request;

async fn discover_bmc(
    pool: PgPool,
    mac: MacAddress,
) -> Result<(TestHarness, Arc<RedfishSim>, IpAddr), Box<dyn std::error::Error>> {
    let sim = Arc::new(RedfishSim::default());
    let env = TestHarness::builder(pool)
        .with_api_builder_fn({
            let sim = sim.clone();
            move |builder| builder.with_redfish_pool(sim)
        })
        .build()
        .await;
    let underlay = env
        .network_controller()
        .create_underlay_segment(&env.test_domain().await)
        .await;
    let ip: IpAddr = env
        .api()
        .discover_dhcp(
            rpc::forge::DhcpDiscovery::builder(mac, underlay.relay_address).tonic_request(),
        )
        .await?
        .into_inner()
        .address
        .parse()?;
    Ok((env, sim, ip))
}

#[sqlx_test]
async fn manual_exploration_requires_initialized_per_bmc_credentials(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let host = ManagedHostConfig::default();
    let mac = host.bmc_mac_address;
    let (env, sim, ip) = discover_bmc(pool, mac).await?;
    sim.set_enforce_auth(true);
    sim.seed_user("root", "retained-password");
    let mut txn = env.db_txn().await;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: mac,
            data: ExpectedMachineData {
                bmc_retain_credentials: Some(true),
                bmc_username: "root".to_string(),
                bmc_password: "retained-password".to_string(),
                ..Default::default()
            },
        },
    )
    .await?;
    db::explored_endpoints::insert(ip, &host.into(), false, &mut txn).await?;
    db::explored_endpoints::request_exploration_for_addresses(&[ip], &mut txn).await?;
    txn.commit().await?;

    assert_missing_bmc_credentials(&env, &sim, ip, mac).await
}

fn bmc_root_key(mac: MacAddress) -> CredentialKey {
    CredentialKey::BmcCredentials {
        credential_type: BmcCredentialType::BmcRoot {
            bmc_mac_address: mac,
        },
    }
}

async fn assert_missing_bmc_credentials(
    env: &TestHarness,
    sim: &RedfishSim,
    ip: IpAddr,
    mac: MacAddress,
) -> Result<(), Box<dyn std::error::Error>> {
    let before = explored_endpoint(env, ip).await?;
    let explore = env
        .api()
        .explore(Request::new(rpc::forge::BmcEndpointRequest {
            ip_address: ip.to_string(),
            mac_address: None,
        }))
        .await
        .unwrap_err();
    let refresh = env
        .api()
        .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
            ip_address: ip.to_string(),
        }))
        .await
        .unwrap_err();
    for error in [explore, refresh] {
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert!(error.message().contains("credential add-bmc"));
        assert!(error.message().contains(&mac.to_string()));
    }
    assert_eq!(explored_endpoint(env, ip).await?, before);
    assert!(sim.create_client_calls().is_empty());
    assert!(sim.auth_attempts().is_empty());
    assert_eq!(
        env.api()
            .credential_manager()
            .get_credentials(&bmc_root_key(mac))
            .await
            .unwrap(),
        None
    );
    Ok(())
}

#[sqlx_test]
async fn manual_exploration_leaves_detached_dpf_recovery_to_the_periodic_explorer(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use db::dpf_bmc_rotation as recovery;

    let dpu = DpuConfig::default();
    let mac = dpu.bmc_mac_address;
    let (env, sim, ip) = discover_bmc(pool.clone(), mac).await?;
    let host_id = model::test_support::machine_snapshot::host_machine_id();
    let operation_id = uuid::Uuid::new_v4();
    let mut txn = env.db_txn().await;
    db::explored_endpoints::insert(ip, &dpu.into(), false, &mut txn).await?;
    recovery::insert(
        &mut txn,
        &recovery::Recovery {
            device_mac: mac,
            operation_id,
            host_machine_id: host_id.to_string(),
            host_dpf_id: "02-00-00-00-00-10".to_string(),
            previous_version: Some(0),
            target_version: 1,
            patch_pending: false,
            detached: false,
        },
    )
    .await?;
    recovery::set_patch_pending(&mut txn, mac, operation_id, true).await?;
    recovery::detach(&mut txn, &host_id, &[mac]).await?;
    txn.commit().await?;

    assert_missing_bmc_credentials(&env, &sim, ip, mac).await?;

    // A stored password still cannot be used while DPF owns the credential.
    let store = env.api().credential_manager();
    let root = bmc_root_key(mac);
    let stored = Credentials::new("root", "stored-password");
    store.create_credentials(&root, &stored).await.unwrap();
    let baseline = explored_endpoint(&env, ip).await?;
    let error = env
        .api()
        .explore(Request::new(rpc::forge::BmcEndpointRequest {
            ip_address: ip.to_string(),
            mac_address: None,
        }))
        .await
        .expect_err("ad-hoc exploration cannot recover DPF credentials");
    assert_eq!(error.code(), tonic::Code::Internal);
    assert!(
        error
            .message()
            .contains("waiting for periodic credential recovery")
    );
    assert_eq!(
        explored_endpoint(&env, ip).await?.report_version,
        baseline.report_version
    );

    env.api()
        .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
            ip_address: ip.to_string(),
        }))
        .await?;
    let refreshed = explored_endpoint(&env, ip).await?;
    assert!(refreshed.report_version.version_nr() > baseline.report_version.version_nr());
    assert!(matches!(
        refreshed.report.last_exploration_error,
        Some(EndpointExplorationError::Other { details })
            if details.contains("waiting for periodic credential recovery")
    ));
    let pending = recovery::get(&pool, mac)
        .await?
        .expect("recovery must remain pending");
    assert_eq!(pending.operation_id, operation_id);
    assert!(pending.detached && pending.patch_pending);
    assert_eq!(store.get_credentials(&root).await.unwrap(), Some(stored));
    assert!(sim.create_client_calls().is_empty());
    assert!(sim.auth_attempts().is_empty());
    Ok(())
}

#[sqlx_test]
async fn test_manual_exploration_preserves_endpoint_results_when_sitewide_password_loading_fails(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let endpoint_explorer = MockEndpointExplorer::default();
    let env = TestHarness::builder(pool)
        .with_api_builder_fn({
            let endpoint_explorer = endpoint_explorer.clone();
            move |builder| builder.with_endpoint_explorer(endpoint_explorer)
        })
        .build()
        .await;
    let domain = env.test_domain().await;
    let network_controller = env.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    let admin_segment = network_controller.create_admin_segment(&domain).await;
    let site_explorer = env.default_test_site_explorer();
    let (mut mh, build_data) = env
        .managed_host_builder(&site_explorer, underlay_segment)
        .with_config(ManagedHostConfig::default())
        .with_dpu_primary_interfaces(admin_segment)
        .with_dpu_network_status_reported()
        .build()
        .await;
    mh.host.discover_primary_iface(admin_segment).await;
    mh.advance_to_converged_ready().await;
    let bmc_ip = build_data.host_bmc_ip();
    let initial = explored_endpoint(&env, bmc_ip).await?;
    let load_error = EndpointExplorationError::MissingCredentials {
        key: "machines/bmc/site/root".to_string(),
        cause: "site-wide password unavailable".to_string(),
    };
    endpoint_explorer.set_sitewide_bmc_password_result(Err(load_error));
    let sitewide_loads = &endpoint_explorer.sitewide_bmc_password_loads;
    let loads_before = sitewide_loads.load(Ordering::Relaxed);
    let probe_error = EndpointExplorationError::Unreachable {
        details: Some("test transport failure".to_string()),
    };

    for (scenario, endpoint_result) in [
        ("stored BMC credentials", Ok(initial.report.clone())),
        ("the inventory probe fails", Err(probe_error)),
    ] {
        let expected_error = endpoint_result.as_ref().err().cloned();
        endpoint_explorer.insert_endpoint_result(bmc_ip, endpoint_result);
        let baseline = explored_endpoint(&env, bmc_ip).await?;
        let calls_before = endpoint_explorer.explore_endpoint_call_count();
        let response = env
            .api()
            .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
                ip_address: bmc_ip.to_string(),
            }))
            .await?
            .into_inner();
        let refreshed = explored_endpoint(&env, bmc_ip).await?;
        assert!(
            refreshed.report_version.version_nr() > baseline.report_version.version_nr(),
            "{scenario}"
        );
        assert_eq!(
            refreshed.report.last_exploration_error, expected_error,
            "{scenario}"
        );
        assert_eq!(
            response
                .report
                .expect("refresh returns a report")
                .last_exploration_error
                .is_some(),
            expected_error.is_some(),
            "{scenario}"
        );

        let result = env
            .api()
            .explore(Request::new(rpc::forge::BmcEndpointRequest {
                ip_address: bmc_ip.to_string(),
                mac_address: None,
            }))
            .await;
        if expected_error.is_some() {
            let error = result.expect_err("ad-hoc exploration returns the endpoint error directly");
            assert_eq!(error.code(), tonic::Code::Internal, "{scenario}");
            assert!(
                error.message().contains("test transport failure"),
                "{scenario}: {error}"
            );
        } else {
            result?;
        }
        assert_eq!(
            endpoint_explorer.explore_endpoint_call_count(),
            calls_before + 2,
            "{scenario}: each manual request must reach the endpoint explorer"
        );
        assert_eq!(
            sitewide_loads.load(Ordering::Relaxed),
            loads_before,
            "{scenario}: manual requests must not load the site-wide password"
        );
        assert_eq!(
            explored_endpoint(&env, bmc_ip).await?.report_version,
            refreshed.report_version,
            "{scenario}: ad-hoc exploration must preserve the stored report"
        );
    }

    Ok(())
}

async fn explored_endpoint(
    env: &TestHarness,
    bmc_ip: IpAddr,
) -> Result<ExploredEndpoint, Box<dyn std::error::Error>> {
    let endpoint = db::explored_endpoints::find_all_by_ip(bmc_ip, &env.api().database_connection)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| format!("expected endpoint {bmc_ip} to exist"))?;
    Ok(endpoint)
}
