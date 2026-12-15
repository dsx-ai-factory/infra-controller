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
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use carbide_uuid::rack::RackId;
use mac_address::MacAddress;
use model::expected_entity::ExpectedEntity;
use model::expected_machine::ExpectedMachine;
use model::expected_power_shelf::ExpectedPowerShelf;
use model::expected_switch::ExpectedSwitch;
use model::machine::MachineInterfaceSnapshot;
use model::network_segment::NetworkSegmentType;
use model::site_explorer::ExploredEndpoint;
use sqlx::PgPool;

use crate::errors::SiteExplorerResult;
use crate::expected_inventory::ExpectedInventory;
use crate::{
    should_scan_host_inband_interface_for_redfish, should_scan_underlay_interface_for_redfish,
};

/// Measurements collected while loading and building the endpoint index.
pub(crate) struct LoadMetrics {
    pub(crate) load_duration: Duration,
    pub(crate) interface_load_duration: Duration,
    pub(crate) build_index_duration: Duration,
    pub(crate) explored_endpoint_count: usize,
    pub(crate) scannable_interface_count: usize,
    pub(crate) missing_expected_machine_count: usize,
}

/// An index of explored reports and expected devices, matched by BMC MAC and
/// addresses in the scannable interface snapshot, including addresses without reports.
pub struct ExploredEndpointIndex {
    explored_underlay_interfaces: HashMap<MacAddress, MachineInterfaceSnapshot>,
    explored_endpoints: HashMap<IpAddr, ExploredEndpoint>,
    expected: HashMap<MacAddress, ExpectedEntity>,
    expected_bmc_macs: HashSet<MacAddress>,

    // 2-level index: Look up the IpAddr to get the MacAddress, then look that up to get the actual data.
    underlay_interfaces_addr_index: HashMap<IpAddr, MacAddress>,
    explored_machines_addr_index: HashMap<IpAddr, MacAddress>,
    explored_power_shelves_addr_index: HashMap<IpAddr, MacAddress>,
    explored_switches_addr_index: HashMap<IpAddr, MacAddress>,
}

