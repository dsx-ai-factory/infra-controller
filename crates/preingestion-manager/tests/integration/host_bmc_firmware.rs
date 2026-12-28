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

use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use carbide_firmware::test_support::script_setup;
use carbide_preingestion_manager::PreingestionManager;
use carbide_redfish::libredfish::test_support::{RedfishSim, RedfishSimAction, RedfishSimActions};
use carbide_test_harness::prelude::*;
use carbide_test_harness::test_support::default_config;
use db::TransactionVending as _;
use libredfish::{PowerState, SystemPowerControl};
use model::DpuModel;
use model::firmware::{
    Firmware, FirmwareComponentType, FirmwareEntry, FirmwareFileArtifact, FirmwareVersionFormat,
    HostFirmwareConfig,
};
use model::site_explorer::{
    ComputerSystem, EndpointExplorationReport, EndpointType, InitialResetPhase, Inventory,
    PowerDrainState, PreingestionState, Service, UpgradeFirmwareWait,
};
use rpc::forge::DhcpDiscovery;
use tokio::io::AsyncWriteExt;

use crate::common;

/// An incomplete report (no version for a component with a minimum, or no host
/// model) gets exactly one refreshed report before the check decides (#7061).
#[sqlx_test]
async fn test_preingestion_defers_once_on_an_incomplete_report(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();

    let mgr = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        Arc::new(RedfishSim::default()),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a7", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();
    let addr = response.address.as_str();
    let address = IpAddr::from_str(addr)?;

    struct Case {
        scenario: &'static str,
        model: Option<&'static str>,
        /// Keep the report's explicit `model` field while the systems and
        /// chassis carry none: the lookup resolves the explicit field first,
        /// so the check must not ask for a refresh that cannot help.
        explicit_model_only: bool,
        bmc_version: Option<&'static str>,
        /// What the refreshed report says (BMC version); None keeps it absent.
        refreshed_bmc_version: Option<&'static str>,
        expect_deferral: bool,
        expect_upgrade: bool,
    }
    let cases = [
        Case {
            scenario: "explicit model with no firmware definition completes without a refresh",
            model: None,
            explicit_model_only: true,
            bmc_version: Some("4.9"),
            refreshed_bmc_version: Some("4.9"),
            expect_deferral: false,
            expect_upgrade: false,
        },
        Case {
            scenario: "version arrives with the refreshed report and is below the minimum",
            explicit_model_only: false,
            expect_deferral: true,
            model: Some("PowerEdge R750"),
            bmc_version: None,
            refreshed_bmc_version: Some("4.9"),
            expect_upgrade: true,
        },
        Case {
            scenario: "version is a placeholder that cannot be compared, then arrives with the refresh",
            explicit_model_only: false,
            expect_deferral: true,
            model: Some("PowerEdge R750"),
            bmc_version: Some("N/A"),
            refreshed_bmc_version: Some("4.9"),
            expect_upgrade: true,
        },
        Case {
            scenario: "version is blank, which is unknown and not below the minimum, then arrives with the refresh",
            explicit_model_only: false,
            expect_deferral: true,
            model: Some("PowerEdge R750"),
            bmc_version: Some("    "),
            refreshed_bmc_version: Some("4.9"),
            expect_upgrade: true,
        },
        Case {
            scenario: "version is still missing after the refresh",
            explicit_model_only: false,
            expect_deferral: true,
            model: Some("PowerEdge R750"),
            bmc_version: None,
            refreshed_bmc_version: None,
            expect_upgrade: false,
        },
        Case {
            scenario: "no host model, before and after the refresh",
            explicit_model_only: false,
            expect_deferral: true,
            model: None,
            bmc_version: Some("4.9"),
            refreshed_bmc_version: Some("4.9"),
            expect_upgrade: false,
        },
    ];

    for case in cases {
        // The helper only builds complete reports: store the incomplete one via try_update.
        let mut txn = pool.txn_begin().await?;
        db::explored_endpoints::delete(&mut txn, address).await?;
        common::insert_endpoint_version(
            &mut txn,
            addr,
            case.bmc_version.unwrap_or("4.9"),
            "1.13.2",
            false,
        )
        .await?;
        let inserted = db::explored_endpoints::find_all_by_ip(address, &mut txn)
            .await?
            .remove(0);
        let mut report = inserted.report.clone();
        if case.model.is_none() {
            report.systems[0].model = None;
            report.chassis[0].model = None;
            report.model = case
                .explicit_model_only
                .then(|| "Unlisted Model".to_string());
        }
        if case.bmc_version.is_none() {
            report.service[0].inventories[0].version = None;
        }
        assert_eq!(
            db::explored_endpoints::try_update(
                address,
                inserted.report_version,
                &report,
                false,
                &mut txn
            )
            .await?,
            db::ConditionalWrite::Applied(()),
            "{}",
            case.scenario
        );
        txn.commit().await?;

        // Iteration 1 reaches SetNtpServers; iteration 2 runs the check and must defer.
        mgr.run_single_iteration().await?;
        mgr.run_single_iteration().await?;

        let mut txn = pool.txn_begin().await?;
        let deferred = db::explored_endpoints::find_all_by_ip(address, &mut txn)
            .await?
            .remove(0);
        if !case.expect_deferral {
            assert_eq!(
                deferred.preingestion_state,
                PreingestionState::Complete,
                "{}: must decide on the first report",
                case.scenario
            );
            assert!(
                !deferred.waiting_for_explorer_refresh,
                "{}: must not ask for a refresh",
                case.scenario
            );
            txn.commit().await?;
            continue;
        }
        assert_eq!(
            deferred.preingestion_state,
            PreingestionState::FirmwareCheckRefreshWait,
            "{}: state after deferral",
            case.scenario
        );
        assert!(
            deferred.waiting_for_explorer_refresh,
            "{}: must wait for the explorer",
            case.scenario
        );
        assert!(
            db::explored_endpoints::find_preingest_not_waiting_not_error(txn.as_mut())
                .await?
                .is_empty(),
            "{}: a waiting endpoint leaves the work list",
            case.scenario
        );

        // The explorer's refreshed report lands, with or without the version.
        let mut report = deferred.report.clone();
        report.service[0].inventories[0].version = case.refreshed_bmc_version.map(str::to_string);
        assert_eq!(
            db::explored_endpoints::try_update(
                address,
                deferred.report_version,
                &report,
                false,
                &mut txn
            )
            .await?,
            db::ConditionalWrite::Applied(()),
            "{}",
            case.scenario
        );
        txn.commit().await?;

        // Iteration 3 re-runs the check on the refreshed report, from a fresh
        // manager: the wait lives in the row, not in the process, so a restart
        // in between must not defer a second time.
        let restarted = PreingestionManager::new(
            pool.clone(),
            config.preingestion_manager(),
            Arc::new(RedfishSim::default()),
            env.test_meter.meter(),
            None,
            None,
            None,
            env.api().work_lock_manager_handle(),
            config.ntp_servers.clone(),
            env.api().instrumentation().clone(),
        );
        restarted.run_single_iteration().await?;

        let after = db::explored_endpoints::find_all_by_ip(address, &pool)
            .await?
            .remove(0);
        if case.expect_upgrade {
            assert!(
                matches!(
                    after.preingestion_state,
                    PreingestionState::UpgradeFirmwareWait(_)
                ),
                "{}: expected an upgrade, got {:?}",
                case.scenario,
                after.preingestion_state
            );
        } else {
            assert_eq!(
                after.preingestion_state,
                PreingestionState::Complete,
                "{}: a second incomplete report completes as before",
                case.scenario
            );
        }
    }
    Ok(())
}

