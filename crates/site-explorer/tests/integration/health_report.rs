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
use std::time::Duration;

use carbide_site_explorer::config::SiteExplorerConfig;
use carbide_site_explorer::test_support::{MockEndpointExplorer, TestSiteExplorer};
use carbide_site_explorer::{EndpointExplorationService, SiteExplorer};
use carbide_test_harness::prelude::*;
use carbide_uuid::machine::MachineId;
use db::TransactionVending as _;
use model::expected_machine::{ExpectedMachine, ExpectedMachineData};
use model::machine::machine_search_config::MachineSearchConfig;
use model::site_explorer::{
    EndpointExplorationError, EndpointExplorationReport, EndpointType, PowerState,
};
use rpc::forge::forge_server::Forge;
use tonic::Request;

fn site_explorer_config() -> SiteExplorerConfig {
    SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    }
}

fn health_site_explorer_config() -> SiteExplorerConfig {
    SiteExplorerConfig {
        create_power_shelves: Arc::new(true.into()),
        power_shelves_created_per_run: 1,
        create_switches: Arc::new(true.into()),
        switches_created_per_run: 1,
        ..site_explorer_config()
    }
}

fn test_site_explorer(
    test_harness: &TestHarness,
    explorer_config: SiteExplorerConfig,
) -> TestSiteExplorer {
    let endpoint_explorer = Arc::new(MockEndpointExplorer::default());
    let api = test_harness.api();
    let endpoint_exploration_service = Arc::new(EndpointExplorationService::new(
        api.database_connection.clone(),
        endpoint_explorer.clone(),
        Arc::new(api.runtime_config.get_firmware_config()),
    ));
    let site_explorer = SiteExplorer::new(
        api.database_connection.clone(),
        explorer_config,
        test_harness.test_meter.meter(),
        endpoint_exploration_service,
        api.test_bmc_credential_reconciler(),
        endpoint_explorer.clone(),
        Default::default(),
        api.common_pools().clone(),
        api.work_lock_manager_handle(),
        api.runtime_config.rack_profiles.clone(),
        None,
        api.credential_manager().clone(),
        false,
        api.instrumentation().clone(),
    );
    TestSiteExplorer::new(site_explorer, endpoint_explorer)
}

async fn find_machine(
    api: &Api,
    machine_id: MachineId,
) -> Result<rpc::forge::Machine, Box<dyn std::error::Error>> {
    let mut machines = api
        .find_machines_by_ids(Request::new(rpc::forge::MachinesByIdsRequest {
            machine_ids: vec![machine_id],
            include_history: true,
        }))
        .await?
        .into_inner()
        .machines;
    assert_eq!(machines.len(), 1);

    Ok(machines.remove(0))
}

/// Reads Site Explorer's persisted report before the public health projection can merge duplicate alerts.
async fn stored_explorer_report(
    pool: &PgPool,
    machine_id: MachineId,
) -> Result<Option<health_report::HealthReport>, Box<dyn std::error::Error>> {
    Ok(
        db::machine::find_one(pool, &machine_id, MachineSearchConfig::default())
            .await?
            .expect("the managed host remains saved")
            .site_explorer_health_report()
            .cloned(),
    )
}

/// Uses the public allocation paths so both families belong to one managed
/// underlay and the existing BMC interface keeps its machine association.
async fn add_ipv6_bmc_address(
    api: &Api,
    pool: &PgPool,
    ipv4: IpAddr,
    ipv6: IpAddr,
) -> Result<(), Box<dyn std::error::Error>> {
    let interface = db::machine_interface_address::find_by_address(pool, ipv4)
        .await?
        .expect("the host has a BMC interface");
    api.add_network_segment_prefix(Request::new(rpc::forge::AddNetworkSegmentPrefixRequest {
        network_segment_id: Some(interface.segment_id),
        prefix: "2001:db8::/64".to_string(),
        ..Default::default()
    }))
    .await?;
    api.assign_static_address(Request::new(rpc::forge::AssignStaticAddressRequest {
        interface_id: Some(interface.id),
        ip_address: ipv6.to_string(),
    }))
    .await?;
    Ok(())
}