impl ExploredEndpointIndex {
    /// Loads explored endpoints and scannable interfaces after reservation preallocation.
    pub(crate) async fn load(
        database_connection: &PgPool,
        expected: ExpectedInventory,
    ) -> SiteExplorerResult<(Self, LoadMetrics)> {
        let load_start = Instant::now();

        let underlay_segments = db::network_segment::list_segment_ids(
            database_connection,
            Some(NetworkSegmentType::Underlay),
        )
        .await?;
        // A BMC that shares the host network is preallocated on a HostInband segment so scan
        // those too, but only for BMC interfaces. The host in-band NIC also DHCPs onto a
        // HostInband segment with no machine_id and must never be treated as a Redfish endpoint.
        let host_inband_segments = db::network_segment::list_segment_ids(
            database_connection,
            Some(NetworkSegmentType::HostInband),
        )
        .await?;
        let explored_endpoints = db::explored_endpoints::find_all(database_connection).await?;
        let load_duration = load_start.elapsed();
        let explored_endpoint_count = explored_endpoints.len();

        let expected_count = expected.machines.len();
        let expected_host_bmc_macs = expected
            .machines
            .iter()
            .map(|machine| machine.bmc_mac_address)
            .collect::<HashSet<_>>();
        let expected_bmc_macs = expected
            .machines
            .iter()
            .map(|machine| machine.bmc_mac_address)
            // A DpuBmc interface is the Redfish endpoint of a DPU declared on
            // its host.
            .chain(
                expected
                    .machines
                    .iter()
                    .flat_map(|machine| &machine.data.interfaces)
                    .filter(|interface| {
                        interface.role == model::expected_machine::ExpectedInterfaceRole::DpuBmc
                    })
                    .filter_map(|interface| interface.mac_address),
            )
            .chain(
                expected
                    .switches
                    .iter()
                    .map(|switch| switch.bmc_mac_address),
            )
            .chain(
                expected
                    .power_shelves
                    .iter()
                    .map(|power_shelf| power_shelf.bmc_mac_address),
            )
            .collect::<HashSet<_>>();
        let expected_non_redfish_interface_macs = expected
            .machines
            .iter()
            .flat_map(|machine| &machine.data.interfaces)
            .filter(|interface| {
                // Both declarations identify the OS/admin MAC, including when
                // only loopback intent is supplied. Redfish uses DpuBmc.
                matches!(
                    interface.role,
                    model::expected_machine::ExpectedInterfaceRole::DpuOs
                        | model::expected_machine::ExpectedInterfaceRole::DpuLoopback
                )
            })
            .filter_map(|interface| interface.mac_address)
            .chain(
                expected
                    .switches
                    .iter()
                    .flat_map(|switch| switch.nvos_mac_addresses()),
            )
            // An explicit BMC identity wins if legacy data assigns the same
            // MAC address to both a BMC and an OS interface.
            .filter(|mac_address| !expected_bmc_macs.contains(mac_address))
            .collect::<HashSet<_>>();

        // Tenant and Admin segments are never Redfish discovery networks. The
        // Underlay may contain DPU OS and switch NVOS data interfaces, so keep
        // their explicit MACs out of the scan unless a MAC is also an expected
        // BMC identity. Host remains the compatibility default for legacy
        // ExpectedMachine entries, and DPU BMC interfaces remain eligible.
        //
        // Load interfaces after allocation reconciliation so this iteration
        // also sees newly-created fixed reservations.
        let interface_load_start = Instant::now();
        let interfaces = db::machine_interface::find_all(database_connection).await?;
        let interface_load_duration = interface_load_start.elapsed();

        let build_index_start = Instant::now();
        let scannable_interfaces: Vec<MachineInterfaceSnapshot> = interfaces
            .into_iter()
            .filter(|iface| {
                let underlay = underlay_segments.contains(&iface.segment_id)
                    && should_scan_underlay_interface_for_redfish(
                        iface,
                        &expected_non_redfish_interface_macs,
                    );
                // Host data interfaces also DHCP on HostInband. Only scan BMC
                // rows plus an anonymous row at an ExpectedMachine BMC identity,
                // which covers historical rows that were left typed as Data.
                let host_inband = host_inband_segments.contains(&iface.segment_id)
                    && should_scan_host_inband_interface_for_redfish(
                        iface,
                        &expected_host_bmc_macs,
                    );
                underlay || host_inband
            })
            .collect();
        let scannable_interface_count = scannable_interfaces.len();

        // Start an index of all scannable interfaces, expected machines, expected power shelves, and expected switches.
        let index = ExploredEndpointIndex::builder(explored_endpoints, scannable_interfaces)
            .with_expected_machines(expected.machines)
            .with_expected_switches(expected.switches)
            .with_expected_power_shelves(expected.power_shelves)
            .build_with_expected_bmc_macs(expected_bmc_macs);
        let build_index_duration = build_index_start.elapsed();

        // Record the difference between the total expected machine count and
        // the number of expected machines we've actually "seen."
        let missing_expected_machine_count =
            expected_count - index.all_matched_expected_machines().len();
        Ok((
            index,
            LoadMetrics {
                load_duration,
                interface_load_duration,
                build_index_duration,
                explored_endpoint_count,
                scannable_interface_count,
                missing_expected_machine_count,
            },
        ))
    }

    fn builder(
        explored_endpoints: Vec<ExploredEndpoint>,
        explored_underlay_interfaces: Vec<MachineInterfaceSnapshot>,
    ) -> ExploredEndpointIndexBuilder {
        ExploredEndpointIndexBuilder::new(explored_endpoints, explored_underlay_interfaces)
    }

    /// Get a HashMap of explored endpoints, indexed by their IP address
    pub fn explored_endpoints(&self) -> &HashMap<IpAddr, ExploredEndpoint> {
        &self.explored_endpoints
    }