/// With `firmware_global.autoupdate` off the outcome is Complete whatever the
/// report says, so an incomplete report is not refreshed and ingestion is not
/// delayed (#7061, review follow-up).
#[sqlx_test]
async fn test_preingestion_does_not_defer_when_autoupdate_is_off(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();
    let mut manager_config = config.preingestion_manager();
    manager_config.autoupdate = false;

    let mgr = PreingestionManager::new(
        pool.clone(),
        manager_config,
        Arc::new(RedfishSim::default()),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a8", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();
    let addr = response.address.as_str();
    let address = IpAddr::from_str(addr)?;

    // A known model whose BMC entry reports no version: the case the check
    // would defer with autoupdate on.
    let mut txn = pool.txn_begin().await?;
    common::insert_endpoint_version(&mut txn, addr, "4.9", "1.13.2", false).await?;
    let inserted = db::explored_endpoints::find_all_by_ip(address, &mut txn)
        .await?
        .remove(0);
    let mut report = inserted.report.clone();
    report.service[0].inventories[0].version = None;
    assert_eq!(
        db::explored_endpoints::try_update(
            address,
            inserted.report_version,
            &report,
            false,
            &mut txn
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await?;

    // Iteration 1 reaches SetNtpServers; iteration 2 runs the check.
    mgr.run_single_iteration().await?;
    mgr.run_single_iteration().await?;

    let after = db::explored_endpoints::find_all_by_ip(address, &pool)
        .await?
        .remove(0);
    assert_eq!(
        after.preingestion_state,
        PreingestionState::Complete,
        "autoupdate off must decide on the incomplete report at once"
    );
    assert!(
        !after.waiting_for_explorer_refresh,
        "autoupdate off must not ask the explorer for a refresh"
    );
    Ok(())
}

#[sqlx_test]
async fn lenovo_preingestion_releases_firmware_lockdown(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();
    let sim = Arc::new(RedfishSim::default());
    sim.set_lockdown(libredfish::EnabledDisabled::Enabled);
    let manager = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        sim.clone(),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );
    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("02:00:00:00:01:32", underlay.relay_address)
                .vendor_string("Lenovo")
                .tonic_request(),
        )
        .await?
        .into_inner();
    let address: IpAddr = response.address.parse()?;
    let mut firmware = HostFirmwareConfig::from(config.host_models.get("1").unwrap().clone());
    firmware.vendor = bmc_vendor::BMCVendor::Lenovo;
    firmware.model = "ThinkSystem SR650 V4".to_string();
    let bmc = firmware
        .components
        .get_mut(&FirmwareComponentType::Bmc)
        .unwrap();
    bmc.preingest_upgrade_when_below = Some("2.97".to_string());
    bmc.known_firmware = vec![FirmwareEntry::standard("2.97")];
    let mut txn = pool.txn_begin().await?;
    common::insert_endpoint_version(&mut txn, &response.address, "2.03", "1.13.2", false).await?;
    let mut endpoint = db::explored_endpoints::find_all_by_ip(address, &mut txn)
        .await?
        .remove(0);
    endpoint.report.vendor = Some(bmc_vendor::BMCVendor::Lenovo);
    endpoint.report.model = Some(firmware.model.clone());
    for system in &mut endpoint.report.systems {
        system.manufacturer = Some("Lenovo".to_string());
        system.model = Some(firmware.model.clone());
    }
    assert_eq!(
        db::explored_endpoints::try_update(
            address,
            endpoint.report_version,
            &endpoint.report,
            false,
            &mut txn
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );
    db::host_firmware_config::upsert(&mut txn, &firmware).await?;
    txn.commit().await?;

    let mut uploaded = false;
    for _ in 0..4 {
        manager.run_single_iteration().await?;
        let endpoints = db::explored_endpoints::find_all_by_ip(address, &pool).await?;
        if matches!(
            endpoints[0].preingestion_state,
            PreingestionState::UpgradeFirmwareWait(_)
        ) {
            uploaded = true;
            break;
        }
    }
    assert!(
        uploaded,
        "Lenovo should start uploading after releasing firmware lockdown"
    );
    assert!(
        sim.lockdown_states()
            .contains(&libredfish::EnabledDisabled::Disabled)
    );
    Ok(())
}

#[sqlx_test]
async fn test_preingestion_bmc_upgrade(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let metrics =
        carbide_instrument::testing::MetricsCapture::for_registry(env.test_meter.registry());
    let completed_tasks = || {
        metrics.counter_delta(
            "carbide_preingestion_firmware_upgrade_tasks_total",
            &[
                ("outcome", "ok"),
                ("firmware", "bmc"),
                ("final_state", "completed"),
            ],
        )
    };
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();

    let mgr = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        Arc::new(RedfishSim::default()),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a6", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();

    // First, a host where it's already up to date; it should go to complete
    // after passing through the explicit NTP setup state.
    let mut txn = pool.txn_begin().await.unwrap();
    let addr = response.address.as_str();
    common::insert_endpoint_version(&mut txn, addr, "6.00.30.00", "1.13.2", false).await?;
    txn.commit().await?;

    mgr.run_single_iteration().await?;

    mgr.run_single_iteration().await?;
    let mut txn = pool.txn_begin().await.unwrap();
    assert!(
        db::explored_endpoints::find_preingest_not_waiting_not_error(txn.as_mut())
            .await?
            .is_empty()
    );
    assert!(
        db::explored_endpoints::find_all_preingestion_complete(&mut txn)
            .await?
            .len()
            == 1
    );

    // Next, one that isn't up to date but it above preingestion limits.
    db::explored_endpoints::delete(&mut txn, IpAddr::from_str(addr).unwrap()).await?;
    common::insert_endpoint_version(&mut txn, addr, "5.1", "1.13.2", false).await?;
    txn.commit().await?;

    mgr.run_single_iteration().await?;
    mgr.run_single_iteration().await?;

    let mut txn = pool.txn_begin().await.unwrap();
    assert!(
        db::explored_endpoints::find_preingest_not_waiting_not_error(txn.as_mut())
            .await?
            .is_empty()
    );
    assert!(
        db::explored_endpoints::find_all_preingestion_complete(&mut txn)
            .await?
            .len()
            == 1
    );

    // And now, one that's low enough to trigger preingestion upgrades.
    db::explored_endpoints::delete(&mut txn, IpAddr::from_str(addr).unwrap()).await?;
    common::insert_endpoint_version(&mut txn, addr, "4.9", "1.13.2", false).await?;
    txn.commit().await?;

    mgr.run_single_iteration().await?;
    mgr.run_single_iteration().await?;
    // The "upload" is synchronous now and will be complete at this point.

    // At this point, we expect that it shows as having completed upload

    let endpoints = db::explored_endpoints::find_preingest_not_waiting_not_error(&pool).await?;
    assert!(endpoints.len() == 1);
    let endpoint = endpoints.first().unwrap();
    match &endpoint.preingestion_state {
        // We expect it to be waiting for task completion
        PreingestionState::UpgradeFirmwareWait(UpgradeFirmwareWait {
            task_id,
            final_version,
            upgrade_type,
            ..
        }) => {
            println!("Waiting on {task_id} {upgrade_type:?} {final_version}");
        }
        _ => {
            panic!("Bad preingestion state: {endpoint:?}");
        }
    }

    assert_eq!(completed_tasks(), 0.0);

    // Second firmware upload
    mgr.run_single_iteration().await?;

    let endpoints = db::explored_endpoints::find_all(&pool).await?;
    assert!(endpoints.len() == 1);
    let endpoint = endpoints.first().unwrap();
    if let PreingestionState::UpgradeFirmwareWait(UpgradeFirmwareWait {
        firmware_number, ..
    }) = endpoint.preingestion_state
    {
        assert_eq!(firmware_number, Some(1));
    } else {
        panic!("Bad preingestion state: {endpoint:?}");
    };

    assert_eq!(completed_tasks(), 1.0);

    // Let it go to NewFirmwareReportedWait
    mgr.run_single_iteration().await?;

    let endpoints = db::explored_endpoints::find_all(&pool).await?;
    assert!(endpoints.len() == 1);
    let endpoint = endpoints.first().unwrap();
    let PreingestionState::NewFirmwareReportedWait { .. } = endpoint.preingestion_state else {
        panic!("Bad preingestion state: {endpoint:?}");
    };

    assert_eq!(completed_tasks(), 2.0);

    // One more, to make sure noething is weird with retrying resets
    mgr.run_single_iteration().await?;

    let mut txn = pool.txn_begin().await.unwrap();
    let endpoints = db::explored_endpoints::find_all(txn.as_mut()).await?;
    assert!(endpoints.len() == 1);
    let mut endpoint = endpoints.into_iter().next().unwrap();

    // Now we simulate site explorer coming through and reading the new updated version
    endpoint.report.service[0].inventories[0].version = Some("6.00.30.00".to_string());
    assert_eq!(
        db::explored_endpoints::try_update(
            endpoint.address,
            endpoint.report_version,
            &endpoint.report,
            false,
            &mut txn
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );

    txn.commit().await?;

    // The next run of the state machine should see that the task shows as complete and move us back to checking again
    mgr.run_single_iteration().await?;

    let endpoints = db::explored_endpoints::find_all(&pool).await?;
    assert!(endpoints.len() == 1);
    let endpoint = endpoints.first().unwrap();
    match &endpoint.preingestion_state {
        PreingestionState::RecheckVersions => {
            println!("Rechecking versions");
        }
        _ => {
            panic!("Bad preingestion state: {endpoint:?}");
        }
    }

    // Now it should go to completion
    mgr.run_single_iteration().await?;

    assert!(
        db::explored_endpoints::find_preingest_not_waiting_not_error(&pool)
            .await?
            .is_empty()
    );
    assert!(
        db::explored_endpoints::find_all_preingestion_complete(&pool)
            .await?
            .len()
            == 1
    );

    assert_eq!(
        completed_tasks(),
        2.0,
        "later state-machine iterations must not recount completed tasks"
    );
    Ok(())
}

/// A firmware push that fails every time is sent a limited number of times:
/// the first push plus `max_firmware_upgrade_retries`. After that the endpoint
/// goes to `Failed` and no more uploads happen. Each repeat is a full upload
/// and a failed flash attempt on the BMC. The count is part of the persisted
/// state, so a manager restart does not give the endpoint a new budget.
#[sqlx_test]
async fn test_preingestion_failed_firmware_push_stops_after_limit(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();

    let redfish_sim = Arc::new(RedfishSim::default());
    redfish_sim.set_firmware_task_fails(true);
    redfish_sim.set_firmware_upload_delay(Duration::ZERO);
    // One retry: the first push plus the retry are expected.
    const MAX_RETRIES: u32 = 2;
    const EXPECTED_UPLOADS: usize = MAX_RETRIES as usize + 1;
    let new_manager = || {
        let mut manager_config = config.preingestion_manager();
        manager_config.max_firmware_upgrade_retries = MAX_RETRIES;
        PreingestionManager::new(
            pool.clone(),
            manager_config,
            redfish_sim.clone(),
            env.test_meter.meter(),
            None,
            None,
            None,
            env.api().work_lock_manager_handle(),
            config.ntp_servers.clone(),
            env.api().instrumentation().clone(),
        )
    };

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a6", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();

    // A BMC version low enough to start a pre-ingestion upgrade.
    let mut txn = pool.txn_begin().await.unwrap();
    common::insert_endpoint_version(&mut txn, response.address.as_str(), "4.9", "1.13.2", false)
        .await?;
    txn.commit().await?;

    // Runs one manager pass, then acts as site explorer: stores the same
    // report again, which clears the "waiting for explorer refresh" flag. The
    // firmware versions do not change. Returns the state after the pass.
    async fn run_pass(
        mgr: &PreingestionManager,
        pool: &PgPool,
    ) -> Result<PreingestionState, Box<dyn std::error::Error>> {
        mgr.run_single_iteration().await?;
        let mut txn = pool.txn_begin().await?;
        let endpoints = db::explored_endpoints::find_all(txn.as_mut()).await?;
        assert_eq!(endpoints.len(), 1);
        let endpoint = endpoints.into_iter().next().unwrap();
        assert_eq!(
            db::explored_endpoints::try_update(
                endpoint.address,
                endpoint.report_version,
                &endpoint.report,
                false,
                &mut txn,
            )
            .await?,
            db::ConditionalWrite::Applied(())
        );
        txn.commit().await?;
        Ok(endpoint.preingestion_state)
    }

    // The first push fails: the persisted state carries the count.
    let mgr = new_manager();
    let mut last_state = None;
    for _ in 0..20 {
        let state = run_pass(&mgr, &pool).await?;
        let failed_once = matches!(state, PreingestionState::RecheckVersionsAfterFailure { .. });
        last_state = Some(state);
        if failed_once {
            break;
        }
    }
    assert!(
        matches!(
            last_state,
            Some(PreingestionState::RecheckVersionsAfterFailure { retry_count: 1, .. })
        ),
        "last state: {last_state:?}"
    );
    assert_eq!(redfish_sim.firmware_upload_count(), 1);

    // A new manager, as after a restart, continues from the persisted count.
    drop(mgr);
    let mgr = new_manager();
    for _ in 0..20 {
        let state = run_pass(&mgr, &pool).await?;
        let failed = matches!(state, PreingestionState::Failed { .. });
        last_state = Some(state);
        if failed {
            break;
        }
    }
    let Some(PreingestionState::Failed { reason }) = &last_state else {
        panic!(
            "endpoint did not reach Failed after {} uploads; last state: {last_state:?}",
            redfish_sim.firmware_upload_count(),
        );
    };
    assert!(
        reason.contains(&format!("attempt {EXPECTED_UPLOADS} of {EXPECTED_UPLOADS}")),
        "reason: {reason}"
    );
    assert!(reason.contains("BMC to 6.00.30.00"), "reason: {reason}");
    assert!(reason.contains("ApplyFailed"), "reason: {reason}");
    assert_eq!(redfish_sim.firmware_upload_count(), EXPECTED_UPLOADS);

    // `Failed` is terminal: more passes send nothing to the BMC.
    for _ in 0..3 {
        let state = run_pass(&mgr, &pool).await?;
        assert!(
            matches!(state, PreingestionState::Failed { .. }),
            "state: {state:?}"
        );
    }
    assert_eq!(redfish_sim.firmware_upload_count(), EXPECTED_UPLOADS);

    Ok(())
}

/// The failed-push count belongs to one component. The UEFI update uses all
/// its retries. An operator then removes the UEFI from the update order of
/// the model and restarts. When the BMC update starts, its count must start
/// at 0.
#[sqlx_test]
async fn test_preingestion_failed_push_count_starts_at_zero_for_another_component(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const MAX_RETRIES: u32 = 2;
    const MODEL: &str = "PowerEdge R750";

    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();

    let redfish_sim = Arc::new(RedfishSim::default());
    redfish_sim.set_firmware_task_fails(true);
    redfish_sim.set_firmware_upload_delay(Duration::ZERO);
    let new_manager = |config: &carbide_test_harness::CarbideConfig| {
        let mut manager_config = config.preingestion_manager();
        manager_config.max_firmware_upgrade_retries = MAX_RETRIES;
        PreingestionManager::new(
            pool.clone(),
            manager_config,
            redfish_sim.clone(),
            env.test_meter.meter(),
            None,
            None,
            None,
            env.api().work_lock_manager_handle(),
            config.ntp_servers.clone(),
            env.api().instrumentation().clone(),
        )
    };

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a6", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();

    // The BMC and the UEFI are both below the pre-ingestion minimum. For this
    // model the UEFI update starts first.
    let mut txn = pool.txn_begin().await.unwrap();
    common::insert_endpoint_version(&mut txn, response.address.as_str(), "4.9", "1.0", false)
        .await?;
    txn.commit().await?;

    // Runs one manager pass, then acts as site explorer: stores the same
    // report again, which clears the "waiting for explorer refresh" flag.
    // Returns the state after the pass.
    async fn run_pass(
        mgr: &PreingestionManager,
        pool: &PgPool,
    ) -> Result<PreingestionState, Box<dyn std::error::Error>> {
        mgr.run_single_iteration().await?;
        let mut txn = pool.txn_begin().await?;
        let endpoints = db::explored_endpoints::find_all(txn.as_mut()).await?;
        assert_eq!(endpoints.len(), 1);
        let endpoint = endpoints.into_iter().next().unwrap();
        assert_eq!(
            db::explored_endpoints::try_update(
                endpoint.address,
                endpoint.report_version,
                &endpoint.report,
                false,
                &mut txn,
            )
            .await?,
            db::ConditionalWrite::Applied(())
        );
        txn.commit().await?;
        Ok(endpoint.preingestion_state)
    }

    // The UEFI push fails until all its retries are used. One more failure
    // would move the endpoint to `Failed`.
    let mgr = new_manager(&config);
    let mut state = run_pass(&mgr, &pool).await?;
    for _ in 0..20 {
        if matches!(
            state,
            PreingestionState::RecheckVersionsAfterFailure { retry_count, .. }
                if retry_count == MAX_RETRIES
        ) {
            break;
        }
        state = run_pass(&mgr, &pool).await?;
    }
    assert!(
        matches!(
            state,
            PreingestionState::RecheckVersionsAfterFailure {
                retry_count: MAX_RETRIES,
                upgrade_type: Some(FirmwareComponentType::Uefi),
                ..
            }
        ),
        "state: {state:?}"
    );
    assert_eq!(redfish_sim.firmware_upload_count(), MAX_RETRIES as usize);

    // The operator removes the UEFI from the update order and restarts.
    drop(mgr);
    let mut config_without_uefi = config.clone();
    let firmware = config_without_uefi
        .host_models
        .values_mut()
        .find(|firmware| firmware.model == MODEL)
        .expect("firmware config for the model");
    firmware.ordering = vec![FirmwareComponentType::Bmc];
    let mgr = new_manager(&config_without_uefi);

    // Run until the BMC push is sent. Its count starts at 0.
    for _ in 0..20 {
        state = run_pass(&mgr, &pool).await?;
        if matches!(
            state,
            PreingestionState::UpgradeFirmwareWait(UpgradeFirmwareWait {
                upgrade_type: FirmwareComponentType::Bmc,
                ..
            })
        ) {
            break;
        }
    }
    assert!(
        matches!(
            state,
            PreingestionState::UpgradeFirmwareWait(UpgradeFirmwareWait {
                retry_count: 0,
                upgrade_type: FirmwareComponentType::Bmc,
                ..
            })
        ),
        "state: {state:?}"
    );
    assert_eq!(
        redfish_sim.firmware_upload_count(),
        MAX_RETRIES as usize + 1
    );

    Ok(())
}

/// A completed BMC task without a usable version in the inventory must not
/// start a new push. A new push would start with a failed-push count of 0,
/// so the endpoint could get more failed pushes than the limit allows. The
/// sequence is:
///
/// 1. A push fails. The count becomes 1.
/// 2. The retry's BMC task completes, but the inventory reports a blank BMC
///    version, and then the report has no vendor, so no firmware info
///    matches it. The endpoint waits in `NewFirmwareReportedWait`.
/// 3. The report is complete again, with the old version. The endpoint
///    continues to wait.
///
/// No push is sent in steps 2 and 3 after the retry.
#[sqlx_test]
async fn test_preingestion_completed_task_without_version_does_not_push_again(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const MAX_RETRIES: u32 = 1;
    const OLD_BMC_VERSION: &str = "4.9";
    // Some BMCs report this for a device they cannot read.
    const BLANK_VERSION: &str = "    ";

    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();

    let redfish_sim = Arc::new(RedfishSim::default());
    redfish_sim.set_firmware_task_fails(true);
    redfish_sim.set_firmware_upload_delay(Duration::ZERO);
    let mut manager_config = config.preingestion_manager();
    manager_config.max_firmware_upgrade_retries = MAX_RETRIES;
    let mgr = PreingestionManager::new(
        pool.clone(),
        manager_config,
        redfish_sim.clone(),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a6", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();

    // A BMC version low enough to start a pre-ingestion upgrade.
    let mut txn = pool.txn_begin().await.unwrap();
    common::insert_endpoint_version(
        &mut txn,
        response.address.as_str(),
        OLD_BMC_VERSION,
        "1.13.2",
        false,
    )
    .await?;
    txn.commit().await?;

    // What site explorer reports.
    #[derive(Clone, Copy, Debug)]
    enum Report {
        // A complete report with this BMC version.
        BmcVersion(&'static str),
        // A report without a vendor. No firmware info matches it.
        NoVendor,
    }

    // Acts as site explorer: stores the given report, which clears the
    // "waiting for explorer refresh" flag. Returns the current state.
    async fn store_report(
        pool: &PgPool,
        report: Report,
    ) -> Result<PreingestionState, Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let endpoints = db::explored_endpoints::find_all(txn.as_mut()).await?;
        assert_eq!(endpoints.len(), 1);
        let mut endpoint = endpoints.into_iter().next().unwrap();
        match report {
            Report::BmcVersion(bmc_version) => {
                endpoint.report.vendor = Some(bmc_vendor::BMCVendor::Dell);
                // The first inventory entry is the BMC firmware.
                endpoint.report.service[0].inventories[0].version = Some(bmc_version.to_string());
            }
            Report::NoVendor => endpoint.report.vendor = None,
        }
        assert_eq!(
            db::explored_endpoints::try_update(
                endpoint.address,
                endpoint.report_version,
                &endpoint.report,
                false,
                &mut txn,
            )
            .await?,
            db::ConditionalWrite::Applied(())
        );
        txn.commit().await?;
        Ok(endpoint.preingestion_state)
    }

    // Runs one manager pass, then stores the given report for the next pass.
    // Returns the state after the pass.
    async fn run_pass(
        mgr: &PreingestionManager,
        pool: &PgPool,
        report: Report,
    ) -> Result<PreingestionState, Box<dyn std::error::Error>> {
        mgr.run_single_iteration().await?;
        store_report(pool, report).await
    }

    // Step 1: the first push fails. The count becomes 1.
    let mut state = run_pass(&mgr, &pool, Report::BmcVersion(OLD_BMC_VERSION)).await?;
    for _ in 0..20 {
        if matches!(state, PreingestionState::RecheckVersionsAfterFailure { .. }) {
            break;
        }
        state = run_pass(&mgr, &pool, Report::BmcVersion(OLD_BMC_VERSION)).await?;
    }
    assert!(
        matches!(
            state,
            PreingestionState::RecheckVersionsAfterFailure { retry_count: 1, .. }
        ),
        "state: {state:?}"
    );

    // Step 2: the retry's task completes, but from the time the retry is
    // sent, the inventory reports a blank BMC version.
    redfish_sim.set_firmware_task_fails(false);
    let mut report = Report::BmcVersion(OLD_BMC_VERSION);
    for _ in 0..20 {
        state = run_pass(&mgr, &pool, report).await?;
        if matches!(state, PreingestionState::UpgradeFirmwareWait(_)) {
            report = Report::BmcVersion(BLANK_VERSION);
        }
        if matches!(state, PreingestionState::NewFirmwareReportedWait { .. }) {
            break;
        }
    }
    assert!(
        matches!(state, PreingestionState::NewFirmwareReportedWait { .. }),
        "state: {state:?}"
    );
    let uploads_after_retry = redfish_sim.firmware_upload_count();

    // The next reports have a blank version, then no vendor, then (step 3)
    // the old version. Each pass reads the report stored before it. The
    // endpoint waits, and nothing more is sent to the BMC.
    for report in [
        Report::BmcVersion(BLANK_VERSION),
        Report::NoVendor,
        Report::BmcVersion(OLD_BMC_VERSION),
    ] {
        store_report(&pool, report).await?;
        mgr.run_single_iteration().await?;
        let state = db::explored_endpoints::find_all(&pool)
            .await?
            .remove(0)
            .preingestion_state;
        assert!(
            matches!(state, PreingestionState::NewFirmwareReportedWait { .. }),
            "report: {report:?}; state: {state:?}"
        );
    }
    assert_eq!(redfish_sim.firmware_upload_count(), uploads_after_retry);

    Ok(())
}

/// A blank version is unknown. It is not a version that is different from
/// the target, so the version check after a firmware step must not push
/// firmware for that component.
#[sqlx_test]
async fn test_preingestion_recheck_does_not_push_for_a_blank_version(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();

    let redfish_sim = Arc::new(RedfishSim::default());
    redfish_sim.set_firmware_upload_delay(Duration::ZERO);
    let mgr = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        redfish_sim.clone(),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a6", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();
    let address = IpAddr::from_str(response.address.as_str())?;

    // The BMC reports a blank version. The UEFI is at its target version.
    // The endpoint is at the version check that follows a firmware step.
    let mut txn = pool.txn_begin().await?;
    common::insert_endpoint_version(&mut txn, response.address.as_str(), "    ", "1.13.2", false)
        .await?;
    db::explored_endpoints::set_preingestion_recheck_versions(address, &mut txn).await?;
    txn.commit().await?;

    mgr.run_single_iteration().await?;

    let saved = db::explored_endpoints::find_all_by_ip(address, &pool)
        .await?
        .remove(0);
    assert_eq!(saved.preingestion_state, PreingestionState::Complete);
    assert_eq!(redfish_sim.firmware_upload_count(), 0);

    Ok(())
}

/// UEFI firmware activates on the next host boot. A host that pre-ingestion
/// found powered off refuses `ForceRestart`, so activation powers it on
/// instead; a running host, and a host whose power state cannot be read,
/// keep the `ForceRestart` this step always issued (#7100).
#[sqlx_test]
async fn test_preingestion_uefi_activation_powers_on_an_off_host(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();

    let redfish_sim = Arc::new(RedfishSim::default());
    let mgr = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        redfish_sim.clone(),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a6", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();
    let addr = response.address.as_str();
    let ip_addr = IpAddr::from_str(addr).unwrap();

    struct Case {
        scenario: &'static str,
        power_state: Option<PowerState>,
        power_state_unreadable: bool,
        expected: SystemPowerControl,
    }
    let cases = [
        Case {
            scenario: "host off: powered on",
            power_state: Some(PowerState::Off),
            power_state_unreadable: false,
            expected: SystemPowerControl::On,
        },
        Case {
            scenario: "host on: force restarted",
            power_state: Some(PowerState::On),
            power_state_unreadable: false,
            expected: SystemPowerControl::ForceRestart,
        },
        Case {
            scenario: "power state unreadable: force restarted",
            power_state: Some(PowerState::Off),
            power_state_unreadable: true,
            expected: SystemPowerControl::ForceRestart,
        },
    ];

    for case in cases {
        // BMC up to date, UEFI below the pre-ingestion minimum: the UEFI
        // upload runs first and its completion lands in ResetForNewFirmware.
        let mut txn = pool.txn_begin().await?;
        db::explored_endpoints::delete(&mut txn, ip_addr).await?;
        common::insert_endpoint_version(&mut txn, addr, "6.00.30.00", "1.0", false).await?;
        txn.commit().await?;
        if let Some(power_state) = case.power_state {
            redfish_sim.set_power_state(addr, power_state);
        }

        // Up to the upload; the task is complete as soon as it is created.
        let mut uploaded = false;
        for _ in 0..4 {
            mgr.run_single_iteration().await?;
            let endpoints = db::explored_endpoints::find_all_by_ip(ip_addr, &pool).await?;
            if let PreingestionState::UpgradeFirmwareWait(UpgradeFirmwareWait {
                upgrade_type,
                ..
            }) = &endpoints[0].preingestion_state
            {
                assert!(
                    upgrade_type.is_uefi(),
                    "{}: {upgrade_type:?}",
                    case.scenario
                );
                uploaded = true;
                break;
            }
        }
        assert!(
            uploaded,
            "{}: never reached UpgradeFirmwareWait",
            case.scenario
        );

        if case.power_state_unreadable {
            redfish_sim.fail_next_power_state_read("sim: power state unavailable");
        }
        let timepoint = redfish_sim.timepoint();
        mgr.run_single_iteration().await?;

        let power_actions: Vec<_> = redfish_sim
            .actions_since(&timepoint)
            .for_host(addr)
            .into_iter()
            .filter(|action| {
                matches!(
                    action,
                    RedfishSimAction::Power(_) | RedfishSimAction::PowerFailed(_)
                )
            })
            .collect();
        assert_eq!(
            power_actions,
            vec![RedfishSimAction::Power(case.expected)],
            "{}",
            case.scenario
        );
        let endpoints = db::explored_endpoints::find_all_by_ip(ip_addr, &pool).await?;
        assert!(
            matches!(
                endpoints[0].preingestion_state,
                PreingestionState::NewFirmwareReportedWait { .. }
            ),
            "{}: {:?}",
            case.scenario,
            endpoints[0].preingestion_state
        );
    }

    Ok(())
}

/// On Lenovo, a completed power drain replaces the fixed-delay HGX/GPU AC power
/// cycle, and the host gets exactly one power sequence per GPU push.
///
/// The test does not push firmware. Each case starts at the moment after the
/// push: it stores `ResetForNewFirmware`, the state that follows a completed
/// BMC task. Then it runs manager passes until the endpoint leaves that
/// state, and checks:
///
/// 1. the power-drain steps that the manager stored,
/// 2. the power commands that the BMC received,
/// 3. the end state, `RecheckVersions`.
///
/// The inventory reports the pushed GPU version from the start. Thus the
/// version check that follows the resets succeeds in the same pass, and the
/// endpoint does not wait for a new inventory.
#[sqlx_test]
async fn test_preingestion_lenovo_gpu_power_cycles_once_after_push(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    const MODEL: &str = "ThinkSystem SR680a V4";
    // The version that the push installed.
    const GPU_VERSION: &str = "1.0";

    // Setup: a firmware definition for the host. It tells the manager that
    // the `ExpBoard_1` inventory entry holds the GPU version.
    let mut config = default_config::get();
    let catalog: Firmware = toml::from_str(&format!(
        r#"
vendor = "Lenovo"
model = "{MODEL}"
ordering = ["gpu"]

[components.gpu]
current_version_reported_as = "^ExpBoard_1$"

[[components.gpu.known_firmware]]
version = "{GPU_VERSION}"
default = true
filename = "/dev/null"
"#
    ))?;
    config.host_models.insert("sr680a-v4".to_string(), catalog);
    let mut preingestion_config = config.preingestion_manager();
    // No wait in the fixed-delay power cycle.
    preingestion_config.hgx_bmc_gpu_reboot_delay = Duration::ZERO;

    let redfish_sim = Arc::new(RedfishSim::default());
    redfish_sim.set_ac_powercycle_supported(true);
    let mgr = PreingestionManager::new(
        pool.clone(),
        preingestion_config,
        redfish_sim.clone(),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a6", underlay_segment.relay_address)
                .vendor_string("Lenovo")
                .tonic_request(),
        )
        .await?
        .into_inner();
    let addr = response.address.as_str();
    let ip_addr = IpAddr::from_str(addr).unwrap();

    // Setup: the endpoint. The helper builds a Dell report, so change it to
    // the Lenovo model and add the GPU inventory entry. The entry already
    // has the pushed version.
    let mut txn = pool.txn_begin().await?;
    common::insert_endpoint_version(&mut txn, addr, "6.00.30.00", "1.13.2", false).await?;
    let mut endpoint = db::explored_endpoints::find_all_by_ip(ip_addr, txn.as_mut())
        .await?
        .remove(0);
    endpoint.report.vendor = Some(bmc_vendor::BMCVendor::Lenovo);
    endpoint.report.model = Some(MODEL.to_string());
    endpoint.report.service[0].inventories.push(Inventory {
        id: "ExpBoard_1".to_string(),
        version: Some(GPU_VERSION.to_string()),
        ..Default::default()
    });
    assert_eq!(
        db::explored_endpoints::try_update(
            ip_addr,
            endpoint.report_version,
            &endpoint.report,
            false,
            &mut txn
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await?;

    struct Case {
        scenario: &'static str,
        /// The catalog entry's `power_drains_needed`.
        power_drains_needed: u32,
        /// `(power_drains_needed, last_power_drain_operation)` persisted after
        /// each pass that stays in ResetForNewFirmware.
        expect_drain_states: Vec<(Option<u32>, Option<PowerDrainState>)>,
        expect_power_actions: Vec<SystemPowerControl>,
    }
    let cases = [
        Case {
            scenario: "no drain runs, so the fixed-delay cycle activates the firmware",
            power_drains_needed: 0,
            expect_drain_states: vec![],
            expect_power_actions: vec![SystemPowerControl::ACPowercycle, SystemPowerControl::On],
        },
        Case {
            scenario: "one drain runs, so the fixed-delay cycle is skipped",
            power_drains_needed: 1,
            expect_drain_states: vec![
                (Some(1), Some(PowerDrainState::Off)),
                (Some(1), Some(PowerDrainState::Powercycle)),
                (Some(0), Some(PowerDrainState::On)),
            ],
            expect_power_actions: vec![
                SystemPowerControl::ForceOff,
                SystemPowerControl::ACPowercycle,
                SystemPowerControl::On,
            ],
        },
    ];

    for case in cases {
        let mut txn = pool.txn_begin().await?;
        // Store the same report again. A report write clears
        // `waiting_for_explorer_refresh`, which the previous case set when
        // it left ResetForNewFirmware.
        let endpoint = db::explored_endpoints::find_all_by_ip(ip_addr, txn.as_mut())
            .await?
            .remove(0);
        assert_eq!(
            db::explored_endpoints::try_update(
                ip_addr,
                endpoint.report_version,
                &endpoint.report,
                false,
                &mut txn
            )
            .await?,
            db::ConditionalWrite::Applied(()),
            "{}",
            case.scenario
        );
        // Start state: the GPU bundle task has completed; no drain step has
        // run yet.
        db::explored_endpoints::set_preingestion_for_addresses(
            &[ip_addr],
            PreingestionState::ResetForNewFirmware {
                final_version: GPU_VERSION.to_string(),
                upgrade_type: FirmwareComponentType::Gpu,
                power_drains_needed: Some(case.power_drains_needed),
                delay_until: None,
                last_power_drain_operation: None,
            },
            &mut txn,
        )
        .await?;
        txn.commit().await?;

        let timepoint = redfish_sim.timepoint();
        let mut drain_states = Vec::new();

        // Run passes until the endpoint leaves ResetForNewFirmware. After
        // each pass that stays in that state, record the drain step.
        //
        // One drain takes three passes (Off, Powercycle, On) and a fourth pass that
        // leaves ResetForNewFirmware. The extra passes let a drain that keeps
        // running show up in `drain_states` instead of being cut off.
        const MAX_ITERATIONS: usize = 6;
        for _ in 0..MAX_ITERATIONS {
            mgr.run_single_iteration().await?;

            let endpoint = db::explored_endpoints::find_all_by_ip(ip_addr, &pool)
                .await?
                .remove(0);
            let PreingestionState::ResetForNewFirmware {
                final_version,
                upgrade_type,
                power_drains_needed,
                last_power_drain_operation,
                ..
            } = endpoint.preingestion_state
            else {
                break;
            };
            drain_states.push((power_drains_needed, last_power_drain_operation.clone()));
            // Skip the wait between drain steps: store the same state
            // without `delay_until`.
            let mut txn = pool.txn_begin().await?;
            db::explored_endpoints::set_preingestion_for_addresses(
                &[ip_addr],
                PreingestionState::ResetForNewFirmware {
                    final_version,
                    upgrade_type,
                    power_drains_needed,
                    delay_until: None,
                    last_power_drain_operation,
                },
                &mut txn,
            )
            .await?;
            txn.commit().await?;
        }

        // Check 1: the drain steps.
        assert_eq!(drain_states, case.expect_drain_states, "{}", case.scenario);

        // Check 2: the power commands that the BMC received in this case.
        let power_actions: Vec<_> = redfish_sim
            .actions_since(&timepoint)
            .for_host(addr)
            .into_iter()
            .filter(|action| {
                matches!(
                    action,
                    RedfishSimAction::Power(_) | RedfishSimAction::PowerFailed(_)
                )
            })
            .collect();
        let expect_power_actions: Vec<_> = case
            .expect_power_actions
            .into_iter()
            .map(RedfishSimAction::Power)
            .collect();
        assert_eq!(power_actions, expect_power_actions, "{}", case.scenario);

        // Check 3: the resets are done and the inventory reports the pushed
        // version, so the endpoint goes back to the version check.
        let endpoint = db::explored_endpoints::find_all_by_ip(ip_addr, &pool)
            .await?
            .remove(0);
        assert!(
            matches!(
                endpoint.preingestion_state,
                PreingestionState::RecheckVersions
            ),
            "{}: {:?}",
            case.scenario,
            endpoint.preingestion_state
        );
    }

    Ok(())
}

#[sqlx_test]
async fn test_preingestion_bmc_upgrade_uses_runtime_host_firmware_config(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();

    let redfish = Arc::new(RedfishSim::default());
    let start = redfish.timepoint();
    let mgr = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        redfish.clone(),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a6", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();

    let mut runtime_config = HostFirmwareConfig::from(config.host_models.get("1").unwrap().clone());
    let bmc_component = runtime_config
        .components
        .get_mut(&FirmwareComponentType::Bmc)
        .unwrap();
    bmc_component.preingest_upgrade_when_below = Some("6.50.00.00".to_string());
    // The legacy ImageURI uses the configured base verbatim, even for an opaque URI.
    let mut firmware = FirmwareEntry::standard_filename("6.50.00.00", "legacy.bfb");
    firmware.url = Some("bfb:private-user@firmware.invalid".into());
    bmc_component.known_firmware = vec![firmware];

    let mut txn = pool.txn_begin().await.unwrap();
    let addr = response.address.as_str();
    common::insert_endpoint_version(&mut txn, addr, "5.1", "1.13.2", false).await?;
    db::host_firmware_config::upsert(&mut txn, &runtime_config).await?;
    txn.commit().await?;

    mgr.run_single_iteration().await?;

    // The first submission is rejected with a response body containing the original URI.
    // The next check submits the same image successfully.
    const IMAGE_URI: &str = "bfb:private-user@firmware.invalid/legacy.bfb";
    redfish.reject_next_simple_update();
    let (guard, read_logs) = carbide_instrument::testing::capture_logs_on_current_thread();
    mgr.run_single_iteration().await?;
    mgr.run_single_iteration().await?;
    // A failed poll can reflect the submitted URI. Keep the accepted task for the next poll.
    redfish.fail_next_task_lookup(libredfish::RedfishError::GenericError {
        error: format!("Failed to get the task for {IMAGE_URI}"),
    });
    mgr.run_single_iteration().await?;
    drop(guard);

    let logs = read_logs();
    let upload = logs
        .iter()
        .find(|log| log.message == "Using simple update for firmware upload")
        .unwrap();
    assert_eq!(upload.field("filename"), Some("legacy.bfb"));
    let failed = logs
        .iter()
        .find(|log| log.message == "Simple firmware update failed")
        .expect("the rejected submission should report the BMC failure");
    assert_eq!(failed.level, tracing::Level::ERROR);
    assert_eq!(failed.field("bmc_ip_address"), Some(addr));
    assert_eq!(failed.field("error"), Some("Redfish HTTP 400"));
    let poll = logs
        .iter()
        .find(|log| log.message == "Getting Redfish task failed")
        .expect("the failed task lookup should warn before retrying");
    assert_eq!(poll.level, tracing::Level::WARN);
    assert_eq!(poll.field("bmc_ip_address"), Some(addr));
    assert_eq!(poll.field("error"), Some("Redfish request failed"));
    for log in &logs {
        assert!(!format!("{log:?}").contains("private-"), "{log:?}");
    }
    assert_eq!(
        simple_update_uris(redfish.actions_since(&start), addr),
        [IMAGE_URI; 2]
    );

    let endpoints = db::explored_endpoints::find_preingest_not_waiting_not_error(&pool).await?;
    assert_eq!(endpoints.len(), 1);
    let mut endpoint = endpoints.into_iter().next().unwrap();
    match &endpoint.preingestion_state {
        PreingestionState::UpgradeFirmwareWait(UpgradeFirmwareWait {
            task_id,
            final_version,
            upgrade_type,
            ..
        }) => {
            assert_eq!(task_id, "0");
            assert_eq!(final_version.as_str(), "6.50.00.00");
            assert_eq!(*upgrade_type, FirmwareComponentType::Bmc);
        }
        _ => {
            panic!("Bad preingestion state: {endpoint:?}");
        }
    }

    // The BMC accepted the image, but its next inventory has no version for the matching component.
    endpoint.report.service[0].inventories[0].version = None;
    let mut txn = pool.txn_begin().await?;
    assert_eq!(
        db::explored_endpoints::try_update(
            endpoint.address,
            endpoint.report_version,
            &endpoint.report,
            false,
            &mut txn,
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await?;

    let (guard, read_logs) = carbide_instrument::testing::capture_logs_on_current_thread();
    mgr.run_single_iteration().await?;
    drop(guard);
    let logs = read_logs();
    let missing = logs
        .iter()
        .find(|log| {
            log.message == "Could not find current version while waiting for firmware upgrade"
        })
        .expect("a completed upload with no reported version must explain the refresh");
    assert_eq!(missing.level, tracing::Level::ERROR);
    for (field, value) in [
        ("bmc_ip_address", addr),
        ("vendor", "dell"),
        ("model", "PowerEdge R750"),
        ("firmware_type", "BMC"),
        ("final_version", "6.50.00.00"),
        ("current_version_reported_as", "^Installed-.*__iDRAC."),
    ] {
        assert_eq!(missing.field(field), Some(value), "{field}");
    }
    for log in &logs {
        assert!(!format!("{log:?}").contains("private-"), "{log:?}");
    }
    let saved = db::explored_endpoints::find_all_by_ip(endpoint.address, &pool)
        .await?
        .remove(0);
    assert!(
        matches!(
            saved.preingestion_state,
            PreingestionState::NewFirmwareReportedWait { .. }
        ),
        "state: {:?}",
        saved.preingestion_state
    );
    assert!(saved.waiting_for_explorer_refresh);

    // The next inventory reports the target version. The wait ends, and the
    // endpoint goes back to the version check.
    let mut report = saved.report.clone();
    report.service[0].inventories[0].version = Some("6.50.00.00".to_string());
    let mut txn = pool.txn_begin().await?;
    assert_eq!(
        db::explored_endpoints::try_update(
            saved.address,
            saved.report_version,
            &report,
            false,
            &mut txn,
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await?;

    mgr.run_single_iteration().await?;

    let saved = db::explored_endpoints::find_all_by_ip(endpoint.address, &pool)
        .await?
        .remove(0);
    assert_eq!(saved.preingestion_state, PreingestionState::RecheckVersions);

    Ok(())
}

/// Lenovo ThinkSystem SR680a V4 reports its HGX bundle as `ExpBoard_1` with hexadecimal VBIOS bytes.
/// The vbios format must handle it correctly
#[sqlx_test]
async fn test_preingestion_threshold_uses_component_version_format(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const MODEL: &str = "ThinkSystem SR680a V4";
    const OLD_BUNDLE: &str = "97.10.64.00.0C";
    const TARGET_BUNDLE: &str = "97.10.7E.00.03";

    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay = nc.create_underlay_segment(&domain).await;

    // The gpu entry as an operator writes it in metadata.toml.
    let mut config = default_config::get();
    let catalog: Firmware = toml::from_str(&format!(
        r#"
vendor = "Lenovo"
model = "{MODEL}"
ordering = ["gpu"]

[components.gpu]
current_version_reported_as = "^ExpBoard_1$"
preingest_upgrade_when_below = "{TARGET_BUNDLE}"
version_format = "vbios"

[[components.gpu.known_firmware]]
version = "{TARGET_BUNDLE}"
default = true
filename = "/dev/null"
"#
    ))?;
    assert_eq!(
        catalog.components[&FirmwareComponentType::Gpu].version_format,
        Some(FirmwareVersionFormat::Vbios)
    );
    config.host_models.insert("sr680a-v4".to_string(), catalog);

    let mgr = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        Arc::new(RedfishSim::default()),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("02:00:00:00:06:80", underlay.relay_address)
                .vendor_string("Lenovo")
                .tonic_request(),
        )
        .await?
        .into_inner();
    let address: IpAddr = response.address.parse()?;

    // The SR680a V4 exploration report from the issue, reduced to the
    // ExpBoard_1 inventory entry that the gpu component matches.
    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        vendor: Some(bmc_vendor::BMCVendor::Lenovo),
        model: Some(MODEL.to_string()),
        systems: vec![ComputerSystem {
            manufacturer: Some("Lenovo".to_string()),
            model: Some(MODEL.to_string()),
            ..Default::default()
        }],
        service: vec![Service {
            id: String::new(),
            inventories: vec![Inventory {
                id: "ExpBoard_1".to_string(),
                version: Some(OLD_BUNDLE.to_string()),
                ..Default::default()
            }],
        }],
        ..Default::default()
    };
    let mut txn = pool.txn_begin().await?;
    common::insert_endpoint_report(&mut txn, &response.address, &report).await?;
    txn.commit().await?;

    let mut state = None;
    for _ in 0..4 {
        mgr.run_single_iteration().await?;
        let endpoint = db::explored_endpoints::find_all_by_ip(address, &pool)
            .await?
            .remove(0);
        if matches!(
            endpoint.preingestion_state,
            PreingestionState::UpgradeFirmwareWait(_) | PreingestionState::Complete
        ) {
            state = Some(endpoint.preingestion_state);
            break;
        }
    }
    match state {
        Some(PreingestionState::UpgradeFirmwareWait(UpgradeFirmwareWait {
            final_version,
            upgrade_type,
            ..
        })) => {
            assert_eq!(final_version, TARGET_BUNDLE);
            assert_eq!(upgrade_type, FirmwareComponentType::Gpu);
        }
        other => panic!("SR680a V4 with {OLD_BUNDLE} must start a gpu round, got {other:?}"),
    }

    Ok(())
}

#[sqlx_test]
async fn test_preingestion_bmc_upgrade_with_url_only_files_artifacts(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let tempdir = tempfile::tempdir()?;

    const BFB_URL: &str = "https://private-user:private-password@firmware.invalid/dpu.bfb?sig=private-query#private-fragment";
    let first_artifact = tempdir.path().join("first.bin");
    let second_artifact = tempdir.path().join("second.bin");
    fs::write(&first_artifact, b"firmware-one")?;
    fs::write(&second_artifact, b"firmware-two")?;

    let mut config = default_config::get();
    config.firmware_global.firmware_download_cache_directory = tempdir.path().join("cache");
    let bmc_component = config
        .host_models
        .get_mut("1")
        .unwrap()
        .components
        .get_mut(&FirmwareComponentType::Bmc)
        .unwrap();
    bmc_component.known_firmware = vec![FirmwareEntry {
        version: "6.00.30.00".to_string(),
        default: true,
        files: vec![
            // Redfish can receive this BFB immediately because it needs no local staging.
            FirmwareFileArtifact {
                filename: None,
                url: Some(BFB_URL.into()),
                sha256: String::new(),
            },
            FirmwareFileArtifact {
                filename: None,
                url: Some(file_url(&first_artifact)),
                sha256: "bd0d2c3b17ef6983be51bfff3e505b2c365430630afe7b9f53451e3f279d39a1"
                    .to_string(),
            },
            FirmwareFileArtifact {
                filename: None,
                url: Some(file_url(&second_artifact)),
                sha256: "c46897d1cfe1d2b7341d30eaacce68ffc752738de147dc820ed016e1f51b8f14"
                    .to_string(),
            },
        ],
        ..FirmwareEntry::default()
    }];

    let redfish = Arc::new(RedfishSim::default());
    redfish.set_firmware_upload_delay(Duration::ZERO);
    let start = redfish.timepoint();
    let upload_limiter = Arc::new(tokio::sync::Semaphore::new(0));
    let mgr = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        redfish.clone(),
        env.test_meter.meter(),
        None,
        Some(upload_limiter.clone()),
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a6", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();

    let mut txn = pool.txn_begin().await.unwrap();
    let addr = response.address.as_str();
    let address = addr.parse()?;
    common::insert_endpoint_version(&mut txn, addr, "4.9", "1.13.2", false).await?;
    db::explored_endpoints::set_preingestion_for_addresses(
        &[address],
        PreingestionState::CheckFirmware,
        &mut txn,
    )
    .await?;
    txn.commit().await?;

    // Each endpoint runs in a spawned task on the single-threaded SQLx runtime.
    let (guard, read_logs) = carbide_instrument::testing::capture_logs_on_current_thread();
    // A full upload queue defers this endpoint until a permit becomes available.
    mgr.run_single_iteration().await?;
    let deferred = db::explored_endpoints::find_all_by_ip(address, &pool)
        .await?
        .remove(0);
    assert_eq!(
        deferred.preingestion_state,
        PreingestionState::CheckFirmware
    );
    assert!(simple_update_uris(redfish.actions_since(&start), addr).is_empty());
    upload_limiter.add_permits(1);
    for index in 0..3 {
        run_until_firmware_number(&mgr, &pool, index).await?;
    }
    drop(guard);
    let logs = read_logs();
    for log in &logs {
        assert!(!format!("{log:?}").contains("private-"), "{log:?}");
    }
    for (message, index) in [
        (
            "Deferring firmware installation because too many uploads are active",
            "0",
        ),
        ("Installing firmware", "0"),
        ("Installing firmware chain step", "1"),
        ("Installing firmware chain step", "2"),
        ("Using simple update for firmware upload", "0"),
    ] {
        let log = logs
            .iter()
            .find(|log| log.message == message && log.field("firmware_number") == Some(index))
            .unwrap_or_else(|| panic!("missing {message} for artifact {index}"));
        assert_eq!(log.field("bmc_ip_address"), Some(addr));
        assert_eq!(log.field("firmware_type"), Some("BMC"));
        assert_eq!(log.field("final_version"), Some("6.00.30.00"));
        if message == "Using simple update for firmware upload" {
            assert_eq!(log.field("filename"), Some("dpu.bfb"));
        }
    }
    assert_eq!(
        simple_update_uris(redfish.actions_since(&start), addr),
        [BFB_URL]
    );

    Ok(())
}

#[sqlx_test]
async fn test_preingestion_preupdate_powercycling(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;

    let config = default_config::get();
    tracing::debug!(host_models = ?config.host_models, "Using host models");

    let mgr = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        Arc::new(RedfishSim::default()),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a6", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();

    let mut txn = pool.txn_begin().await.unwrap();
    let addr = response.address.as_str();
    common::insert_endpoint_version(&mut txn, addr, "4.9", "1.1", true).await?;
    txn.commit().await?;

    mgr.run_single_iteration().await?;
    mgr.run_single_iteration().await?;
    // The "upload" is synchronous now and will be complete at this point.

    // Expect "reset" the BMC
    let endpoints = db::explored_endpoints::find_preingest_not_waiting_not_error(&pool).await?;
    let endpoint = endpoints.first().unwrap();
    match &endpoint.preingestion_state {
        PreingestionState::InitialReset { phase, .. } => {
            assert_eq!(*phase, InitialResetPhase::BMCWasReset);
        }
        _ => {
            panic!("Bad preingestion state: {:?}", endpoint.preingestion_state);
        }
    }
    mgr.run_single_iteration().await?;

    // Expect WaitHostBoot
    let mut txn = pool.txn_begin().await.unwrap();
    let endpoints =
        db::explored_endpoints::find_preingest_not_waiting_not_error(txn.as_mut()).await?;
    let endpoint = endpoints.first().unwrap();
    match &endpoint.preingestion_state {
        PreingestionState::InitialReset { phase, .. } => {
            assert_eq!(*phase, InitialResetPhase::WaitHostBoot);
        }
        _ => {
            panic!("Bad preingestion state: {:?}", endpoint.preingestion_state);
        }
    }
    // Pretend we waited
    db::explored_endpoints::pregestion_hostboot_time_test(
        IpAddr::V4(Ipv4Addr::from_str(addr).unwrap()),
        &mut txn,
    )
    .await?;
    txn.commit().await?;
    mgr.run_single_iteration().await?;

    // Recheck versions
    let endpoints = db::explored_endpoints::find_preingest_not_waiting_not_error(&pool).await?;
    let endpoint = endpoints.first().unwrap();
    assert_eq!(
        endpoint.preingestion_state,
        PreingestionState::RecheckVersions
    );
    mgr.run_single_iteration().await?;

    // At this point, we expect that it shows as having completed upload
    let mut txn = pool.txn_begin().await.unwrap();

    let endpoints =
        db::explored_endpoints::find_preingest_not_waiting_not_error(txn.as_mut()).await?;
    assert!(endpoints.len() == 1);
    let mut endpoint = endpoints.into_iter().next().unwrap();
    match &endpoint.preingestion_state {
        // We expect it to be waiting for task completion
        PreingestionState::UpgradeFirmwareWait(UpgradeFirmwareWait {
            task_id,
            final_version,
            upgrade_type,
            ..
        }) => {
            println!("Waiting on {task_id} {upgrade_type:?} {final_version}");
        }
        _ => {
            panic!("Bad preingestion state: {:?}", endpoint.preingestion_state);
        }
    }

    // Now we simulate site explorer coming through and reading the new updated version
    endpoint.report.service[0].inventories[0].version = Some("6.00.30.00".to_string());
    assert_eq!(
        db::explored_endpoints::try_update(
            endpoint.address,
            endpoint.report_version,
            &endpoint.report,
            false,
            &mut txn
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );

    txn.commit().await?;

    for state in [
        PowerDrainState::Off,
        PowerDrainState::Powercycle,
        PowerDrainState::On,
        PowerDrainState::Off,
        PowerDrainState::Powercycle,
        PowerDrainState::On,
    ] {
        mgr.run_single_iteration().await?;

        let mut txn = pool.txn_begin().await.unwrap();
        let endpoints = db::explored_endpoints::find_all(txn.as_mut()).await?;
        assert!(endpoints.len() == 1);
        let mut endpoint = endpoints.into_iter().next().unwrap();
        tracing::debug!(
            expected_power_drain_state = ?state,
            "Checking expected preingestion state"
        );
        match &endpoint.preingestion_state {
            PreingestionState::ResetForNewFirmware {
                delay_until,
                last_power_drain_operation,
                ..
            } => {
                assert!(delay_until.is_some());
                assert_eq!(last_power_drain_operation.clone().unwrap(), state);
                println!("Rechecking versions");
            }
            _ => {
                panic!("Bad preingestion state: {:?}", endpoint.preingestion_state);
            }
        }

        // At some point in here we would have picked up the new version
        endpoint.report.service[0].inventories[1].version = Some("1.13.2".to_string());
        assert_eq!(
            db::explored_endpoints::try_update(
                endpoint.address,
                endpoint.report_version,
                &endpoint.report,
                false,
                &mut txn
            )
            .await?,
            db::ConditionalWrite::Applied(())
        );

        txn.commit().await?;
    }

    mgr.run_single_iteration().await?;
    let endpoints = db::explored_endpoints::find_all(&pool).await?;
    assert!(endpoints.len() == 1);
    let endpoint = endpoints.first().unwrap();
    let PreingestionState::RecheckVersions = endpoint.preingestion_state else {
        panic!("Not in recheck versions: {:?}", endpoint.preingestion_state);
    };

    // Now it should go to completion
    mgr.run_single_iteration().await?;
    assert!(
        db::explored_endpoints::find_preingest_not_waiting_not_error(&pool)
            .await?
            .is_empty()
    );
    assert!(
        db::explored_endpoints::find_all_preingestion_complete(&pool)
            .await?
            .len()
            == 1
    );

    Ok(())
}

#[sqlx_test]
async fn test_preingestion_preupdate_fails_if_host_never_reaches_on_after_restart(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();

    let redfish_sim = Arc::new(RedfishSim::default());
    redfish_sim.set_paused_when_off(true);
    redfish_sim.set_force_restart_leaves_power_unchanged(true);
    let mgr = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        redfish_sim.clone(),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a8", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();
    let ip_addr = IpAddr::from_str(&response.address)?;

    let mut txn = pool.txn_begin().await?;
    common::insert_endpoint_version(&mut txn, &response.address, "4.9", "1.1", true).await?;
    common::mark_endpoint_bluefield3(&mut txn, ip_addr).await?;
    let endpoint = db::explored_endpoints::find_all_by_ip(ip_addr, &mut txn)
        .await?
        .pop()
        .expect("endpoint should exist");
    assert_eq!(endpoint.report.identify_dpu(), Some(DpuModel::BlueField3));
    txn.commit().await?;

    mgr.run_single_iteration().await?;
    mgr.run_single_iteration().await?;
    let endpoint = db::explored_endpoints::find_all_by_ip(ip_addr, &pool)
        .await?
        .pop()
        .expect("endpoint should exist");
    assert!(matches!(
        endpoint.preingestion_state,
        PreingestionState::InitialReset {
            phase: InitialResetPhase::BMCWasReset,
            ..
        }
    ));

    let restart_timepoint = redfish_sim.timepoint();
    let mut txn = pool.txn_begin().await?;
    db::explored_endpoints::pregestion_hostboot_time_test(ip_addr, &mut txn).await?;
    txn.commit().await?;
    mgr.run_single_iteration().await?;
    let endpoint = db::explored_endpoints::find_all_by_ip(ip_addr, &pool)
        .await?
        .pop()
        .expect("endpoint should exist");
    assert!(matches!(
        endpoint.preingestion_state,
        PreingestionState::InitialReset {
            phase: InitialResetPhase::WaitHostBoot,
            ..
        }
    ));
    assert!(
        redfish_sim
            .actions_since(&restart_timepoint)
            .for_host(&ip_addr.to_string())
            .contains(&RedfishSimAction::Power(SystemPowerControl::ForceRestart)),
        "the simulator should accept ForceRestart while leaving the DPU paused"
    );

    let mut txn = pool.txn_begin().await?;
    db::explored_endpoints::pregestion_hostboot_time_test(ip_addr, &mut txn).await?;
    txn.commit().await?;
    mgr.run_single_iteration().await?;

    let state = db::explored_endpoints::find_all_by_ip(ip_addr, &pool)
        .await?
        .pop()
        .expect("endpoint should exist")
        .preingestion_state;
    assert_ne!(state, PreingestionState::RecheckVersions);
    match state {
        PreingestionState::Failed { reason } => assert_eq!(
            reason,
            "Host never reached On after restart during firmware pre-update reset"
        ),
        other => panic!("expected Failed before RecheckVersions, got: {other:?}"),
    }

    Ok(())
}

/// A non-DPU host that stays unreachable after the BMC reset fails the pre-update
/// reset 30 minutes after the reset, without ever being sent On.
#[sqlx_test]
async fn test_preingestion_preupdate_fails_if_host_never_powers_on_after_bmc_reset(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();

    let redfish_sim = Arc::new(RedfishSim::default());
    redfish_sim.set_bmc_reset_unavailable_polls(usize::MAX);
    let mgr = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        redfish_sim.clone(),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a9", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();
    let ip_addr = IpAddr::from_str(&response.address)?;

    let mut txn = pool.txn_begin().await?;
    common::insert_endpoint_version(&mut txn, &response.address, "4.9", "1.1", true).await?;
    txn.commit().await?;

    let timepoint = redfish_sim.timepoint();
    mgr.run_single_iteration().await?;
    mgr.run_single_iteration().await?;
    let endpoint = db::explored_endpoints::find_all_by_ip(ip_addr, &pool)
        .await?
        .pop()
        .expect("endpoint should exist");
    assert!(matches!(
        endpoint.preingestion_state,
        PreingestionState::InitialReset {
            phase: InitialResetPhase::BMCWasReset,
            ..
        }
    ));

    let mut txn = pool.txn_begin().await?;
    db::explored_endpoints::pregestion_hostboot_time_test(ip_addr, &mut txn).await?;
    txn.commit().await?;
    mgr.run_single_iteration().await?;

    let state = db::explored_endpoints::find_all_by_ip(ip_addr, &pool)
        .await?
        .pop()
        .expect("endpoint should exist")
        .preingestion_state;
    match state {
        PreingestionState::Failed { reason } => assert_eq!(
            reason,
            "Host did not power on within 30 minutes of the BMC reset"
        ),
        other => panic!("expected Failed, got: {other:?}"),
    }
    assert!(
        !redfish_sim
            .actions_since(&timepoint)
            .for_host(&ip_addr.to_string())
            .contains(&RedfishSimAction::Power(SystemPowerControl::On)),
        "On must not be sent while the BMC is still unavailable"
    );

    Ok(())
}

/// A host still reporting PoweringOn at the boot-wait check is rechecked on the
/// next iteration instead of failing the pre-update reset.
#[sqlx_test]
async fn test_preingestion_preupdate_rechecks_host_still_powering_on(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let config = default_config::get();

    let redfish_sim = Arc::new(RedfishSim::default());
    let mgr = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        redfish_sim.clone(),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:aa", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();
    let ip_addr = IpAddr::from_str(&response.address)?;

    let mut txn = pool.txn_begin().await?;
    common::insert_endpoint_version(&mut txn, &response.address, "4.9", "1.1", true).await?;
    txn.commit().await?;

    async fn state_of(
        pool: &sqlx::PgPool,
        ip_addr: IpAddr,
    ) -> Result<PreingestionState, Box<dyn std::error::Error>> {
        let state = db::explored_endpoints::find_all_by_ip(ip_addr, pool)
            .await?
            .pop()
            .expect("endpoint should exist")
            .preingestion_state;
        Ok(state)
    }

    mgr.run_single_iteration().await?;
    mgr.run_single_iteration().await?;
    assert!(matches!(
        state_of(&pool, ip_addr).await?,
        PreingestionState::InitialReset {
            phase: InitialResetPhase::BMCWasReset,
            ..
        }
    ));
    mgr.run_single_iteration().await?;
    assert!(matches!(
        state_of(&pool, ip_addr).await?,
        PreingestionState::InitialReset {
            phase: InitialResetPhase::WaitHostBoot,
            ..
        }
    ));

    for transient in [PowerState::PoweringOn, PowerState::Reset] {
        redfish_sim.set_power_state(&ip_addr.to_string(), transient);
        let mut txn = pool.txn_begin().await?;
        db::explored_endpoints::pregestion_hostboot_time_test(ip_addr, &mut txn).await?;
        txn.commit().await?;
        mgr.run_single_iteration().await?;
        assert!(
            matches!(
                state_of(&pool, ip_addr).await?,
                PreingestionState::InitialReset {
                    phase: InitialResetPhase::WaitHostBoot,
                    ..
                }
            ),
            "{transient:?} must be rechecked, not failed"
        );
    }

    redfish_sim.set_power_state(&ip_addr.to_string(), PowerState::On);
    let mut txn = pool.txn_begin().await?;
    db::explored_endpoints::pregestion_hostboot_time_test(ip_addr, &mut txn).await?;
    txn.commit().await?;
    mgr.run_single_iteration().await?;
    assert_eq!(
        state_of(&pool, ip_addr).await?,
        PreingestionState::RecheckVersions
    );

    Ok(())
}

/// Isolates the URI received by the BMC from unrelated discovery and power actions.
fn simple_update_uris(actions: RedfishSimActions, addr: &str) -> Vec<String> {
    actions
        .for_host(addr)
        .into_iter()
        .filter_map(|action| match action {
            RedfishSimAction::FirmwareSimpleUpdate(uri) => Some(uri),
            _ => None,
        })
        .collect()
}

fn file_url(path: &Path) -> String {
    format!("file://{}", path.display())
}

async fn run_until_firmware_number(
    mgr: &PreingestionManager,
    pool: &PgPool,
    expected_firmware_number: u32,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut last_state = None;
    for _ in 0..10 {
        mgr.run_single_iteration().await?;

        let endpoints = db::explored_endpoints::find_all(pool).await?;
        let Some(endpoint) = endpoints.first() else {
            continue;
        };
        last_state = Some(endpoint.preingestion_state.clone());

        if let PreingestionState::UpgradeFirmwareWait(UpgradeFirmwareWait {
            firmware_number, ..
        }) = endpoint.preingestion_state
            && firmware_number == Some(expected_firmware_number)
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    panic!(
        "Expected preingestion firmware_number {expected_firmware_number:?}, last state: {last_state:?}"
    );
}

#[sqlx_test]
async fn test_preingestion_upgrade_script(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool.clone()).build().await;
    let domain = env.test_domain().await;
    let nc = env.network_controller();
    let underlay_segment = nc.create_underlay_segment(&domain).await;
    let mut config = default_config::get();

    let (script, host_models) = script_setup();
    config.host_models = host_models;

    let mgr = PreingestionManager::new(
        pool.clone(),
        config.preingestion_manager(),
        Arc::new(RedfishSim::default()),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        config.ntp_servers.clone(),
        env.api().instrumentation().clone(),
    );

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder("b8:3f:d2:90:97:a6", underlay_segment.relay_address)
                .vendor_string("iDRac")
                .tonic_request(),
        )
        .await?
        .into_inner();

    let addr = response.address.as_str();
    let mut txn = pool.txn_begin().await.unwrap();
    db::explored_endpoints::delete(&mut txn, IpAddr::from_str(addr).unwrap()).await?;
    common::insert_endpoint_version(&mut txn, addr, "0", "0", false).await?;
    txn.commit().await?;

    mgr.run_single_iteration().await?;
    mgr.run_single_iteration().await?;

    let endpoints = db::explored_endpoints::find_preingest_not_waiting_not_error(&pool).await?;
    assert!(endpoints.len() == 1);
    let endpoint = endpoints.first().unwrap();
    match &endpoint.preingestion_state {
        // We expect it to be waiting for task completion
        PreingestionState::ScriptRunning => {}
        _ => {
            panic!("Bad preingestion state: {endpoint:?}");
        }
    }

    let mut script_connection = script
        .wait_until_started()
        .await
        .expect("wait for firmware script to validate its BMC IP and connect");
    tokio::time::timeout(Duration::from_secs(30), script_connection.write_all(b"\n"))
        .await
        .expect("firmware script release timed out")
        .expect("release firmware script");
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            mgr.run_single_iteration().await?;
            let endpoints =
                db::explored_endpoints::find_preingest_not_waiting_not_error(&pool).await?;
            assert_eq!(endpoints.len(), 1);
            let endpoint = endpoints.first().unwrap();
            match &endpoint.preingestion_state {
                PreingestionState::ScriptRunning => {}
                PreingestionState::RecheckVersions => {
                    return Ok::<(), Box<dyn std::error::Error>>(());
                }
                _ => panic!("unexpected state while waiting for script completion: {endpoint:?}"),
            }
        }
    })
    .await
    .expect("preingestion script did not reach RecheckVersions within 30 seconds")?;

    Ok(())
}
