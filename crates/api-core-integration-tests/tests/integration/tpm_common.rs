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

use carbide_test_harness::{TestHarness, TestNetworkSegment, TestSiteExplorer, rpc};
use model::test_support::ManagedHostConfig;
use rpc::machine_discovery::AttestKeyInfo;
use rpc::{DiscoveryData, DiscoveryInfo, MachineDiscoveryInfo};

pub(super) struct DiscoveryNetwork<'a> {
    env: &'a TestHarness,
    admin: TestNetworkSegment,
    underlay: TestNetworkSegment,
    explorer: TestSiteExplorer,
}

impl<'a> DiscoveryNetwork<'a> {
    pub(super) async fn new(env: &'a TestHarness) -> Self {
        let networks = env.network_controller();
        let domain = env.test_domain().await;
        let admin = networks.create_admin_segment(&domain).await;
        let underlay = networks.create_underlay_segment(&domain).await;
        env.api().seed_sitewide_bmc_credentials().await;
        Self {
            env,
            admin,
            underlay,
            explorer: env.default_test_site_explorer(),
        }
    }

    pub(super) async fn host_request(
        &self,
        config: ManagedHostConfig,
        key_info: Option<AttestKeyInfo>,
    ) -> MachineDiscoveryInfo {
        let (mh, _) = self
            .env
            .managed_host_builder(&self.explorer, self.underlay)
            .with_config(config)
            .with_dpu_primary_interfaces(self.admin)
            .build()
            .await;
        let dhcp = mh.host.dhcp_discover_primary_iface(self.admin).await;
        let mut info = DiscoveryInfo::try_from(mh.host.hardware_info())
            .expect("hardware info should convert to discovery info");
        info.attest_key_info = key_info;
        MachineDiscoveryInfo {
            machine_interface_id: Some(
                dhcp.machine_interface_id
                    .expect("host DHCP should return a machine interface ID"),
            ),
            discovery_data: Some(DiscoveryData::Info(info)),
            create_machine: true,
            ..Default::default()
        }
    }
}