#[sqlx_test]
async fn test_site_explorer_health_report(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let test_harness = TestHarness::builder(pool.clone())
        .with_sitewide_bmc_credentials()
        .with_resource_pools(ResourcePoolBuilder::default().build())
        .build()
        .await;
    let domain = test_harness.test_domain().await;
    let network_controller = test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    network_controller.create_admin_segment(&domain).await;
    let explorer = test_site_explorer(&test_harness, health_site_explorer_config());

    // Start with successful site explorer iterations to update
    // ExploredEndpoints with valid info and create the managed host.
    // Site Explorer needs to run against BMC IPs on an underlay segment. The
    // old api-core fixture mutated a tenant segment into underlay for this;
    // TestHarness creates an underlay segment directly.
    let (created_host, build_data) = test_harness
        .managed_host_builder(&explorer, underlay_segment)
        .with_dpu_network_status_reported()
        .build()
        .await;
    let host_bmc_ip = build_data.host_bmc_ip();

    let host_machine = find_machine(test_harness.api(), created_host.host.id.into()).await?;
    let alerts = &host_machine
        .status
        .as_ref()
        .and_then(|status| status.health.as_ref())
        .unwrap()
        .alerts;
    assert!(
        alerts.is_empty(),
        "expected no health alerts after successful exploration, got: {alerts:#?}"
    );

    // Now mark the Machine as unreachable. A health alert should be emitted
    explorer.insert_endpoint_result(
        host_bmc_ip,
        Err(EndpointExplorationError::Unreachable { details: None }),
    );

    explorer.run_single_iteration().await?;

    let host_machine = find_machine(test_harness.api(), created_host.host.id.into()).await?;

    let mut alerts = host_machine
        .status
        .as_ref()
        .and_then(|status| status.health.as_ref())
        .unwrap()
        .alerts
        .clone();
    assert_eq!(
        alerts.len(),
        1,
        "expected exactly one health alert after failed exploration, got: {alerts:#?}"
    );
    for alert in alerts.iter_mut() {
        assert!(alert.in_alert_since.is_some());
        alert.in_alert_since = None;
    }
    alerts
        .sort_by(|alert1, alert2| (&alert1.id, &alert1.target).cmp(&(&alert2.id, &alert2.target)));
    assert_eq!(
        alerts,
        vec![rpc::health::HealthProbeAlert {
            id: "BmcExplorationFailure".to_string(),
            target: Some(host_bmc_ip.to_string()),
            in_alert_since: None,
            message: "Endpoint exploration failed: the endpoint was not reachable due to a generic network issue: None"
                .to_string(),
            tenant_message: None,
            classifications: vec!["PreventAllocations".to_string()]
        }]
    );

    let stored_site_explorer_report =
        db::machine::find_one(&pool, &created_host.host.id, MachineSearchConfig::default())
            .await?
            .unwrap()
            .site_explorer_health_report()
            .cloned()
            .unwrap();

    // A steady-state pass with the same endpoint result should not rewrite the
    // site-explorer merge report.
    explorer.run_single_iteration().await?;

    let next_site_explorer_report =
        db::machine::find_one(&pool, &created_host.host.id, MachineSearchConfig::default())
            .await?
            .unwrap()
            .site_explorer_health_report()
            .cloned()
            .unwrap();
    assert_eq!(next_site_explorer_report, stored_site_explorer_report);

    Ok(())
}

