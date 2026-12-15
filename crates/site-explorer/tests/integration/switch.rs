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
use std::net::IpAddr;
use std::sync::Arc;

use carbide_site_explorer::SwitchCreator;
use carbide_site_explorer::config::SiteExplorerConfig;
use carbide_test_harness::prelude::*;
use carbide_test_support::Outcome::Yields;
use carbide_test_support::{Case, check_cases_async};
use db::{self, TransactionVending as _, explored_endpoints as db_explored_endpoints};
use mac_address::MacAddress;
use model::allocation_type::AllocationType;
use model::metadata::Metadata;
use model::site_explorer::{
    Chassis, ComputerSystem, EndpointExplorationReport, EndpointType, EthernetInterface,
    NvosPasswordRotationState, PreingestionState,
};
use model::switch::SwitchSearchFilter;
use rpc::forge::DhcpDiscovery;

use crate::env::{Env, expected_switch_fixture, explored_managed_switch_fixture};
use crate::machine_fixtures::discover_bmc;

#[sqlx_test]
async fn test_site_explorer_switch_discovery(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;

    let bmc_mac: MacAddress = "B8:3F:D2:90:97:C0".parse().unwrap();
    let serial_number = "SW-SN-001".to_string();
    let bmc_username = "ADMIN".to_string();
    let bmc_password = "Pwd2023".to_string();

    let response = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder(
                bmc_mac.to_string(),
                env.underlay_segment.relay_address.to_string(),
            )
            .tonic_request(),
        )
        .await?
        .into_inner();
    tracing::info!(
        mac_address = %bmc_mac,
        ip_address = %response.address,
        "DHCP assigned ip"
    );
    let switch_ip = response.address.clone();

    let mut txn = env.pool.txn_begin().await?;
    let expected_switch = model::expected_switch::ExpectedSwitch {
        expected_switch_id: None,
        bmc_mac_address: bmc_mac,
        nvos_interfaces: vec![model::expected_switch::ExpectedNvosInterface {
            mac_address: bmc_mac,
            is_primary: true,
        }],
        serial_number: serial_number.clone(),
        bmc_username: bmc_username.clone(),
        bmc_password: bmc_password.clone(),
        nvos_username: None,
        nvos_password: None,
        bmc_ip_address: None,
        nvos_ip_address: None,
        metadata: Metadata {
            name: format!("Test Switch {}", serial_number),
            description: format!("A test switch with serial {}", serial_number),
            labels: HashMap::new(),
        },
        rack_id: None,
        bmc_retain_credentials: None,
    };
    db::expected_switch::create(&mut txn, expected_switch).await?;
    txn.commit().await?;

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        explorations_per_run: 1,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(false.into()),
        create_switches: Arc::new(true.into()),
        switches_created_per_run: 1,
        ..Default::default()
    };
    let explorer = env.test_site_explorer(explorer_config);
    explorer.insert_endpoint_result(
        switch_ip.parse().unwrap(),
        Ok(EndpointExplorationReport {
            component_integrities: None,
            component_integrity_unavailable: false,
            hardware_class: None,
            endpoint_type: EndpointType::Bmc,
            last_exploration_error: None,
            last_exploration_latency: None,
            vendor: Some(bmc_vendor::BMCVendor::Nvidia),
            machine_id: None,
            managers: Vec::new(),
            systems: vec![ComputerSystem {
                serial_number: Some(serial_number.clone()),
                ..Default::default()
            }],
            chassis: vec![Chassis {
                id: "mgx_nvswitch_0".to_string(),
                model: Some("Switch".to_string()),
                manufacturer: Some("NVIDIA".to_string()),
                serial_number: Some(serial_number.clone()),
                part_number: Some(serial_number.clone()),
                ..Default::default()
            }],
            service: Vec::new(),
            versions: HashMap::default(),
            model: Some("Switch".to_string()),
            machine_setup_status: None,
            secure_boot_status: None,
            lockdown_status: None,
            power_shelf_id: None,
            switch_id: None,
            ..Default::default()
        }),
    );
    let test_meter = &env.test_harness.test_meter;

    explorer.run_single_iteration().await.unwrap();

    let explored = db_explored_endpoints::find_all(&env.pool).await.unwrap();
    assert_eq!(explored.len(), 1);
    assert_eq!(explored[0].preingestion_state, PreingestionState::Initial);
    assert!(
        db::switch::find_ids(&env.pool, SwitchSearchFilter::default())
            .await?
            .is_empty(),
        "switch creation must wait for BMC preingestion even when host creation is disabled"
    );

    for report in &explored {
        assert_eq!(report.report_version.version_nr(), 1);
        let guard = explorer.endpoint_explorer().reports.lock().unwrap();
        let res = guard.get(&report.address).unwrap();
        assert!(res.is_ok());
        assert_eq!(
            res.clone().unwrap().endpoint_type,
            report.report.endpoint_type
        );
        assert_eq!(res.clone().unwrap().vendor, report.report.vendor);
        assert_eq!(res.clone().unwrap().systems, report.report.systems);
    }

    let address = switch_ip.parse()?;
    let mut txn = env.pool.txn_begin().await?;
    db_explored_endpoints::request_exploration_for_addresses(&[address], txn.as_mut()).await?;
    txn.commit().await?;

    // Complete preingestion after this run has loaded its index. Identification
    // must read the new state instead of postponing creation until the next run.
    let blocker = explorer.endpoint_explorer().block_next_exploration();
    let complete_during_probe = async {
        blocker.wait_until_started().await;
        let mut txn = env.pool.txn_begin().await?;
        db_explored_endpoints::set_preingestion_complete(address, &mut txn).await?;
        txn.commit().await?;
        blocker.release();
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let iteration = async {
        explorer.run_single_iteration().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    tokio::try_join!(iteration, complete_during_probe)?;

    let completed = db_explored_endpoints::find_by_ips(&env.pool, vec![address]).await?;
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].preingestion_state, PreingestionState::Complete);
    assert_eq!(completed[0].report_version.version_nr(), 2);

    assert_eq!(
        test_meter
            .formatted_metric("carbide_endpoint_explorations_count")
            .unwrap(),
        "1"
    );

    let switches = db::switch::find_ids(&env.pool, SwitchSearchFilter::default()).await?;
    println!("switches: {:?}", switches);
    assert_eq!(switches.len(), 1, "Expected one switch to be created");

    // Steady state: hardware inventory must not replace the operator-declared
    // NVOS interfaces when an existing switch is explored again.
    let nvos_mac: MacAddress = "B8:3F:D2:90:97:C1".parse().unwrap();
    explorer.insert_endpoint_result(
        switch_ip.parse().unwrap(),
        Ok(EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            vendor: Some(bmc_vendor::BMCVendor::Nvidia),
            systems: vec![ComputerSystem {
                serial_number: Some(serial_number.clone()),
                ethernet_interfaces: vec![EthernetInterface {
                    id: Some("eth0".to_string()),
                    mac_address: Some(nvos_mac),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            chassis: vec![Chassis {
                id: "mgx_nvswitch_0".to_string(),
                model: Some("Switch".to_string()),
                manufacturer: Some("NVIDIA".to_string()),
                serial_number: Some(serial_number.clone()),
                part_number: Some(serial_number.clone()),
                ..Default::default()
            }],
            model: Some("Switch".to_string()),
            ..Default::default()
        }),
    );

    explorer.run_single_iteration().await.unwrap();

    let switches = db::switch::find_ids(&env.pool, SwitchSearchFilter::default()).await?;
    let expected_switches = db::expected_switch::find_all(&env.pool).await?;
    assert_eq!(
        switches.len(),
        1,
        "an existing switch must not be created again"
    );
    assert_eq!(expected_switches.len(), 1);
    assert_eq!(
        expected_switches[0].nvos_mac_addresses(),
        vec![bmc_mac],
        "exploration must preserve the expected-switch NVOS interfaces"
    );

    env.check_ingested_endpoint_rediscovery(&explorer, switch_ip.parse()?)
        .await?;
    assert_eq!(
        db::switch::find_ids(&env.pool, SwitchSearchFilter::default()).await?,
        switches,
        "rediscovery must preserve the ingested switch"
    );
    env.check_ingested_endpoint_remediation(&explorer, switch_ip.parse()?)
        .await?;

    Ok(())
}

#[sqlx_test]
async fn switch_creation_waits_for_all_known_bmc_preingestion_endpoints(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let bmc_mac: MacAddress = "B8:3F:D2:90:97:F0".parse()?;
    let nvos_mac: MacAddress = "B8:3F:D2:90:97:F1".parse()?;
    let ipv4: IpAddr = env
        .api()
        .discover_dhcp(
            DhcpDiscovery::builder(
                bmc_mac.to_string(),
                env.underlay_segment.relay_address.to_string(),
            )
            .tonic_request(),
        )
        .await?
        .into_inner()
        .address
        .parse()?;
    let ipv6: IpAddr = "2001:db8::97f0".parse()?;
    let expected_switch = expected_switch_fixture(bmc_mac, nvos_mac, "SW-DUAL-STACK");
    let ipv4_report = explored_managed_switch_fixture(nvos_mac, Some("SW-DUAL-STACK"));
    let ipv6_report = explored_managed_switch_fixture(nvos_mac, Some("SW-OTHER-ALIAS"));

    let mut txn = env.pool.txn_begin().await?;
    db::expected_switch::create(&mut txn, expected_switch.clone()).await?;
    let interfaces = db::machine_interface::find_by_mac_address(&mut *txn, bmc_mac).await?;
    let interface_id = interfaces
        .first()
        .expect("DHCP created the BMC interface")
        .id;
    db::machine_interface_address::insert(&mut txn, interface_id, ipv6, AllocationType::Dhcp)
        .await?;
    db_explored_endpoints::insert(ipv4, &ipv4_report, false, &mut txn).await?;
    db_explored_endpoints::set_preingestion_complete(ipv4, &mut txn).await?;
    txn.commit().await?;

    let switch_creator =
        SwitchCreator::new(env.pool.clone(), (&SiteExplorerConfig::default()).into());
    let cases = [
        ("allocated but unexplored address", None, false),
        (
            "NVOS job pending",
            Some(PreingestionState::NvosPasswordRotation {
                rotation_state: NvosPasswordRotationState::Rotate {
                    target_version: 1,
                    job_id: Some("pending-job".to_string()),
                },
            }),
            false,
        ),
        (
            "failed preingestion",
            Some(PreingestionState::Failed {
                reason: "preingestion failed".to_string(),
            }),
            false,
        ),
        (
            "waiting for explorer refresh",
            Some(PreingestionState::FirmwareCheckRefreshWait),
            true,
        ),
    ];
    for (scenario, state, waiting_for_refresh) in cases {
        let mut txn = env.pool.txn_begin().await?;
        db_explored_endpoints::delete(&mut txn, ipv6).await?;
        if let Some(state) = &state {
            db_explored_endpoints::insert(ipv6, &ipv6_report, false, &mut txn).await?;
            db_explored_endpoints::set_preingestion_for_addresses(&[ipv6], state.clone(), &mut txn)
                .await?;
        }
        if waiting_for_refresh {
            db_explored_endpoints::set_waiting_for_explorer_refresh(ipv6, &mut txn).await?;
        }
        txn.commit().await?;

        // Exercise the creation transaction directly: a Complete IPv4 candidate
        // must not bypass an unexplored or unfinished IPv6 alias, even when it is not runnable.
        assert!(
            !switch_creator
                .create_managed_switch(ipv4, &expected_switch, &env.pool)
                .await?,
            "{scenario}"
        );
        assert!(
            db::switch::find_ids(&env.pool, SwitchSearchFilter::default())
                .await?
                .is_empty(),
            "{scenario}"
        );
        let endpoints = db_explored_endpoints::find_by_ips(&env.pool, vec![ipv4, ipv6]).await?;
        assert_eq!(
            endpoints.len(),
            1 + usize::from(state.is_some()),
            "{scenario}"
        );
        for endpoint in endpoints {
            let expected_state = if endpoint.address == ipv4 {
                Some(PreingestionState::Complete)
            } else {
                state.clone()
            };
            assert_eq!(
                Some(endpoint.preingestion_state),
                expected_state,
                "{scenario}"
            );
        }
    }

    let mut txn = env.pool.txn_begin().await?;
    db_explored_endpoints::set_preingestion_complete(ipv6, &mut txn).await?;
    txn.commit().await?;
    let pool = &env.pool;
    let creator = &switch_creator;
    let expected = &expected_switch;
    check_cases_async(
        [
            Case {
                scenario: "IPv4 candidate uses its own report",
                input: ipv4,
                expect: Yields(vec![ipv4_report.clone().generate_switch_id()?.unwrap()]),
            },
            Case {
                scenario: "IPv6 candidate uses its own report",
                input: ipv6,
                expect: Yields(vec![ipv6_report.clone().generate_switch_id()?.unwrap()]),
            },
        ],
        |address| async move {
            assert!(
                creator
                    .create_managed_switch(address, expected, pool)
                    .await
                    .expect("create the switch from the selected address")
            );
            let ids = db::switch::find_ids(pool, SwitchSearchFilter::default())
                .await
                .expect("reload the committed switch");

            // Keep both reports unchanged while selecting the other alias next.
            let mut txn = pool.txn_begin().await.expect("begin switch removal");
            for id in &ids {
                db::switch::final_delete(*id, &mut txn)
                    .await
                    .expect("remove the switch before the next candidate");
            }
            txn.commit().await.expect("commit switch removal");
            Ok::<_, ()>(ids)
        },
    )
    .await;

    Ok(())
}

#[sqlx_test]
async fn switch_creation_rechecks_report_and_preserves_declared_nvos_interfaces(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let bmc_mac: MacAddress = "B8:3F:D2:90:97:E0".parse()?;
    let declared_nvos_mac: MacAddress = "B8:3F:D2:90:97:E1".parse()?;
    let observed_nvos_mac: MacAddress = "B8:3F:D2:90:97:E2".parse()?;
    let expected_switch = expected_switch_fixture(bmc_mac, declared_nvos_mac, "SW-AUTHORITATIVE");
    let bmc_ip = discover_bmc(env.api(), env.underlay_segment, bmc_mac, "NVIDIA/OOB").await;
    let switch_report =
        explored_managed_switch_fixture(observed_nvos_mac, Some("SW-AUTHORITATIVE"));

    let mut txn = env.pool.txn_begin().await?;
    db::expected_switch::create(&mut txn, expected_switch.clone()).await?;
    db_explored_endpoints::insert(bmc_ip, &switch_report, false, &mut txn).await?;
    db_explored_endpoints::set_preingestion_complete(bmc_ip, &mut txn).await?;
    txn.commit().await?;

    let switch_creator =
        SwitchCreator::new(env.pool.clone(), (&SiteExplorerConfig::default()).into());
    // Both rejected reports still have usable identity material. Only the
    // creation-time type/class check keeps them out of switch inventory.
    let switch_id = switch_report.clone().generate_switch_id()?.unwrap();
    let cases = [
        (
            "unknown endpoint with switch chassis",
            EndpointExplorationReport {
                endpoint_type: EndpointType::Unknown,
                ..switch_report.clone()
            },
            false,
        ),
        (
            "BMC with identity but no switch classification",
            EndpointExplorationReport {
                chassis: vec![Chassis {
                    id: "Chassis_0".to_string(),
                    ..switch_report.chassis[0].clone()
                }],
                ..switch_report.clone()
            },
            false,
        ),
        ("eligible switch BMC", switch_report, true),
    ];
    for (scenario, report, expected_created) in cases {
        assert_eq!(report.clone().generate_switch_id()?, Some(switch_id));
        let endpoint = db_explored_endpoints::find_all_by_ip(bmc_ip, &env.pool)
            .await?
            .pop()
            .unwrap();
        let mut txn = env.pool.txn_begin().await?;
        assert_eq!(
            db_explored_endpoints::try_update(
                bmc_ip,
                endpoint.report_version,
                &report,
                false,
                txn.as_mut(),
            )
            .await?,
            db::ConditionalWrite::Applied(())
        );
        txn.commit().await?;
        assert_eq!(
            switch_creator
                .create_managed_switch(bmc_ip, &expected_switch, &env.pool)
                .await?,
            expected_created,
            "{scenario}"
        );
        assert_eq!(
            db::switch::find_ids(&env.pool, SwitchSearchFilter::default()).await?,
            if expected_created {
                vec![switch_id]
            } else {
                vec![]
            },
            "{scenario}"
        );
    }

    let reloaded = db::expected_switch::find_by_bmc_mac_address(&env.pool, bmc_mac)
        .await?
        .expect("expected switch");
    assert_eq!(reloaded.nvos_interfaces, expected_switch.nvos_interfaces);

    Ok(())
}

/// When a switch is rediscovered with a chassis serial that hashes to a new
/// `SwitchId`, the BMC MAC check must keep us from inserting a second record.
#[sqlx_test]
async fn switch_skips_creation_when_bmc_mac_already_used(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let bmc_mac: MacAddress = "B8:3F:D2:90:97:D0".parse().unwrap();
    let nvos_mac: MacAddress = "B8:3F:D2:90:97:D1".parse().unwrap();

    let expected_switch = expected_switch_fixture(bmc_mac, nvos_mac, "SW-DRIFT");
    let bmc_ip = discover_bmc(env.api(), env.underlay_segment, bmc_mac, "NVIDIA/OOB").await;
    let switch_report = explored_managed_switch_fixture(nvos_mac, Some("SW-DRIFT-v1"));
    let mut txn = env.pool.txn_begin().await?;
    db::expected_switch::create(&mut txn, expected_switch.clone()).await?;
    db_explored_endpoints::insert(bmc_ip, &switch_report, false, &mut txn).await?;
    db_explored_endpoints::set_preingestion_complete(bmc_ip, &mut txn).await?;
    txn.commit().await?;

    let switch_creator =
        SwitchCreator::new(env.pool.clone(), (&SiteExplorerConfig::default()).into());

    // First discovery, we get a real serial, which succeeds,
    // and inserts a switches row.
    assert!(
        switch_creator
            .create_managed_switch(bmc_ip, &expected_switch, &env.pool)
            .await?,
        "first discovery must create a switch row"
    );

    let ids_after_first = db::switch::find_ids(&env.pool, SwitchSearchFilter::default()).await?;
    assert_eq!(ids_after_first.len(), 1);
    let original_id = ids_after_first[0];

    // Second discovery, we hit the same BMC MAC, but get a different chassis serial.
    // Without the BMC MAC check, this would give us a different SwitchId and insert
    // a second record.
    let endpoint = db_explored_endpoints::find_all_by_ip(bmc_ip, &env.pool)
        .await?
        .pop()
        .expect("the first report exists");
    let refreshed_report = explored_managed_switch_fixture(nvos_mac, Some("SW-DRIFT-v2"));
    let mut txn = env.pool.txn_begin().await?;
    assert_eq!(
        db_explored_endpoints::try_update(
            endpoint.address,
            endpoint.report_version,
            &refreshed_report,
            false,
            txn.as_mut(),
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await?;
    assert!(
        !switch_creator
            .create_managed_switch(bmc_ip, &expected_switch, &env.pool)
            .await?,
        "second discovery with drifted fingerprint must not create a duplicate row"
    );

    let ids_after_second = db::switch::find_ids(&env.pool, SwitchSearchFilter::default()).await?;
    assert_eq!(
        ids_after_second,
        vec![original_id],
        "exactly one switch row, original ID preserved"
    );

    Ok(())
}

/// A selected address can move to another BMC and receive a new report before
/// creation. The old expected switch must not consume the replacement identity.
#[sqlx_test]
async fn switch_creation_rejects_a_reassigned_candidate_address(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let old_mac: MacAddress = "B8:3F:D2:90:97:D4".parse()?;
    let new_mac: MacAddress = "B8:3F:D2:90:97:D6".parse()?;
    let candidate_ip = discover_bmc(env.api(), env.underlay_segment, old_mac, "NVIDIA/OOB").await;
    discover_bmc(env.api(), env.underlay_segment, new_mac, "NVIDIA/OOB").await;
    let expected_old = expected_switch_fixture(old_mac, old_mac, "SW-OLD-OWNER");
    let expected_new = expected_switch_fixture(new_mac, new_mac, "SW-NEW-OWNER");
    let old_report = explored_managed_switch_fixture(old_mac, Some("SW-OLD-OWNER"));
    let new_report = explored_managed_switch_fixture(new_mac, Some("SW-NEW-OWNER"));
    let new_id = new_report.clone().generate_switch_id()?.unwrap();
    assert_ne!(old_report.clone().generate_switch_id()?, Some(new_id));

    let mut txn = env.pool.txn_begin().await?;
    db::expected_switch::create(&mut txn, expected_old.clone()).await?;
    db::expected_switch::create(&mut txn, expected_new.clone()).await?;
    let old_interface = db::machine_interface::find_by_mac_address(&mut *txn, old_mac)
        .await?
        .remove(0);
    let new_interface = db::machine_interface::find_by_mac_address(&mut *txn, new_mac)
        .await?
        .remove(0);
    db::machine_interface_address::assign_static(&mut txn, old_interface.id, candidate_ip).await?;
    db_explored_endpoints::insert(candidate_ip, &old_report, false, &mut txn).await?;
    db_explored_endpoints::set_preingestion_complete(candidate_ip, &mut txn).await?;
    txn.commit().await?;
    let selected = db_explored_endpoints::find_all_by_ip(candidate_ip, &env.pool)
        .await?
        .pop()
        .unwrap();

    // These are the same locked address writes used by static remove/assign.
    // Neither removes the completed exploration row at the reassigned IP.
    let mut txn = env.pool.txn_begin().await?;
    assert_eq!(
        db::machine_interface_address::delete_by_address_and_mac(
            &mut txn,
            candidate_ip,
            old_mac,
            AllocationType::Static,
        )
        .await?,
        vec![old_interface.id]
    );
    db::machine_interface_address::assign_static(&mut txn, new_interface.id, candidate_ip).await?;
    assert_eq!(
        db_explored_endpoints::try_update(
            candidate_ip,
            selected.report_version,
            &new_report,
            false,
            txn.as_mut(),
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await?;

    let switch_creator =
        SwitchCreator::new(env.pool.clone(), (&SiteExplorerConfig::default()).into());
    assert!(
        !switch_creator
            .create_managed_switch(candidate_ip, &expected_old, &env.pool)
            .await?,
        "the retained candidate no longer belongs to the old expected switch"
    );
    assert!(
        db::switch::find_ids(&env.pool, Default::default())
            .await?
            .is_empty()
    );
    for id in [old_interface.id, new_interface.id] {
        assert!(
            db::machine_interface::find_one(&env.pool, id)
                .await?
                .switch_id
                .is_none()
        );
    }

    assert!(
        switch_creator
            .create_managed_switch(candidate_ip, &expected_new, &env.pool)
            .await?,
        "the current owner can still be ingested"
    );
    assert_eq!(
        db::switch::find_ids(&env.pool, Default::default()).await?,
        vec![new_id]
    );
    assert_eq!(
        db::machine_interface::find_one(&env.pool, new_interface.id)
            .await?
            .switch_id,
        Some(new_id)
    );
    let old_interface = db::machine_interface::find_one(&env.pool, old_interface.id).await?;
    assert!(old_interface.switch_id.is_none());
    assert!(old_interface.addresses.is_empty());
    Ok(())
}

/// A switch BMC reporting `"NA"` for its chassis serial is treated as a
/// missing serial: `generate_switch_id` should error with
/// `MissingHardwareInfo::Serial` rather than give us a junk `SwitchId`, and
/// no record gets created. The next exploration cycle picks the switch up
/// once a real serial is reported.
#[sqlx_test]
async fn switch_treats_na_chassis_serial_as_missing(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let bmc_mac: MacAddress = "B8:3F:D2:90:97:D2".parse().unwrap();
    let nvos_mac: MacAddress = "B8:3F:D2:90:97:D3".parse().unwrap();

    let expected_switch = expected_switch_fixture(bmc_mac, nvos_mac, "SW-NA");
    let bmc_ip = discover_bmc(env.api(), env.underlay_segment, bmc_mac, "NVIDIA/OOB").await;
    let switch_report = explored_managed_switch_fixture(nvos_mac, Some("NA"));
    let mut txn = env.pool.txn_begin().await?;
    db::expected_switch::create(&mut txn, expected_switch.clone()).await?;
    db_explored_endpoints::insert(bmc_ip, &switch_report, false, &mut txn).await?;
    db_explored_endpoints::set_preingestion_complete(bmc_ip, &mut txn).await?;
    txn.commit().await?;

    let switch_creator =
        SwitchCreator::new(env.pool.clone(), (&SiteExplorerConfig::default()).into());

    let result = switch_creator
        .create_managed_switch(bmc_ip, &expected_switch, &env.pool)
        .await;
    assert!(
        result.is_err(),
        "placeholder NA chassis serial must surface as an error, got: {result:?}"
    );

    let ids = db::switch::find_ids(&env.pool, SwitchSearchFilter::default()).await?;
    assert!(
        ids.is_empty(),
        "no switch row must be inserted when chassis serial is NA"
    );

    Ok(())
}
