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

//! Converts the structured configuration sections that `SiteConfig` reports.

use std::collections::HashMap;

use carbide_ib_fabric::config::{IBFabricConfig, IbFabricDefinition, UfmAuthMode};
use itertools::Itertools;
use model::ConfigValidationError;
use model::network_segment::NetworkDefinition;
use model::resource_pool::define::{ResourcePoolConfig, ResourcePoolType};
use model::vpc::VpcDefinition;
use rpc::errors::RpcDataConversionError;
use rpc::forge;

use super::file::{
    AdminFnnConfig, CarbideConfig, FnnConfig, InitialObjectsConfig, NetworkSecurityGroupConfig,
};
use super::resource_pool::ResourcePoolBackendConfig;

/// The pools, networks and VPCs this instance loaded from the main
/// configuration file and the initial objects file.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DeclaredObjects {
    pub(crate) pools: HashMap<String, ResourcePoolConfig>,
    pub(crate) networks: HashMap<String, NetworkDefinition>,
    pub(crate) vpcs: HashMap<String, VpcDefinition>,
}

impl DeclaredObjects {
    /// Merges each kind of object from both files.
    ///
    /// An entry in the initial objects file takes precedence over one of the
    /// same name in the main file. Startup refuses a pair of pools that
    /// differ. It compares a pair of networks or VPCs only on an instance that
    /// seeds the database, so a listen-only instance reports the entry of the
    /// initial objects file when such a pair differs.
    pub(crate) fn resolve(
        config: &CarbideConfig,
        initial_objects: Option<&InitialObjectsConfig>,
    ) -> Self {
        // A later entry replaces an earlier one of the same name, so the
        // initial objects file goes last.
        fn merge<T: Clone>(
            main: Option<&HashMap<String, T>>,
            initial: Option<&HashMap<String, T>>,
        ) -> HashMap<String, T> {
            main.into_iter()
                .chain(initial)
                .flatten()
                .map(|(name, definition)| (name.clone(), definition.clone()))
                .collect()
        }

        Self {
            pools: merge(
                config.pools.as_ref(),
                initial_objects.and_then(|objects| objects.pools.as_ref()),
            ),
            networks: merge(
                config.networks.as_ref(),
                initial_objects.and_then(|objects| objects.networks.as_ref()),
            ),
            vpcs: merge(
                config.vpcs.as_ref(),
                initial_objects.and_then(|objects| objects.vpcs.as_ref()),
            ),
        }
    }
}

/// Yields entries keyed by name in name order, so a reported list does not
/// change between calls.
pub(super) fn sorted_by_name<T>(entries: HashMap<String, T>) -> impl Iterator<Item = (String, T)> {
    entries
        .into_iter()
        .sorted_unstable_by(|(left, _), (right, _)| left.cmp(right))
}

// A `From` impl needs the source or the target type to live in this crate. The
// InfiniBand types and a name paired with a backend do not, so these
// conversions are functions.
pub(super) fn ib_config_to_rpc(config: IBFabricConfig) -> forge::SiteConfigIbConfig {
    forge::SiteConfigIbConfig {
        max_partition_per_tenant: config.max_partition_per_tenant,
        enabled: config.enabled,
        allow_insecure: config.allow_insecure,
        mtu: config.mtu.0,
        rate_limit: config.rate_limit.0,
        service_level: config.service_level.0,
        fabric_monitor_run_interval: Some(config.fabric_monitor_run_interval.into()),
    }
}

pub(super) fn ib_fabric_to_rpc(
    name: String,
    fabric: IbFabricDefinition,
) -> Result<forge::SiteConfigIbFabric, ConfigValidationError> {
    let pkeys = forge::SiteConfigRange::from_declared(fabric.pkeys, ResourcePoolType::Integer)
        .map_err(|error| {
            ConfigValidationError::invalid_value(format!(
                "ib_fabrics.{name}.pkeys cannot be reported: {error}"
            ))
        })?;
    Ok(forge::SiteConfigIbFabric {
        name,
        endpoints: fabric.endpoints,
        pkeys,
        backend: fabric.backend,
        remote_pool: fabric.remote_pool,
        auth: fabric.auth.map(|mode| ufm_auth_mode_to_rpc(mode) as i32),
    })
}

fn ufm_auth_mode_to_rpc(mode: UfmAuthMode) -> forge::UfmAuthMode {
    match mode {
        UfmAuthMode::ClientCertificate => forge::UfmAuthMode::ClientCertificate,
        UfmAuthMode::Token => forge::UfmAuthMode::Token,
    }
}