    /// Get a HashMap of expected entities, indexed by their MAC address
    pub fn expected(&self) -> &HashMap<MacAddress, ExpectedEntity> {
        &self.expected
    }

    /// All declared BMC MACs, including DPU BMC interfaces declared on expected machines.
    pub(crate) fn expected_bmc_macs(&self) -> &HashSet<MacAddress> {
        &self.expected_bmc_macs
    }

    /// Get the underlay interface from `explored_underlay_interfaces` with the given address.
    pub fn underlay_interface(&self, addr: &IpAddr) -> Option<&MachineInterfaceSnapshot> {
        self.underlay_interfaces_addr_index
            .get(addr)
            .and_then(|mac| self.explored_underlay_interfaces.get(mac))
    }

    /// Get the [`ExpectedEntity`] that was matched with an ExploredEndpoint, if one was given.
    pub fn matched_expected(&self, addr: &IpAddr) -> Option<&ExpectedEntity> {
        self.explored_machines_addr_index
            .get(addr)
            .or_else(|| self.explored_power_shelves_addr_index.get(addr))
            .or_else(|| self.explored_switches_addr_index.get(addr))
            .and_then(|mac| self.expected.get(mac))
    }

    /// Get the [`ExpectedMachine`] that was matched with an ExploredEndpoint, if one was given.
    pub fn matched_expected_machine(&self, addr: &IpAddr) -> Option<&ExpectedMachine> {
        self.explored_machines_addr_index.get(addr).and_then(|mac| {
            if let Some(ExpectedEntity::Machine(v)) = self.expected.get(mac) {
                Some(v)
            } else {
                None
            }
        })
    }

    /// Get the [`ExpectedPowerShelf`] that was matched with an ExploredEndpoint, if one was given.
    pub fn matched_expected_power_shelf(&self, addr: &IpAddr) -> Option<&ExpectedPowerShelf> {
        self.explored_power_shelves_addr_index
            .get(addr)
            .and_then(|mac| {
                if let Some(ExpectedEntity::PowerShelf(v)) = self.expected.get(mac) {
                    Some(v)
                } else {
                    None
                }
            })
    }

    /// Get the [`ExpectedSwitch`] that was matched with an ExploredEndpoint, if one was given.
    pub fn matched_expected_switch(&self, addr: &IpAddr) -> Option<&ExpectedSwitch> {
        self.explored_switches_addr_index.get(addr).and_then(|mac| {
            if let Some(ExpectedEntity::Switch(v)) = self.expected.get(mac) {
                Some(v)
            } else {
                None
            }
        })
    }

    /// Expected power shelf addresses in the scannable interface snapshot,
    /// including addresses without reports.
    pub(crate) fn expected_power_shelf_addresses(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.explored_power_shelves_addr_index.keys().copied()
    }

    /// Expected switch addresses in the scannable interface snapshot,
    /// including addresses without reports.
    pub(crate) fn expected_switch_addresses(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.explored_switches_addr_index.keys().copied()
    }

    /// Get [`MachineInterfaceSnapshot`]s from `explored_underlay_interfaces` that do not have
    /// corresponding [`ExploredEndpoints`] in the index.
    pub fn get_unexplored_endpoints(&self) -> Vec<(IpAddr, &MachineInterfaceSnapshot)> {
        self.underlay_interfaces_addr_index
            .iter()
            .filter_map(|(address, mac)| {
                if self.explored_endpoints.contains_key(address) {
                    None
                } else {
                    let iface = self.explored_underlay_interfaces
                        .get(mac)
                        // These two indexes should always stay in sync.
                        .expect("BUG: index is inconsistent, explored_underlay_interfaces and underlay_interfaces_addr_index do not match");
                    Some((*address, iface))
                }
            })
            .collect()
    }