/// A transient IPv4 timeout must not inherit an IPv6 refusal's severity or start time.
/// Repeated audits retain both diagnoses until the corresponding endpoints recover.
#[sqlx_test]
async fn test_dual_stack_bmc_health_preserves_active_alerts(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let test_harness = TestHarness::builder(pool.clone())
        .with_sitewide_bmc_credentials()
        .with_resource_pools(ResourcePoolBuilder::default().build())
        .build()
        .await;
    let domain = test_harness.test_domain().await;
    let network_controller = test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    network_controller.create_admin_segment(&domain).await;
    let explorer = test_site_explorer(
        &test_harness,
        SiteExplorerConfig {
            // All three IPv4 timeouts below remain transient, even as their count increases.
            exploration_timeouts_before_prevent_allocations: 4,
            ..health_site_explorer_config()
        },
    );
    let (created_host, build_data) = test_harness
        .managed_host_builder(&explorer, underlay_segment)
        .with_dpu_network_status_reported()
        .build()
        .await;
    let ipv4 = build_data.host_bmc_ip();
    let ipv6 = "2001:db8::20".parse()?;
    let successful_report = db::explored_endpoints::find_report_by_ip(&pool, ipv4)
        .await?
        .expect("the ingested host has a BMC report");
    add_ipv6_bmc_address(test_harness.api(), &pool, ipv4, ipv6).await?;
    explorer.insert_endpoints(vec![(ipv6, successful_report.clone())]);
    explorer.run_single_iteration().await?;

    let ipv4_timeout = EndpointExplorationError::ConnectionTimeout {
        details: "IPv4 chassis query".to_string(),
        consecutive_count: 1,
        firmware_inventory_only: false,
    };
    let ipv6_refusal = EndpointExplorationError::ConnectionRefused {
        details: "Redfish listener refused the probe".to_string(),
    };
    // Give the real IPv6-only failure a known historical start so matching alerts by ID
    // alone cannot pass merely because the two probes happened close together.
    explorer.insert_endpoint_result(ipv6, Err(ipv6_refusal.clone()));
    explorer.run_single_iteration().await?;
    let machine_id = created_host.host.id.into();
    let mut ipv6_only = stored_explorer_report(&pool, machine_id)
        .await?
        .expect("the IPv6 refusal was persisted even though IPv4 is healthy");
    let [alert] = ipv6_only.alerts.as_mut_slice() else {
        panic!("expected only the IPv6 refusal, got {ipv6_only:?}");
    };
    assert_eq!(alert.target, Some(ipv6.to_string()));
    alert.in_alert_since = Some(chrono::DateTime::UNIX_EPOCH);
    let mut txn = pool.txn_begin().await?;
    db::machine::update_site_explorer_health_report(txn.as_pgconn(), &machine_id, &ipv6_only)
        .await?;
    txn.commit().await?;

    let mut previous_report = Some(ipv6_only);
    for (scenario, failing_addresses) in [
        // A healthy IPv4 alias must not clear the persistent IPv6 failure on the next audit.
        ("unchanged IPv6 failure", vec![ipv6]),
        // The new IPv4 failure shares the alert ID, but not the target, severity, or start.
        ("both addresses fail", vec![ipv4, ipv6]),
        // A second timeout is still transient; the raw two-alert report should not change.
        ("unchanged dual failure", vec![ipv4, ipv6]),
        // Only the recovered target disappears.
        ("IPv6 recovers", vec![ipv4]),
        // Remove the stored Site Explorer report when its last alert clears.
        ("IPv4 also recovers", vec![]),
        // Healthy probes must not recreate an empty report.
        ("both stay healthy", vec![]),
    ] {
        for (address, failure) in [(ipv4, &ipv4_timeout), (ipv6, &ipv6_refusal)] {
            explorer.insert_endpoint_result(
                address,
                if failing_addresses.contains(&address) {
                    Err(failure.clone())
                } else {
                    Ok(successful_report.clone())
                },
            );
        }
        let previous_call_count = explorer.endpoint_explorer().explore_endpoint_call_count();
        explorer.run_single_iteration().await?;
        {
            let calls = explorer
                .endpoint_explorer()
                .explore_endpoint_calls
                .lock()
                .unwrap();
            for address in [ipv4, ipv6] {
                assert!(
                    calls[previous_call_count..]
                        .iter()
                        .any(|call| call.ip_address == address),
                    "{scenario}: {address} was not probed"
                );
            }
        }

        let report = stored_explorer_report(&pool, machine_id).await?;
        if failing_addresses.is_empty() {
            assert!(
                report.is_none(),
                "{scenario}: the recovered report was not removed"
            );
        }
        let alerts = report
            .as_ref()
            .map_or(&[][..], |report| report.alerts.as_slice());
        let expected_targets: Vec<_> = failing_addresses
            .iter()
            .map(|address| Some(address.to_string()))
            .collect();
        assert_eq!(
            alerts
                .iter()
                .map(|alert| alert.target.clone())
                .collect::<Vec<_>>(),
            expected_targets,
            "{scenario}"
        );
        for (alert, address) in alerts.iter().zip(&failing_addresses) {
            assert_eq!(alert.id.as_str(), "BmcExplorationFailure", "{scenario}");
            let failure = if *address == ipv4 {
                assert!(alert.classifications.is_empty(), "{scenario}: {alert:?}");
                assert!(
                    alert.in_alert_since > Some(chrono::DateTime::UNIX_EPOCH),
                    "{scenario}: {alert:?}"
                );
                &ipv4_timeout
            } else {
                assert_eq!(
                    alert.classifications,
                    vec![health_report::HealthAlertClassification::prevent_allocations()],
                    "{scenario}"
                );
                assert_eq!(
                    alert.in_alert_since,
                    Some(chrono::DateTime::UNIX_EPOCH),
                    "{scenario}"
                );
                &ipv6_refusal
            };
            assert_eq!(
                alert.message,
                format!("Endpoint exploration failed: {failure}"),
                "{scenario}"
            );
            if let Some(previous) = previous_report.as_ref().and_then(|report| {
                report
                    .alerts
                    .iter()
                    .find(|previous| previous.id == alert.id && previous.target == alert.target)
            }) {
                assert_eq!(alert.in_alert_since, previous.in_alert_since, "{scenario}");
            }
        }
        let previous_targets = previous_report.as_ref().map_or_else(Vec::new, |report| {
            report
                .alerts
                .iter()
                .map(|alert| alert.target.clone())
                .collect()
        });
        if previous_targets == expected_targets {
            assert_eq!(
                report.as_ref(),
                previous_report.as_ref(),
                "{scenario}: unchanged health was rewritten"
            );
        }
        previous_report = report;
    }
    Ok(())
}