pub(super) fn resource_pool_backend_to_rpc(
    name: String,
    backend: ResourcePoolBackendConfig,
) -> forge::SiteConfigResourcePoolBackend {
    match backend {
        ResourcePoolBackendConfig::Integrated => forge::SiteConfigResourcePoolBackend {
            name,
            r#type: forge::ResourcePoolBackendKind::Integrated as i32,
            endpoint: None,
            tls: None,
        },
        ResourcePoolBackendConfig::Grpc { endpoint, tls } => forge::SiteConfigResourcePoolBackend {
            name,
            r#type: forge::ResourcePoolBackendKind::Grpc as i32,
            endpoint: Some(endpoint.to_string()),
            tls: tls.map(|tls| {
                let path = |path: std::path::PathBuf| path.display().to_string();
                forge::SiteConfigResourcePoolTls {
                    ca_cert_file: tls.ca_cert_file.map(path),
                    client_cert_file: tls.client_cert_file.map(path),
                    client_key_file: tls.client_key_file.map(path),
                }
            }),
        },
    }
}

impl From<FnnConfig> for forge::SiteConfigFnn {
    fn from(fnn: FnnConfig) -> Self {
        Self {
            admin_vpc: fnn.admin_vpc.map(Into::into),
            common_internal_route_target: fnn.common_internal_route_target.map(Into::into),
            additional_route_target_imports: fnn
                .additional_route_target_imports
                .into_iter()
                .map(Into::into)
                .collect(),
            routing_profiles: sorted_by_name(fnn.routing_profiles)
                .map(|(name, profile)| forge::NamedRoutingProfile {
                    name,
                    config: Some((&profile).into()),
                })
                .collect(),
            use_vpc_vrf_loopback: fnn.use_vpc_vrf_loopback,
        }
    }
}

impl From<AdminFnnConfig> for forge::SiteConfigFnnAdminVpc {
    fn from(admin_vpc: AdminFnnConfig) -> Self {
        Self {
            enabled: admin_vpc.enabled,
            l3_only: admin_vpc.l3_only,
            vpc_vni: admin_vpc.vpc_vni,
            routing_profile: Some((&admin_vpc.routing_profile).into()),
        }
    }
}

impl TryFrom<NetworkSecurityGroupConfig> for forge::SiteConfigNetworkSecurityGroup {
    type Error = ConfigValidationError;