    /// Count the expected machines of every rack, over all expected machines
    /// that declare a rack.
    pub(crate) fn expected_hosts_per_rack(&self) -> HashMap<&RackId, usize> {
        let mut counts = HashMap::new();
        for expected in self.expected.values() {
            if let ExpectedEntity::Machine(machine) = expected
                && let Some(rack_id) = machine.data.rack_id.as_ref()
            {
                *counts.entry(rack_id).or_default() += 1;
            }
        }
        counts
    }

    /// Return the expected machines that were found in `explored_underlay_interfaces`
    pub fn all_matched_expected_machines(&self) -> HashMap<MacAddress, &ExpectedMachine> {
        self.expected
            .iter()
            .filter_map(|(mac, expected)| {
                if let ExpectedEntity::Machine(expected_machine) = expected
                    && self.explored_underlay_interfaces.contains_key(mac)
                {
                    Some((*mac, expected_machine))
                } else {
                    None
                }
            })
            .collect()
    }
}

/// Builder for ExploredEndpointIndex, allowing us to have the "writable" index be mutually
/// exclusive to the "readable" version of it.
///
/// You can insert data into an ExploredEndpointIndexBuilder, but you can only read from a built
/// ExploredEndpointIndex, which is only available after moving (consuming) the builder via
/// .build(). This is to prevent strange ordering bugs if we try to insert more data after reading
/// values out of it.
struct ExploredEndpointIndexBuilder {
    explored_underlay_interfaces: HashMap<MacAddress, MachineInterfaceSnapshot>,
    explored_endpoints: HashMap<IpAddr, ExploredEndpoint>,
    expected: HashMap<MacAddress, ExpectedEntity>,

    // 2-level index: Look up the IpAddr to get the MacAddress, then look that up to get the actual data.
    underlay_interfaces_addr_index: HashMap<IpAddr, MacAddress>,
    explored_machines_addr_index: HashMap<IpAddr, MacAddress>,
    explored_power_shelves_addr_index: HashMap<IpAddr, MacAddress>,
    explored_switches_addr_index: HashMap<IpAddr, MacAddress>,
}

impl ExploredEndpointIndexBuilder {
    fn new(
        explored_endpoints: Vec<ExploredEndpoint>,
        explored_underlay_interfaces: Vec<MachineInterfaceSnapshot>,
    ) -> Self {
        let explored_underlay_interfaces: HashMap<MacAddress, MachineInterfaceSnapshot> =
            explored_underlay_interfaces
                .into_iter()
                .map(|i| (i.mac_address, i))
                .collect();
        let underlay_interfaces_addr_index: HashMap<IpAddr, MacAddress> =
            explored_underlay_interfaces
                .values()
                .flat_map(|iface| {
                    iface
                        .addresses
                        .iter()
                        .map(move |addr| (*addr, iface.mac_address))
                })
                .collect();
        let explored_endpoints = explored_endpoints
            .into_iter()
            .map(|e| (e.address, e))
            .collect();
        Self {
            explored_underlay_interfaces,
            underlay_interfaces_addr_index,
            explored_endpoints,
            expected: Default::default(),
            explored_machines_addr_index: Default::default(),
            explored_power_shelves_addr_index: Default::default(),
            explored_switches_addr_index: Default::default(),
        }
    }

    fn with_expected_power_shelves(mut self, shelves: Vec<ExpectedPowerShelf>) -> Self {
        for shelf in shelves {
            tracing::info!(
                bmc_mac_address = %shelf.bmc_mac_address,
                power_shelf_name = %shelf.metadata.name,
                "loaded expected power shelf from database"
            );
            if let Some(iface) = self
                .explored_underlay_interfaces
                .get(&shelf.bmc_mac_address)
            {
                tracing::info!(
                    interface_mac_address = %iface.mac_address,
                    expected_power_shelf_mac_address = %shelf.bmc_mac_address,
                    "matched interface to expected power shelf"
                );
                for addr in &iface.addresses {
                    self.explored_power_shelves_addr_index
                        .insert(*addr, shelf.bmc_mac_address);
                }
            }
            self.expected
                .insert(shelf.bmc_mac_address, ExpectedEntity::PowerShelf(shelf));
        }
        self
    }