/// A BMC that times out only prevents allocations once
/// `exploration_timeouts_before_prevent_allocations` explorations in a row timed out.
#[sqlx_test]
async fn test_site_explorer_timeouts_prevent_allocations_after_threshold(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let test_harness = TestHarness::builder(pool.clone())
        .with_sitewide_bmc_credentials()
        .with_resource_pools(ResourcePoolBuilder::default().build())
        .build()
        .await;
    let domain = test_harness.test_domain().await;
    let network_controller = test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    network_controller.create_admin_segment(&domain).await;
    let explorer = test_site_explorer(
        &test_harness,
        SiteExplorerConfig {
            exploration_timeouts_before_prevent_allocations: 2,
            ..health_site_explorer_config()
        },
    );
    let (created_host, build_data) = test_harness
        .managed_host_builder(&explorer, underlay_segment)
        .with_dpu_network_status_reported()
        .build()
        .await;

    explorer.insert_endpoint_result(
        build_data.host_bmc_ip(),
        Err(EndpointExplorationError::ConnectionTimeout {
            details: "chassis collection".to_string(),
            consecutive_count: 1,
            firmware_inventory_only: false,
        }),
    );
    for expected_classifications in [vec![], vec!["PreventAllocations".to_string()]] {
        explorer.run_single_iteration().await?;
        let alerts = find_machine(test_harness.api(), created_host.host.id.into())
            .await?
            .status
            .and_then(|status| status.health)
            .unwrap()
            .alerts;
        let alert = alerts
            .iter()
            .find(|alert| alert.id == "BmcExplorationFailure")
            .expect("expected a BmcExplorationFailure alert");
        assert_eq!(alert.classifications, expected_classifications);
    }

    Ok(())
}

