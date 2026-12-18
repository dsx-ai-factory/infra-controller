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

use carbide_test_harness::prelude::*;
use carbide_test_harness::test_support::fixture_config::{
    FixtureDefault as _, ManagedHostConfigExt as _,
};
use model::expected_machine::{ExpectedInterface, ExpectedMachine, ExpectedMachineData};
use model::site_explorer::{BlueFieldOperatingMode, EndpointExplorationReport};
use model::test_support::{DpuConfig, ManagedHostConfig};

#[sqlx_test]
async fn test_find_explored_managed_hosts_by_ids(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = TestHarness::builder(pool).build().await;

    let dpu_ip: IpAddr = "192.0.2.11".parse()?;
    let fallback_ip: IpAddr = "192.0.2.12".parse()?;
    let dpu = DpuConfig::default();
    let fallback = DpuConfig::default();
    let host = ManagedHostConfig::default().with_dpus(vec![dpu.clone()]);
    let host_mac = host.bmc_mac_address;
    let underlay = env
        .network_controller()
        .create_underlay_segment(&env.test_domain().await)
        .await;
    let host_ip: IpAddr = env
        .api()
        .discover_dhcp(
            rpc::forge::DhcpDiscovery::builder(host_mac, underlay.relay_address).tonic_request(),
        )
        .await?
        .into_inner()
        .address
        .parse()?;

    let mut txn = env.db_txn().await;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: host_mac,
            data: ExpectedMachineData {
                fallback_dpu_serial_numbers: vec![format!(" {}", fallback.serial)],
                interfaces: vec![ExpectedInterface {
                    mac_address: Some(dpu.host_mac_address),
                    primary: Some(true),
                    ..Default::default()
                }],
                ..Default::default()
            },
        },
    )
    .await?;
    let host_report: EndpointExplorationReport = host.into();
    let dpu_report: EndpointExplorationReport = dpu.clone().into();
    db::explored_endpoints::insert(host_ip, &host_report, false, &mut txn).await?;
    db::explored_endpoints::insert(dpu_ip, &dpu_report, false, &mut txn).await?;
    db::explored_endpoints::insert(fallback_ip, &fallback.into(), false, &mut txn).await?;
    txn.commit().await?;

    let id_list = env
        .api()
        .find_explored_managed_host_ids(tonic::Request::new(
            ::rpc::site_explorer::ExploredManagedHostSearchFilter {
                include_managed_hosts: true,
            },
        ))
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(id_list.host_ids, vec![host_ip.to_string()]);

    let request = ::rpc::site_explorer::ExploredManagedHostsByIdsRequest {
        host_ids: id_list.host_ids.clone(),
    };

    let host_list = env
        .api()
        .find_explored_managed_hosts_by_ids(tonic::Request::new(request.clone()))
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(id_list.managed_host_list, Some(host_list.clone()));
    assert_eq!(host_list.managed_hosts.len(), 1);
    let host = &host_list.managed_hosts[0];
    assert_eq!(host.host_bmc_ip, host_ip.to_string());
    assert_eq!(host.dpus.len(), 2);
    assert_eq!(host.dpu_bmc_ip, dpu_ip.to_string());
    assert_eq!(host.dpus[0].bmc_ip, dpu_ip.to_string());
    assert_eq!(host.dpus[1].bmc_ip, fallback_ip.to_string());
    assert_eq!(
        host.dpus[0].host_pf_mac_address.as_deref(),
        Some(dpu.host_mac_address.to_string().as_str())
    );

    // A second BMC with the primary's serial makes that association
    // ambiguous. The fallback association is still useful on its own.
    let mut txn = env.db_txn().await;
    db::explored_endpoints::insert("192.0.2.13".parse()?, &dpu_report, false, &mut txn).await?;
    txn.commit().await?;
    let hosts = env
        .api()
        .find_explored_managed_hosts_by_ids(tonic::Request::new(request))
        .await?
        .into_inner()
        .managed_hosts;
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].dpus.len(), 1);
    assert_eq!(hosts[0].dpus[0].bmc_ip, fallback_ip.to_string());
    assert!(hosts[0].dpu_bmc_ip.is_empty());
    assert!(hosts[0].host_pf_mac_address.is_none());

    Ok(())
}