    fn with_expected_switches(mut self, switches: Vec<ExpectedSwitch>) -> Self {
        // Create a mapping of expected switches by IP address and MAC address
        for switch in switches {
            tracing::info!(
                bmc_mac_address = %switch.bmc_mac_address,
                switch_name = %switch.metadata.name,
                "loaded expected switch from database"
            );
            if let Some(iface) = self
                .explored_underlay_interfaces
                .get(&switch.bmc_mac_address)
            {
                tracing::info!(
                    interface_mac_address = %iface.mac_address,
                    expected_switch_mac_address = %switch.bmc_mac_address,
                    "matched interface to expected switch"
                );
                for addr in &iface.addresses {
                    self.explored_switches_addr_index
                        .insert(*addr, switch.bmc_mac_address);
                }
            }
            self.expected
                .insert(switch.bmc_mac_address, ExpectedEntity::Switch(switch));
        }
        self
    }

    fn with_expected_machines(mut self, machines: Vec<ExpectedMachine>) -> Self {
        for machine in machines {
            if let Some(iface) = self
                .explored_underlay_interfaces
                .get(&machine.bmc_mac_address)
            {
                for addr in &iface.addresses {
                    self.explored_machines_addr_index
                        .insert(*addr, machine.bmc_mac_address);
                }
            }
            self.expected
                .insert(machine.bmc_mac_address, ExpectedEntity::Machine(machine));
        }
        self
    }

    #[cfg(test)]
    fn build(self) -> ExploredEndpointIndex {
        let expected_bmc_macs = self
            .expected
            .keys()
            .copied()
            .chain(
                self.expected
                    .values()
                    .filter_map(|expected| {
                        if let ExpectedEntity::Machine(machine) = expected {
                            Some(machine)
                        } else {
                            None
                        }
                    })
                    .flat_map(|machine| &machine.data.interfaces)
                    .filter(|interface| {
                        interface.role == model::expected_machine::ExpectedInterfaceRole::DpuBmc
                    })
                    .filter_map(|interface| interface.mac_address),
            )
            .collect();
        self.build_with_expected_bmc_macs(expected_bmc_macs)
    }

    fn build_with_expected_bmc_macs(
        self,
        expected_bmc_macs: HashSet<MacAddress>,
    ) -> ExploredEndpointIndex {
        ExploredEndpointIndex {
            explored_underlay_interfaces: self.explored_underlay_interfaces,
            explored_endpoints: self.explored_endpoints,
            expected: self.expected,
            expected_bmc_macs,
            underlay_interfaces_addr_index: self.underlay_interfaces_addr_index,
            explored_machines_addr_index: self.explored_machines_addr_index,
            explored_power_shelves_addr_index: self.explored_power_shelves_addr_index,
            explored_switches_addr_index: self.explored_switches_addr_index,
        }
    }
}

#[cfg(test)]
mod tests {
    use model::expected_machine::{ExpectedInterface, ExpectedInterfaceRole, ExpectedMachineData};

    use super::*;

    #[test]
    fn expected_bmc_macs_includes_declared_endpoints_without_interfaces() {
        let [host, dpu_bmc, dpu_os, dpu_loopback, switch, power_shelf] =
            [1, 2, 3, 4, 5, 6].map(|suffix| MacAddress::new([0x02, 0, 0, 0, 0, suffix]));
        let interfaces = [
            (Some(dpu_bmc), ExpectedInterfaceRole::DpuBmc),
            (Some(dpu_os), ExpectedInterfaceRole::DpuOs),
            (Some(dpu_loopback), ExpectedInterfaceRole::DpuLoopback),
            (Some(host), ExpectedInterfaceRole::DpuOs),
            (None, ExpectedInterfaceRole::DpuBmc),
        ]
        .into_iter()
        .map(|(mac_address, role)| ExpectedInterface {
            mac_address,
            role,
            ..Default::default()
        })
        .collect();
        let index = ExploredEndpointIndex::builder(Vec::new(), Vec::new())
            .with_expected_machines(vec![ExpectedMachine {
                id: None,
                bmc_mac_address: host,
                data: ExpectedMachineData {
                    interfaces,
                    ..Default::default()
                },
            }])
            .with_expected_switches(vec![ExpectedSwitch {
                bmc_mac_address: switch,
                ..Default::default()
            }])
            .with_expected_power_shelves(vec![ExpectedPowerShelf {
                bmc_mac_address: power_shelf,
                ..Default::default()
            }])
            .build();

        assert_eq!(
            index.expected_bmc_macs(),
            &HashSet::from([host, dpu_bmc, switch, power_shelf]),
        );
    }