#[sqlx_test]
async fn test_site_explorer_firmware_inventory_failure_keeps_host_allocatable(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let test_harness = TestHarness::builder(pool.clone())
        .with_sitewide_bmc_credentials()
        .with_resource_pools(ResourcePoolBuilder::default().build())
        .build()
        .await;
    let domain = test_harness.test_domain().await;
    let network_controller = test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    network_controller.create_admin_segment(&domain).await;
    let explorer = test_site_explorer(
        &test_harness,
        SiteExplorerConfig {
            exploration_timeouts_before_prevent_allocations: 2,
            ..health_site_explorer_config()
        },
    );
    let (created_host, build_data) = test_harness
        .managed_host_builder(&explorer, underlay_segment)
        .with_dpu_network_status_reported()
        .build()
        .await;
    let host_bmc_ip = build_data.host_bmc_ip();
    let healthy = db::explored_endpoints::find_report_by_ip(&pool, host_bmc_ip)
        .await?
        .expect("the ingested host has a BMC report");

    let timeout = |firmware_inventory_only| EndpointExplorationError::ConnectionTimeout {
        details: "timed out".to_string(),
        consecutive_count: 1,
        firmware_inventory_only,
    };
    let redfish_error = |firmware_inventory_only| EndpointExplorationError::RedfishError {
        details: "missing field `Id`".to_string(),
        response_body: None,
        response_code: None,
        firmware_inventory_only,
    };
    let forbidden_inventory = EndpointExplorationError::VikingFWInventoryForbiddenError {
        details: "HTTP 403".to_string(),
        response_body: None,
        response_code: Some(403),
        firmware_inventory_only: true,
    };
    let without_firmware = |error| {
        Ok(EndpointExplorationReport {
            service: vec![],
            last_exploration_error: Some(error),
            ..healthy.clone()
        })
    };
    let prevent_allocations = vec![health_report::HealthAlertClassification::prevent_allocations()];
    for (step, result, expected_classifications) in [
        (
            "first inventory timeout",
            without_firmware(timeout(true)),
            vec![],
        ),
        (
            "second inventory timeout",
            without_firmware(timeout(true)),
            vec![],
        ),
        (
            "third inventory timeout",
            without_firmware(timeout(true)),
            vec![],
        ),
        ("first full timeout", Err(timeout(false)), vec![]),
        (
            "second full timeout",
            Err(timeout(false)),
            prevent_allocations.clone(),
        ),
        (
            "broken inventory entry",
            without_firmware(redfish_error(true)),
            vec![],
        ),
        (
            "refused inventory",
            without_firmware(forbidden_inventory),
            vec![],
        ),
        (
            "other broken response",
            Err(redfish_error(false)),
            prevent_allocations,
        ),
    ] {
        explorer.insert_endpoint_result(host_bmc_ip, result);
        explorer.run_single_iteration().await?;
        let report = stored_explorer_report(&pool, created_host.host.id.into())
            .await?
            .expect("expected a site explorer health report");
        let [alert] = report.alerts.as_slice() else {
            panic!("{step}: expected one alert, got {report:?}");
        };
        assert_eq!(alert.id.as_str(), "BmcExplorationFailure", "{step}");
        assert_eq!(alert.classifications, expected_classifications, "{step}");
    }

    Ok(())
}

#[sqlx_test]
async fn test_site_explorer_firmware_inventory_failure_updates_everything_else(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let test_harness = TestHarness::builder(pool.clone())
        .with_sitewide_bmc_credentials()
        .with_resource_pools(ResourcePoolBuilder::default().build())
        .build()
        .await;
    let domain = test_harness.test_domain().await;
    let network_controller = test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    network_controller.create_admin_segment(&domain).await;
    let explorer = test_site_explorer(&test_harness, health_site_explorer_config());
    let (created_host, build_data) = test_harness
        .managed_host_builder(&explorer, underlay_segment)
        .with_dpu_network_status_reported()
        .build()
        .await;
    let host_bmc_ip = build_data.host_bmc_ip();
    let healthy = db::explored_endpoints::find_report_by_ip(&pool, host_bmc_ip)
        .await?
        .expect("the ingested host has a BMC report");
    assert!(!healthy.service.is_empty());

    let mut powered_off = healthy.clone();
    powered_off.systems[0].power_state = PowerState::Off;
    powered_off.service = vec![];
    powered_off.last_exploration_error = Some(EndpointExplorationError::RedfishError {
        details: "HTTP 503 at firmware inventories".to_string(),
        response_body: None,
        response_code: Some(503),
        firmware_inventory_only: true,
    });
    explorer.insert_endpoint_result(host_bmc_ip, Ok(powered_off.clone()));
    explorer.run_single_iteration().await?;

    let endpoint = db::explored_endpoints::find_by_ips(&pool, vec![host_bmc_ip])
        .await?
        .pop()
        .expect("the host BMC is still explored");
    assert_eq!(endpoint.report.systems, powered_off.systems);
    assert_eq!(endpoint.report.service, healthy.service);
    assert_eq!(
        endpoint.report.last_exploration_error,
        powered_off.last_exploration_error
    );
    assert!(endpoint.waiting_for_explorer_refresh);

    let report = stored_explorer_report(&pool, created_host.host.id.into())
        .await?
        .expect("expected a site explorer health report");
    let alert = report
        .alerts
        .iter()
        .find(|alert| alert.id.as_str() == "PoweredOff")
        .expect("expected a PoweredOff alert");
    assert_eq!(
        alert.classifications,
        vec![health_report::HealthAlertClassification::prevent_allocations()]
    );

    Ok(())
}