    fn try_from(config: NetworkSecurityGroupConfig) -> Result<Self, Self::Error> {
        Ok(Self {
            max_network_security_group_size: config.max_network_security_group_size,
            stateful_acls_enabled: config.stateful_acls_enabled,
            policy_overrides: config
                .policy_overrides
                .into_iter()
                .enumerate()
                .map(|(index, rule)| {
                    rule.try_into().map_err(|error: RpcDataConversionError| {
                        ConfigValidationError::invalid_value(format!(
                            "network_security_group.policy_overrides[{index}] cannot be reported: {error}"
                        ))
                    })
                })
                .try_collect()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;
    use model::network_security_group::{
        NetworkSecurityGroupRule, NetworkSecurityGroupRuleAction,
        NetworkSecurityGroupRuleDirection, NetworkSecurityGroupRuleNet,
        NetworkSecurityGroupRuleProtocol,
    };
    use model::network_segment::{AllocationStrategy, NetworkDefinitionSegmentType};
    use model::resource_pool::define::{Range, ResourcePoolDef};
    use model::vpc::{RouteTargetConfig, VpcRoutingProfileOverrides};
    use rpc::forge::network_security_group_rule_attributes::{DestinationNet, SourceNet};

    use super::*;
    use crate::cfg::file::FnnRoutingProfileConfig;
    use crate::cfg::resource_pool::ResourcePoolTlsConfig;

    fn integer_pool(start: &str, end: &str) -> ResourcePoolConfig {
        ResourcePoolDef {
            ranges: vec![Range {
                start: start.to_string(),
                end: end.to_string(),
                auto_assign: true,
            }],
            prefix: None,
            pool_type: ResourcePoolType::Integer,
            delegate_prefix_len: None,
        }
        .into()
    }

    fn network(prefix: &str) -> NetworkDefinition {
        NetworkDefinition {
            segment_type: NetworkDefinitionSegmentType::Admin,
            prefix: prefix.parse().unwrap(),
            prefix_v6: None,
            gateway: None,
            dhcpv6_link_address: None,
            mtu: 9000,
            reserve_first: 5,
            allocation_strategy: AllocationStrategy::Dynamic,
            infer_slaac_eui64_addresses: false,
            vpc_name: None,
        }
    }

    fn vpc(vni: i32) -> VpcDefinition {
        VpcDefinition {
            organization_id: None,
            network_virtualization_type:
                carbide_network::virtualization::VpcVirtualizationType::Fnn,
            routing_profile_type: None,
            routing_profile_overrides: None,
            vni: Some(vni),
        }
    }

    /// A config without any of the reported sections, so each test states what
    /// it declares.
    fn config_without_sections() -> CarbideConfig {
        let mut config = crate::test_support::default_config::get();
        config.ib_config = None;
        config.ib_fabrics = HashMap::new();
        config.pools = None;
        config.resource_pool_backends = HashMap::new();
        config.networks = None;
        config.vpcs = None;
        config.fnn = None;
        config.network_security_group = NetworkSecurityGroupConfig::default();
        config
    }

    /// The initial objects file is the preferred source, so its entry is the
    /// declared one when both files name it. An entry only the main file
    /// declares is still part of the declaration.
    #[test]
    fn declared_objects_prefer_the_initial_objects_file() {
        let mut config = config_without_sections();
        config.pools = Some(HashMap::from([
            ("vni".to_string(), integer_pool("1", "10")),
            ("vlan".to_string(), integer_pool("100", "200")),
        ]));
        config.networks = Some(HashMap::from([(
            "admin".to_string(),
            network("10.0.0.0/24"),
        )]));
        config.vpcs = None;
        let initial_objects = InitialObjectsConfig {
            pools: Some(HashMap::from([(
                "vni".to_string(),
                integer_pool("1", "50"),
            )])),
            networks: None,
            vpcs: Some(HashMap::from([("admin".to_string(), vpc(4000))])),
        };

        assert_eq!(
            DeclaredObjects::resolve(&config, Some(&initial_objects)),
            DeclaredObjects {
                pools: HashMap::from([
                    ("vni".to_string(), integer_pool("1", "50")),
                    ("vlan".to_string(), integer_pool("100", "200")),
                ]),
                networks: HashMap::from([("admin".to_string(), network("10.0.0.0/24"))]),
                vpcs: HashMap::from([("admin".to_string(), vpc(4000))]),
            }
        );
        assert_eq!(
            DeclaredObjects::resolve(&config, None).pools,
            HashMap::from([
                ("vni".to_string(), integer_pool("1", "10")),
                ("vlan".to_string(), integer_pool("100", "200")),
            ]),
            "without an initial objects file the main file is the declaration"
        );
    }

    /// Each section is reported under its configuration key, entries keyed by
    /// name as a list sorted by name, and a range by its first and last value.
    #[test]
    fn site_config_reports_declared_sections() {
        let mut config = config_without_sections();
        config.ib_config = Some(IBFabricConfig {
            max_partition_per_tenant: 8,
            enabled: true,
            allow_insecure: true,
            mtu: model::ib::IBMtu(2),
            rate_limit: model::ib::IBRateLimit(100),
            service_level: model::ib::IBServiceLevel(3),
            fabric_monitor_run_interval: std::time::Duration::from_secs(90),
        });
        config.ib_fabrics = HashMap::from([(
            "default".to_string(),
            IbFabricDefinition {
                endpoints: vec!["https://192.0.2.10:443".to_string()],
                auth: Some(UfmAuthMode::ClientCertificate),
                pkeys: vec![
                    Range {
                        start: "0x0001".to_string(),
                        end: "0x0100".to_string(),
                        auto_assign: true,
                    },
                    Range {
                        start: "0x0100".to_string(),
                        end: "0x0100".to_string(),
                        auto_assign: true,
                    },
                    Range {
                        start: "0x7000".to_string(),
                        end: "0x7fff".to_string(),
                        auto_assign: false,
                    },
                ],
                backend: Some("local".to_string()),
                remote_pool: Some("ib_fabrics.default.pkey".to_string()),
            },
        )]);
        config.resource_pool_backends = HashMap::from([
            (
                "remote".to_string(),
                ResourcePoolBackendConfig::Grpc {
                    endpoint: "https://allocator.example".parse().unwrap(),
                    tls: Some(ResourcePoolTlsConfig {
                        ca_cert_file: Some("/etc/nico/allocator-ca.pem".into()),
                        client_cert_file: None,
                        client_key_file: None,
                    }),
                },
            ),
            ("local".to_string(), ResourcePoolBackendConfig::Integrated),
        ]);
        config.fnn = Some(FnnConfig {
            admin_vpc: Some(AdminFnnConfig {
                enabled: true,
                l3_only: true,
                vpc_vni: Some(4000),
                routing_profile: FnnRoutingProfileConfig {
                    internal: Some(true),
                    ..Default::default()
                },
            }),
            common_internal_route_target: Some(RouteTargetConfig {
                asn: 65000,
                vni: Some(100),
                vni_self: false,
            }),
            additional_route_target_imports: vec![RouteTargetConfig {
                asn: 65001,
                vni: None,
                vni_self: true,
            }],
            routing_profiles: HashMap::from([
                (
                    "INTERNAL".to_string(),
                    FnnRoutingProfileConfig {
                        access_tier: Some(1),
                        ..Default::default()
                    },
                ),
                ("EXTERNAL".to_string(), FnnRoutingProfileConfig::default()),
            ]),
            use_vpc_vrf_loopback: true,
        });
        config.network_security_group = NetworkSecurityGroupConfig {
            max_network_security_group_size: 500,
            stateful_acls_enabled: false,
            policy_overrides: vec![NetworkSecurityGroupRule {
                id: Some("deny-ssh".to_string()),
                src_net: NetworkSecurityGroupRuleNet::Prefix("0.0.0.0/0".parse().unwrap()),
                dst_net: NetworkSecurityGroupRuleNet::Prefix("10.0.0.0/8".parse().unwrap()),
                direction: NetworkSecurityGroupRuleDirection::Ingress,
                ipv6: false,
                src_port_start: None,
                src_port_end: None,
                dst_port_start: Some(22),
                dst_port_end: Some(22),
                protocol: NetworkSecurityGroupRuleProtocol::Tcp,
                action: NetworkSecurityGroupRuleAction::Deny,
                priority: 10,
            }],
        };
        let declared_objects = DeclaredObjects {
            pools: HashMap::from([
                (
                    "vni".to_string(),
                    ResourcePoolConfig {
                        backend: Some("local".to_string()),
                        remote_pool: Some("vni".to_string()),
                        ..integer_pool("1024", "2048")
                    },
                ),
                (
                    "lo-ip".to_string(),
                    ResourcePoolDef {
                        ranges: vec![],
                        prefix: Some("10.180.62.0/26".to_string()),
                        pool_type: ResourcePoolType::Ipv4,
                        delegate_prefix_len: None,
                    }
                    .into(),
                ),
                (
                    "delegated".to_string(),
                    ResourcePoolDef {
                        ranges: vec![],
                        prefix: Some("2001:db8::/48".to_string()),
                        pool_type: ResourcePoolType::Ipv6Prefix,
                        delegate_prefix_len: Some(64),
                    }
                    .into(),
                ),
            ]),
            networks: HashMap::from([
                (
                    "underlay".to_string(),
                    NetworkDefinition {
                        segment_type: NetworkDefinitionSegmentType::Underlay,
                        prefix_v6: Some("2001:db8:1::/64".parse().unwrap()),
                        gateway: Some("10.1.0.1".parse().unwrap()),
                        dhcpv6_link_address: Some("2001:db8:1::1".parse().unwrap()),
                        mtu: 1500,
                        reserve_first: 0,
                        allocation_strategy: AllocationStrategy::Reserved,
                        infer_slaac_eui64_addresses: true,
                        vpc_name: Some("admin".to_string()),
                        ..network("10.1.0.0/24")
                    },
                ),
                ("admin".to_string(), network("10.0.0.0/24")),
            ]),
            vpcs: HashMap::from([(
                "admin".to_string(),
                VpcDefinition {
                    organization_id: Some("org-a".to_string()),
                    routing_profile_type: Some("INTERNAL".to_string()),
                    routing_profile_overrides: Some(VpcRoutingProfileOverrides {
                        leak_default_route_from_underlay: Some(true),
                        ..Default::default()
                    }),
                    ..vpc(4000)
                },
            )]),
        };

        let site_config = config.site_config(declared_objects).expect("site config");

        assert_eq!(
            site_config.ib_config,
            Some(forge::SiteConfigIbConfig {
                max_partition_per_tenant: 8,
                enabled: true,
                allow_insecure: true,
                mtu: 2,
                rate_limit: 100,
                service_level: 3,
                fabric_monitor_run_interval: Some(std::time::Duration::from_secs(90).into()),
            })
        );
        assert_eq!(
            site_config.ib_fabrics,
            vec![forge::SiteConfigIbFabric {
                name: "default".to_string(),
                endpoints: vec!["https://192.0.2.10:443".to_string()],
                // The second declared range covers no value.
                pkeys: vec![
                    forge::SiteConfigRange {
                        first: "0x0001".to_string(),
                        last: "0x00ff".to_string(),
                        auto_assign: true,
                    },
                    forge::SiteConfigRange {
                        first: "0x7000".to_string(),
                        last: "0x7ffe".to_string(),
                        auto_assign: false,
                    },
                ],
                backend: Some("local".to_string()),
                remote_pool: Some("ib_fabrics.default.pkey".to_string()),
                auth: Some(forge::UfmAuthMode::ClientCertificate as i32),
            }]
        );
        assert_eq!(
            site_config.pools,
            vec![
                forge::SiteConfigPool {
                    name: "delegated".to_string(),
                    r#type: forge::ResourcePoolType::Ipv6Prefix as i32,
                    ranges: vec![],
                    prefix: Some("2001:db8::/48".to_string()),
                    delegate_prefix_len: Some(64),
                    backend: None,
                    remote_pool: None,
                },
                forge::SiteConfigPool {
                    name: "lo-ip".to_string(),
                    r#type: forge::ResourcePoolType::Ipv4 as i32,
                    ranges: vec![],
                    prefix: Some("10.180.62.0/26".to_string()),
                    delegate_prefix_len: None,
                    backend: None,
                    remote_pool: None,
                },
                forge::SiteConfigPool {
                    name: "vni".to_string(),
                    r#type: forge::ResourcePoolType::Integer as i32,
                    ranges: vec![forge::SiteConfigRange {
                        first: "1024".to_string(),
                        last: "2047".to_string(),
                        auto_assign: true,
                    }],
                    prefix: None,
                    delegate_prefix_len: None,
                    backend: Some("local".to_string()),
                    remote_pool: Some("vni".to_string()),
                },
            ]
        );
        assert_eq!(
            site_config.resource_pool_backends,
            vec![
                forge::SiteConfigResourcePoolBackend {
                    name: "local".to_string(),
                    r#type: forge::ResourcePoolBackendKind::Integrated as i32,
                    endpoint: None,
                    tls: None,
                },
                forge::SiteConfigResourcePoolBackend {
                    name: "remote".to_string(),
                    r#type: forge::ResourcePoolBackendKind::Grpc as i32,
                    endpoint: Some("https://allocator.example/".to_string()),
                    tls: Some(forge::SiteConfigResourcePoolTls {
                        ca_cert_file: Some("/etc/nico/allocator-ca.pem".to_string()),
                        client_cert_file: None,
                        client_key_file: None,
                    }),
                },
            ]
        );
        assert_eq!(
            site_config.networks,
            vec![
                forge::SiteConfigNetwork {
                    name: "admin".to_string(),
                    r#type: forge::NetworkSegmentType::Admin as i32,
                    prefix: "10.0.0.0/24".to_string(),
                    prefix_v6: None,
                    gateway: None,
                    dhcpv6_link_address: None,
                    mtu: 9000,
                    reserve_first: 5,
                    allocation_strategy: forge::NetworkAllocationStrategy::Dynamic as i32,
                    infer_slaac_eui64_addresses: false,
                    vpc_name: None,
                },
                forge::SiteConfigNetwork {
                    name: "underlay".to_string(),
                    r#type: forge::NetworkSegmentType::Underlay as i32,
                    prefix: "10.1.0.0/24".to_string(),
                    prefix_v6: Some("2001:db8:1::/64".to_string()),
                    gateway: Some("10.1.0.1".to_string()),
                    dhcpv6_link_address: Some("2001:db8:1::1".to_string()),
                    mtu: 1500,
                    reserve_first: 0,
                    allocation_strategy: forge::NetworkAllocationStrategy::Reserved as i32,
                    infer_slaac_eui64_addresses: true,
                    vpc_name: Some("admin".to_string()),
                },
            ]
        );
        assert_eq!(
            site_config.vpcs,
            vec![forge::SiteConfigVpc {
                name: "admin".to_string(),
                organization_id: Some("org-a".to_string()),
                network_virtualization_type: forge::VpcVirtualizationType::Fnn as i32,
                routing_profile_type: Some("INTERNAL".to_string()),
                routing_profile_overrides: Some(forge::VpcRoutingProfileOverrides {
                    leak_default_route_from_underlay: Some(true),
                    ..Default::default()
                }),
                vni: Some(4000),
            }]
        );
        assert_eq!(
            site_config.fnn,
            Some(forge::SiteConfigFnn {
                admin_vpc: Some(forge::SiteConfigFnnAdminVpc {
                    enabled: true,
                    l3_only: true,
                    vpc_vni: Some(4000),
                    routing_profile: Some(forge::NamedRoutingProfileConfig {
                        internal: Some(true),
                        ..Default::default()
                    }),
                }),
                common_internal_route_target: Some(rpc::common::RouteTarget {
                    asn: 65000,
                    vni: Some(100),
                    vni_self: false,
                }),
                additional_route_target_imports: vec![rpc::common::RouteTarget {
                    asn: 65001,
                    vni: None,
                    vni_self: true,
                }],
                routing_profiles: vec![
                    forge::NamedRoutingProfile {
                        name: "EXTERNAL".to_string(),
                        config: Some(forge::NamedRoutingProfileConfig::default()),
                    },
                    forge::NamedRoutingProfile {
                        name: "INTERNAL".to_string(),
                        config: Some(forge::NamedRoutingProfileConfig {
                            access_tier: Some(1),
                            ..Default::default()
                        }),
                    },
                ],
                use_vpc_vrf_loopback: true,
            })
        );
        assert_eq!(
            site_config.network_security_group,
            Some(forge::SiteConfigNetworkSecurityGroup {
                max_network_security_group_size: 500,
                stateful_acls_enabled: false,
                policy_overrides: vec![forge::NetworkSecurityGroupRuleAttributes {
                    id: Some("deny-ssh".to_string()),
                    direction: forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                        as i32,
                    ipv6: false,
                    src_port_start: None,
                    src_port_end: None,
                    dst_port_start: Some(22),
                    dst_port_end: Some(22),
                    protocol: forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp as i32,
                    action: forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny as i32,
                    priority: 10,
                    source_net: Some(SourceNet::SrcPrefix("0.0.0.0/0".to_string())),
                    destination_net: Some(DestinationNet::DstPrefix("10.0.0.0/8".to_string())),
                }],
            })
        );
    }

    /// A config that sets none of the sections reports the two optional ones
    /// as unset, the lists as empty, and the security group defaults.
    #[test]
    fn site_config_reports_unset_sections() {
        let site_config = config_without_sections()
            .site_config(DeclaredObjects::default())
            .expect("site config");

        assert_eq!(site_config.ib_config, None);
        assert_eq!(site_config.ib_fabrics, vec![]);
        assert_eq!(site_config.pools, vec![]);
        assert_eq!(site_config.resource_pool_backends, vec![]);
        assert_eq!(site_config.networks, vec![]);
        assert_eq!(site_config.vpcs, vec![]);
        assert_eq!(site_config.fnn, None);
        assert_eq!(
            site_config.network_security_group,
            Some(forge::SiteConfigNetworkSecurityGroup {
                max_network_security_group_size: NetworkSecurityGroupConfig::default()
                    .max_network_security_group_size,
                stateful_acls_enabled: true,
                policy_overrides: vec![],
            })
        );
    }

    /// A range bound that is not a value of its pool type has no first or last
    /// value to report, so the read fails and names the key to correct.
    #[test]
    fn site_config_rejects_an_unreadable_range() {
        value_scenarios!(
            run = |(fabric_range, pool_range)| {
                let mut config = config_without_sections();
                let mut declared_objects = DeclaredObjects::default();
                if let Some((start, end)) = fabric_range {
                    config.ib_fabrics.insert("default".to_string(), IbFabricDefinition {
                        endpoints: vec![],
                        auth: None,
                        pkeys: vec![Range {
                            start: start.to_string(),
                            end: end.to_string(),
                            auto_assign: true,
                        }],
                        backend: None,
                        remote_pool: None,
                    });
                }
                if let Some((start, end)) = pool_range {
                    declared_objects
                        .pools
                        .insert("vni".to_string(), integer_pool(start, end));
                }
                config
                    .site_config(declared_objects)
                    .err()
                    .map(|error| error.to_string())
                    .unwrap_or_default()
            };
            "the error names the declaring key" {
                (Some(("0x1", "pkey")), None) => "invalid value: ib_fabrics.default.pkeys cannot be reported: range bound `pkey` is not a valid Integer value".to_string(),
                (None, Some(("one", "10"))) => "invalid value: pools.vni.ranges cannot be reported: range bound `one` is not a valid Integer value".to_string(),
            }
        );
    }
}