    /// An expected machine counts toward its rack whether or not an interface
    /// was found for it, a machine without a rack is not counted, and the
    /// other expected entities are not counted.
    #[test]
    fn expected_hosts_per_rack_counts_expected_machines_with_a_rack() {
        let rack_a = RackId::new("rack-a");
        let machine = |mac: &str, rack_id: Option<&RackId>| ExpectedMachine {
            id: None,
            bmc_mac_address: mac.parse().unwrap(),
            data: ExpectedMachineData {
                rack_id: rack_id.cloned(),
                ..Default::default()
            },
        };
        let index = ExploredEndpointIndex::builder(Vec::new(), Vec::new())
            .with_expected_machines(vec![
                machine("02:00:00:00:00:01", Some(&rack_a)),
                machine("02:00:00:00:00:02", Some(&rack_a)),
                machine("02:00:00:00:00:03", None),
            ])
            .with_expected_switches(vec![ExpectedSwitch {
                bmc_mac_address: "02:00:00:00:00:04".parse().unwrap(),
                ..Default::default()
            }])
            .build();

        assert_eq!(
            index.expected_hosts_per_rack(),
            HashMap::from([(&rack_a, 2)])
        );
    }

    /// Each expected type retains its interface's aliases before reports exist;
    /// unrelated interfaces and declarations without an interface add no addresses.
    #[test]
    fn expected_device_addresses_include_unexplored_aliases() {
        let [switch_mac, shelf_mac, unrelated_mac, unallocated_mac] =
            [1, 2, 3, 4].map(|suffix| MacAddress::new([0x02, 0, 0, 0, 0, suffix]));
        let [switch_v4, switch_v6, shelf_v4, shelf_v6, unrelated_ip] = [
            "192.0.2.1",
            "2001:db8::1",
            "192.0.2.2",
            "2001:db8::2",
            "192.0.2.3",
        ]
        .map(|address| address.parse::<IpAddr>().unwrap());
        let interfaces = [
            (switch_mac, vec![switch_v4, switch_v6]),
            (shelf_mac, vec![shelf_v4, shelf_v6]),
            (unrelated_mac, vec![unrelated_ip]),
        ]
        .into_iter()
        .map(|(mac, addresses)| MachineInterfaceSnapshot {
            addresses,
            ..MachineInterfaceSnapshot::mock_with_mac(mac)
        })
        .collect();
        let index = ExploredEndpointIndex::builder(Vec::new(), interfaces)
            .with_expected_switches(vec![
                ExpectedSwitch {
                    bmc_mac_address: switch_mac,
                    ..Default::default()
                },
                ExpectedSwitch {
                    bmc_mac_address: unallocated_mac,
                    ..Default::default()
                },
            ])
            .with_expected_power_shelves(vec![ExpectedPowerShelf {
                bmc_mac_address: shelf_mac,
                ..Default::default()
            }])
            .build();

        assert_eq!(
            index.expected_switch_addresses().collect::<HashSet<_>>(),
            HashSet::from([switch_v4, switch_v6]),
        );
        assert_eq!(
            index
                .expected_power_shelf_addresses()
                .collect::<HashSet<_>>(),
            HashSet::from([shelf_v4, shelf_v6]),
        );
    }
}