#[sqlx_test]
async fn test_site_explorer_machine_audit_state_bulk_lookup_matches_existing_path(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let test_harness = TestHarness::builder(pool.clone())
        .with_sitewide_bmc_credentials()
        .build()
        .await;
    let domain = test_harness.test_domain().await;
    let network_controller = test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    network_controller.create_admin_segment(&domain).await;
    let explorer = test_site_explorer(&test_harness, site_explorer_config());
    let (created_host, build_data) = test_harness
        .managed_host_builder(&explorer, underlay_segment)
        .build()
        .await;

    let host_bmc_ip = build_data.host_bmc_ip();
    let dpu_bmc_ip = build_data.first_dpu_bmc_ip();
    let unknown_bmc_ip = "192.0.2.10".parse()?;

    let mut site_explorer_report = health_report::HealthReport::empty(
        health_report::HealthReport::SITE_EXPLORER_SOURCE.into(),
    );
    site_explorer_report
        .alerts
        .push(health_report::HealthProbeAlert {
            id: "BmcExplorationFailure".parse().unwrap(),
            target: Some(host_bmc_ip.to_string()),
            in_alert_since: None,
            message: "Endpoint exploration failed".to_string(),
            tenant_message: None,
            classifications: vec![health_report::HealthAlertClassification::prevent_allocations()],
        });

    let mut txn = pool.txn_begin().await?;
    db::machine::update_site_explorer_health_report(
        txn.as_pgconn(),
        &created_host.host.id,
        &site_explorer_report,
    )
    .await?;
    txn.commit().await?;

    let bmc_ips = vec![host_bmc_ip, dpu_bmc_ip, unknown_bmc_ip];
    let mut existing_path_states = Vec::new();
    for bmc_ip in &bmc_ips {
        let Some(machine_id) = db::machine::find_id_by_bmc_ip(&pool, bmc_ip).await? else {
            continue;
        };
        let machine = db::machine::find(
            &pool,
            db::ObjectFilter::One(machine_id),
            MachineSearchConfig {
                include_dpus: true,
                include_predicted_host: true,
                ..Default::default()
            },
        )
        .await?
        .into_iter()
        .next()
        .unwrap();
        existing_path_states.push(db::machine::SiteExplorerMachineAuditState {
            bmc_ip: *bmc_ip,
            machine_id,
            site_explorer_health_report: machine.site_explorer_health_report().cloned(),
        });
    }

    let mut bulk_lookup_states =
        db::machine::find_site_explorer_machine_audit_states_by_bmc_ips(&pool, &bmc_ips).await?;

    existing_path_states.sort_by_key(|state| state.bmc_ip);
    bulk_lookup_states.sort_by_key(|state| state.bmc_ip);

    assert_eq!(bulk_lookup_states, existing_path_states);

    Ok(())
}