#[sqlx_test]
async fn reported_primary_requires_ready_dpus_or_confirmed_declaration(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    struct Case {
        name: &'static str,
        a_endpoint_count: u8,
        a_part: Option<&'static str>,
        declare_b_primary: bool,
        b_interface_id: &'static str,
        publish_primary: bool,
    }
    const DPU_PART: &str = "900-9D3B6-00CV-AA0";
    const NIC_PART: &str = "900-9D3B4-00EN-EA0";
    let cases = [
        Case {
            name: "only B is visible and its declared primary MAC has an empty interface ID",
            a_endpoint_count: 0,
            a_part: Some(DPU_PART),
            declare_b_primary: true,
            b_interface_id: "",
            publish_primary: false,
        },
        Case {
            name: "only B is visible and its declared primary MAC has a valid interface ID",
            a_endpoint_count: 0,
            a_part: Some(DPU_PART),
            declare_b_primary: true,
            b_interface_id: "NIC.B",
            publish_primary: true,
        },
        Case {
            name: "A is still in NIC mode and must switch to DPU mode",
            a_endpoint_count: 1,
            a_part: Some(DPU_PART),
            declare_b_primary: false,
            b_interface_id: "NIC.B",
            publish_primary: false,
        },
        Case {
            name: "A is already in its target NIC mode",
            a_endpoint_count: 1,
            a_part: Some(NIC_PART),
            declare_b_primary: false,
            b_interface_id: "NIC.B",
            publish_primary: true,
        },
        Case {
            name: "A is reported by serial only and matches two DPU BMCs",
            a_endpoint_count: 2,
            a_part: None,
            declare_b_primary: false,
            b_interface_id: "NIC.B",
            publish_primary: false,
        },
    ];
    let env = TestHarness::builder(pool).build().await;
    let underlay = env
        .network_controller()
        .create_underlay_segment(&env.test_domain().await)
        .await;
    let mut fixtures = Vec::new();

    for (index, case) in cases.into_iter().enumerate() {
        let a = DpuConfig {
            nic_mode: Some(BlueFieldOperatingMode::Nic),
            ..DpuConfig::default()
        };
        let b = DpuConfig::default();
        let host = ManagedHostConfig::default().with_dpus(vec![a.clone(), b.clone()]);
        let host_mac = host.bmc_mac_address;
        let host_ip: IpAddr = env
            .api()
            .discover_dhcp(
                rpc::forge::DhcpDiscovery::builder(host_mac, underlay.relay_address)
                    .tonic_request(),
            )
            .await?
            .into_inner()
            .address
            .parse()?;
        let mut host_report: EndpointExplorationReport = host.into();
        host_report.chassis.clear();
        let system = &mut host_report.systems[0];
        system
            .pcie_devices
            .iter_mut()
            .find(|device| device.serial_number.as_deref() == Some(a.serial.as_str()))
            .expect("host inventory contains A")
            .part_number = case.a_part.map(str::to_owned);
        system
            .ethernet_interfaces
            .iter_mut()
            .find(|interface| interface.mac_address == Some(b.host_mac_address))
            .expect("host inventory contains B's PF")
            .id = Some(case.b_interface_id.to_string());

        let b_ip: IpAddr = format!("192.0.2.{}", 10 + index * 3).parse()?;
        let mut txn = env.db_txn().await;
        if case.declare_b_primary {
            db::expected_machine::create(
                &mut txn,
                ExpectedMachine {
                    id: None,
                    bmc_mac_address: host_mac,
                    data: ExpectedMachineData {
                        interfaces: vec![ExpectedInterface {
                            mac_address: Some(b.host_mac_address),
                            primary: Some(true),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                },
            )
            .await?;
        }
        db::explored_endpoints::insert(host_ip, &host_report, false, &mut txn).await?;
        db::explored_endpoints::insert(b_ip, &b.clone().into(), false, &mut txn).await?;
        for copy in 0..case.a_endpoint_count {
            let a_ip = format!("192.0.2.{}", 11 + index * 3 + usize::from(copy)).parse()?;
            db::explored_endpoints::insert(a_ip, &a.clone().into(), false, &mut txn).await?;
        }
        txn.commit().await?;
        fixtures.push((
            case,
            host_ip.to_string(),
            b_ip.to_string(),
            b.host_mac_address.to_string(),
        ));
    }

    let full_report = env
        .api()
        .get_site_exploration_report(tonic::Request::new(
            rpc::forge::GetSiteExplorationRequest {},
        ))
        .await?
        .into_inner();
    for (case, host_ip, b_ip, b_mac) in fixtures {
        let page = env
            .api()
            .find_explored_managed_hosts_by_ids(tonic::Request::new(
                rpc::site_explorer::ExploredManagedHostsByIdsRequest {
                    host_ids: vec![host_ip.clone()],
                },
            ))
            .await?
            .into_inner();
        let [host] = page.managed_hosts.as_slice() else {
            panic!("{}: expected one report row", case.name);
        };
        let from_full_report = full_report
            .managed_hosts
            .iter()
            .find(|host| host.host_bmc_ip == host_ip);
        assert_eq!(from_full_report, Some(host), "{}", case.name);
        assert_eq!(host.dpus.len(), 1, "{}", case.name);
        assert_eq!(host.dpus[0].bmc_ip, b_ip, "{}", case.name);
        if case.publish_primary {
            assert_eq!(host.dpu_bmc_ip, b_ip, "{}", case.name);
            assert_eq!(
                host.host_pf_mac_address.as_deref(),
                Some(b_mac.as_str()),
                "{}",
                case.name
            );
        } else {
            assert!(host.dpu_bmc_ip.is_empty(), "{}", case.name);
            assert!(host.host_pf_mac_address.is_none(), "{}", case.name);
        }
    }
    Ok(())
}

// The empty-list and over-max guards for `find_explored_managed_hosts_by_ids` are
// shared API-layer code, proven once across representative RPCs in
// `tests::find_by_ids_guards`.
