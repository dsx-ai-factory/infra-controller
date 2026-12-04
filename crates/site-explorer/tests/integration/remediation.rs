/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::sync::Arc;

use bmc_platform::ResetType;
use bmc_vendor::BMCVendor;
use carbide_site_explorer::config::SiteExplorerConfig;
use carbide_test_harness::prelude::*;
use db::TransactionVending as _;
use model::expected_machine::{ExpectedMachine, ExpectedMachineData, HostDpuPolicy};
use model::site_explorer::{
    ComputerSystem, ComputerSystemAttributes, EndpointExplorationReport, EndpointType, PowerState,
    PreingestionState,
};

use crate::env::Env;
use crate::machine_fixtures::discover_bmc;

#[sqlx_test]
async fn disabled_remediation_refreshes_hosts_without_power_or_setup(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    struct Case {
        name: &'static str,
        mac: &'static str,
        vendor: BMCVendor,
        power_state: PowerState,
        infinite_boot: Option<bool>,
        expected_action: ResetType,
        expected_setup: bool,
    }
    let cases = [
        Case {
            name: "powered-off host",
            mac: "02:00:00:00:90:01",
            vendor: BMCVendor::Dell,
            power_state: PowerState::Off,
            infinite_boot: None,
            expected_action: ResetType::On,
            expected_setup: false,
        },
        Case {
            name: "Lenovo without infinite boot",
            mac: "02:00:00:00:90:02",
            vendor: BMCVendor::Lenovo,
            power_state: PowerState::On,
            infinite_boot: Some(false),
            expected_action: ResetType::ForceRestart,
            expected_setup: true,
        },
    ];
    let mut endpoints = Vec::new();
    for case in &cases {
        let bmc_mac_address = case.mac.parse()?;
        let mut txn = env.pool.txn_begin().await?;
        db::expected_machine::create(
            &mut txn,
            ExpectedMachine {
                id: None,
                bmc_mac_address,
                data: ExpectedMachineData {
                    serial_number: case.name.into(),
                    dpu_policy: HostDpuPolicy::Ignore,
                    ..Default::default()
                },
            },
        )
        .await?;
        txn.commit().await?;
        let address = discover_bmc(
            env.api(),
            env.underlay_segment,
            bmc_mac_address,
            "SomeVendor",
        )
        .await;
        let mut report = EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            vendor: Some(case.vendor),
            systems: vec![ComputerSystem {
                id: case.name.into(),
                serial_number: Some(case.name.into()),
                power_state: case.power_state,
                attributes: ComputerSystemAttributes {
                    is_infinite_boot_enabled: case.infinite_boot,
                    ..Default::default()
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut txn = env.pool.txn_begin().await?;
        db::explored_endpoints::insert(address, &report, false, &mut txn).await?;
        db::explored_endpoints::set_preingestion_complete(address, &mut txn).await?;
        txn.commit().await?;
        // A fresh marker proves disabling remediation still persists successful probes.
        report.systems[0].model = Some(case.name.into());
        endpoints.push((address, report));
    }

    for disabled in [true, false] {
        // TOML controls take effect at construction, so enabling remediation
        // requires a new explorer over the same persisted endpoint state.
        let explorer = env.test_site_explorer(SiteExplorerConfig {
            disable_remediation: disabled,
            explorations_per_run: 2,
            concurrent_explorations: 1,
            create_machines: Arc::new(false.into()),
            ..Default::default()
        });
        explorer.insert_endpoints(endpoints.clone());
        let before = db::explored_endpoints::find_all(&env.pool).await?;
        assert!(explorer.run_single_iteration().await?.is_empty());
        let persisted = db::explored_endpoints::find_all(&env.pool).await?;
        for (case, (address, _)) in cases.iter().zip(&endpoints) {
            let endpoint = persisted.iter().find(|ep| ep.address == *address).unwrap();
            let previous = before.iter().find(|ep| ep.address == *address).unwrap();
            assert_eq!(endpoint.report.model.as_deref(), Some(case.name));
            assert_eq!(endpoint.report.last_exploration_error, None);
            assert_eq!(endpoint.preingestion_state, PreingestionState::Complete);
            assert_eq!(
                endpoint.report_version.version_nr(),
                previous.report_version.version_nr() + 1,
                "{}: the report must refresh with remediation disabled={disabled}",
                case.name,
            );
            let target = (*address, 443).into();
            let power_calls = explorer
                .endpoint_explorer()
                .redfish_power_control_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(address, _)| *address == target)
                .copied()
                .collect::<Vec<_>>();
            assert_eq!(
                power_calls,
                if disabled {
                    vec![]
                } else {
                    vec![(target, case.expected_action)]
                },
                "{}: power requests with remediation disabled={disabled}",
                case.name,
            );
            assert_eq!(
                explorer
                    .endpoint_explorer()
                    .machine_setup_calls
                    .lock()
                    .unwrap()
                    .contains(&target),
                !disabled && case.expected_setup,
                "{}: machine setup with remediation disabled={disabled}",
                case.name,
            );
        }
        assert!(
            db::explored_managed_host::find_all(&env.pool)
                .await?
                .is_empty()
        );
    }

    Ok(())
}