/// Removing and restoring Expected Machines membership raises and clears one machine-wide
/// orphan warning, whether the host BMC is reached through one address or two aliases.
#[sqlx_test]
async fn test_orphan_managed_host_alert_emitted(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let test_harness = TestHarness::builder(pool.clone())
        .with_sitewide_bmc_credentials()
        .build()
        .await;
    let domain = test_harness.test_domain().await;
    let network_controller = test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    network_controller.create_admin_segment(&domain).await;
    let explorer = test_site_explorer(&test_harness, site_explorer_config());
    let (created_host, build_data) = test_harness
        .managed_host_builder(&explorer, underlay_segment)
        .build()
        .await;
    let ipv4 = build_data.host_bmc_ip();
    let ipv6 = "2001:db8::20".parse()?;
    let report = db::explored_endpoints::find_report_by_ip(&pool, ipv4)
        .await?
        .expect("the host has an exploration report");
    let host_bmc_mac = created_host.host.bmc_mac;
    let chassis_serial = created_host
        .host
        .serial()
        .expect("created host should have a serial number");

    for alias in [
        // Keep the single-address membership removal and restoration contract.
        None,
        // A second classified address must not duplicate the warning or keep it alive.
        Some(ipv6),
    ] {
        if let Some(alias) = alias {
            add_ipv6_bmc_address(test_harness.api(), &pool, ipv4, alias).await?;
            explorer.insert_endpoints(vec![(alias, report.clone())]);
        }

        // Remove membership while leaving the same machine, addresses, and BMC reports in place.
        let mut txn = pool.txn_begin().await?;
        db::expected_machine::delete_by_mac(&mut txn, host_bmc_mac).await?;
        txn.commit().await?;
        let previous_call_count = explorer.endpoint_explorer().explore_endpoint_call_count();
        explorer.run_single_iteration().await?;

        if let Some(alias) = alias {
            // A missing or Unknown alias is skipped by the audit, so it wouldn't exercise grouping.
            assert!(
                explorer
                    .endpoint_explorer()
                    .explore_endpoint_calls
                    .lock()
                    .unwrap()[previous_call_count..]
                    .iter()
                    .any(|call| call.ip_address == alias),
                "the IPv6 alias was not probed"
            );
            let explored = db::explored_endpoints::find_report_by_ip(&pool, alias)
                .await?
                .expect("the IPv6 probe must have persisted a report");
            assert_eq!(explored.endpoint_type, EndpointType::Bmc);
            assert!(explored.last_exploration_error.is_none());
        }

        let stored = stored_explorer_report(&pool, created_host.host.id.into())
            .await?
            .expect("the orphan warning must be persisted");
        let orphan_alerts: Vec<_> = stored
            .alerts
            .iter()
            .filter(|alert| alert.id.as_str() == "OrphanManagedHost")
            .collect();
        let [orphan] = orphan_alerts.as_slice() else {
            panic!("expected one raw orphan warning with alias {alias:?}: {stored:#?}");
        };
        assert_eq!(orphan.target, None);
        assert!(orphan.classifications.is_empty());
        assert_eq!(
            orphan.message,
            "This managed host is not listed in Expected Machines"
        );

        // Operators must see the warning in aggregate health, not just in the stored source report.
        let alerts = find_machine(test_harness.api(), created_host.host.id.into())
            .await?
            .status
            .and_then(|status| status.health)
            .expect("the managed host has a health report")
            .alerts;
        assert!(
            alerts.iter().any(|alert| alert.id == "OrphanManagedHost"),
            "the public health report is missing the orphan warning with alias {alias:?}: {alerts:#?}"
        );

        // Re-enroll just once by MAC. Neither a sole address nor its unmatched alias can keep the host orphaned.
        let mut txn = pool.txn_begin().await?;
        db::expected_machine::create(
            &mut txn,
            ExpectedMachine {
                id: None,
                bmc_mac_address: host_bmc_mac,
                data: ExpectedMachineData {
                    serial_number: chassis_serial.clone(),
                    ..Default::default()
                },
            },
        )
        .await?;
        txn.commit().await?;

        explorer.run_single_iteration().await?;
        let alerts = find_machine(test_harness.api(), created_host.host.id.into())
            .await?
            .status
            .and_then(|status| status.health)
            .expect("the managed host has a health report")
            .alerts;
        assert!(
            !alerts.iter().any(|alert| alert.id == "OrphanManagedHost"),
            "the restored host still reports an orphan with alias {alias:?}: {alerts:#?}"
        );
    }

    Ok(())
}
