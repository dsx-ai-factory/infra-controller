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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

use ::rpc::forge as rpc;
use carbide_network::ip::prefix::IpNet;
use carbide_network::sanitized_mac;
use carbide_network::virtualization::{RouteTargetContributions, VpcVirtualizationType};
use eyre::WrapErr;
use gtmpl_derive::Gtmpl;
use ipnetwork::{Ipv4Network, Ipv6Network};
use mac_address::MacAddress;
use serde::Deserialize;
use version_compare::{Part, Version};

pub const PATH: &str = "var/support/nvue_startup.yaml";
pub const SAVE_PATH: &str = "etc/nvue.d/startup.yaml";
pub const PATH_ACL: &str = "etc/cumulus/acl/policy.d/70-forge_nvue.rules";

const TMPL_ETV_WITH_NVUE: &str = include_str!("../templates/nvue_startup_etv.conf");
const TMPL_FNN: &str = include_str!("../templates/nvue_startup_fnn.conf");

/// Returns the NVUE template for the given virtualization type.
pub fn template_for(vtype: VpcVirtualizationType) -> eyre::Result<&'static str> {
    match vtype {
        VpcVirtualizationType::EthernetVirtualizer
        | VpcVirtualizationType::EthernetVirtualizerWithNvue => Ok(TMPL_ETV_WITH_NVUE),
        VpcVirtualizationType::Fnn => Ok(TMPL_FNN),
        // Flat VPCs attach instances via a plain NIC (the host's
        // primary fabric interface is not a DPU), so there's no NVUE
        // template to render for them -- this function is the DPU
        // agent's template selector, and Flat instances don't run
        // through a DPU agent at all.
        //
        // (NICo today doesn't model mixed-mode hosts that have a NIC
        // primary plus secondary DPUs used for VFs; if that ever
        // becomes a target, the dispatch here would need rethinking.)
        VpcVirtualizationType::Flat => {
            Err(eyre::eyre!("flat VPC virtualization type not supported",))
        }
    }
}

/// This value is added to the priority value specified
/// by users for their NSG rules.
const NETWORK_SECURITY_GROUP_RULE_PRIORITY_START: u32 = 2000;

const VPC_ISOLATION_RULE_INDEX_START: usize = 10;
const SITE_FABRIC_RULE_INDEX_START: usize = 1000;
// BGP imports default to administrative distances 20 (eBGP) and 200 (iBGP).
// Keep isolation below those imports while leaving 251..=254 available for
// lower-priority routes. Missing authorized routes remain unreachable.
const FNN_VPC_ISOLATION_ROUTE_DISTANCE: u8 = 250;
// NVUE's default maximum RA interval is 600 seconds. RFC 8106 recommends an
// RDNSS lifetime of at least three maximum intervals so clients do not lose
// DNS between otherwise healthy advertisements.
const IPV6_ROUTER_LIFETIME_SECS: u32 = 1800;
const IPV6_RDNSS_LIFETIME_SECS: u32 = 1800;

/// Returns an assigned IPv6 host route only when it is the concrete `/128`
/// belonging to `host_address`. SLAAC has no assigned host address, so its
/// shared `/64` must never be treated as an L2 host route.
fn assigned_ipv6_host_route<'a>(
    host_address: Option<&str>,
    host_route: Option<&'a str>,
) -> Option<&'a str> {
    let host_address = host_address?.parse::<Ipv6Addr>().ok()?;
    let host_route = host_route?;
    let IpNet::V6(prefix) = host_route.parse::<IpNet>().ok()? else {
        return None;
    };

    (prefix.prefix_len() == 128 && prefix.network() == host_address).then_some(host_route)
}

/// Deduplicated ACL prefixes and the first index available after their rules.
struct PreparedAclPrefixes {
    prefixes: Vec<Prefix>,
    next_index: usize,
}

/// Builds a stable CIDR union and resolves duplicate indices within one ACL namespace.
fn deduplicate_acl_prefixes(
    prefixes: impl IntoIterator<Item = Prefix>,
) -> eyre::Result<PreparedAclPrefixes> {
    // ACL rule order is observable, so preserve the first occurrence of each prefix.
    let mut seen_prefixes = HashSet::new();
    let mut unique_prefixes: Vec<_> = prefixes
        .into_iter()
        .filter(|prefix| seen_prefixes.insert(prefix.Prefix.clone()))
        .collect();
    let mut next_index = unique_prefixes
        .iter()
        .map(|prefix| {
            prefix
                .Index
                .parse::<usize>()
                .wrap_err_with(|| format!("invalid ACL rule index {}", prefix.Index))
        })
        .collect::<eyre::Result<Vec<_>>>()?
        .into_iter()
        .max()
        .unwrap_or(VPC_ISOLATION_RULE_INDEX_START - 1)
        .checked_add(1)
        .ok_or_else(|| eyre::eyre!("VPC isolation rule index overflow"))?;
    let mut used_indices = HashSet::new();

    for prefix in &mut unique_prefixes {
        // Preserve established indices; move only a distinct prefix that reuses one.
        if !used_indices.insert(prefix.Index.clone()) {
            prefix.Index = next_index.to_string();
            used_indices.insert(prefix.Index.clone());
            next_index = next_index
                .checked_add(1)
                .ok_or_else(|| eyre::eyre!("VPC isolation rule index overflow"))?;
        }
    }

    Ok(PreparedAclPrefixes {
        prefixes: unique_prefixes,
        next_index,
    })
}

/// Reassigns one ACL prefix list to a collision-free contiguous index range.
fn reindex_acl_prefixes(prefixes: &[Prefix], start_index: usize) -> eyre::Result<Vec<Prefix>> {
    prefixes
        .iter()
        .enumerate()
        .map(|(offset, prefix)| {
            let index = start_index
                .checked_add(offset)
                .ok_or_else(|| eyre::eyre!("ACL rule index overflow"))?;
            Ok(Prefix {
                Index: index.to_string(),
                Prefix: prefix.Prefix.clone(),
            })
        })
        .collect()
}

/// This limits the number of rules we'll allow into the set for
/// nvue.  We do not expect to ever hit this as the rules should
/// have been limited before they reached the DPU.  It's purpose here
/// is defense-in-depth.
///
/// We have something similar on the controller side, though the limit
/// there is likely to stay in the hundreds.  The limit here will
/// likely always be far larger because we're only concerned with
/// protecting the DPU from getting a rule set that would expand
/// into something big enough to exhaust its physical resources.
/// We want a limit small enough to protect us but big enough that we
/// don't have to remember to keep bumping this up as we decide nvue
/// can handle more rules.
///
/// *_NOTE: This is a limit per unique NSG.  Multiple interfaces could
/// each have a unique NSG associated, either directly or via different VPC
/// associations per interface._*
const NETWORK_SECURITY_GROUP_RULE_COUNT_MAX: usize = 10000;

/// `split_prefixes_by_family` splits a list of CIDR prefix strings
/// into IPv4 and IPv6 buckets. Each bucket gets sequential indices
/// starting at `start_index`. Unparseable prefixes are warned and
/// dropped (because NVUE would fail on invalid addresses anyway).
///
/// `filter` accepts a set of prefixes that can be compared to `prefixes`, and any prefix not
/// found in `filter` will be removed.
/// `start_index` should usually be set to 1 to avoid nvue config complaints when
/// using the output as part of policy generation.
fn split_prefixes_by_family(
    prefixes: &[String],
    filter: Option<&[IpNet]>,
    start_index: usize,
) -> (Vec<Prefix>, Vec<Prefix>) {
    let valid: Vec<_> = if let Some(filter) = filter {
        prefixes
            .iter()
            .filter_map(|s| match s.parse::<IpNet>() {
                Ok(net) => {
                    if filter.iter().any(|f| prefix_contains(f, &net)) {
                        Some((s.clone(), net))
                    } else {
                        tracing::warn!(
                            prefix = %net,
                            "excluding prefix outside filter list");
                        None
                    }
                }
                Err(e) => {
                    tracing::warn!(prefix = %s, error = %e, "dropping unparseable prefix");
                    None
                }
            })
            .collect()
    } else {
        prefixes
            .iter()
            .filter_map(|s| match s.parse::<IpNet>() {
                Ok(net) => Some((s.clone(), net)),
                Err(e) => {
                    tracing::warn!(prefix = %s, error = %e, "dropping unparseable prefix");
                    None
                }
            })
            .collect()
    };

    let (v4, v6): (Vec<_>, Vec<_>) = valid
        .into_iter()
        .partition(|(_, net)| matches!(net, IpNet::V4(_)));

    // NOTE: The implicit assumption here is that v4 and v6 prefixes will always be listed separately (in policies, etc),
    // and so they can share the same index starting point.
    // This is probably true, but might be good to not work under that assumption.
    let make_prefixes = |items: Vec<(String, IpNet)>| -> Vec<Prefix> {
        items
            .into_iter()
            .enumerate()
            .map(|(idx, (s, _))| Prefix {
                Index: format!("{}", idx + start_index),
                Prefix: s,
            })
            .collect()
    };

    (make_prefixes(v4), make_prefixes(v6))
}

/// Returns whether `candidate` is equal to or narrower than `allowed`.
fn prefix_contains(allowed: &IpNet, candidate: &IpNet) -> bool {
    match (allowed, candidate) {
        (IpNet::V4(allowed), IpNet::V4(candidate)) => {
            allowed.prefix_len() <= candidate.prefix_len() && allowed.contains(&candidate.network())
        }
        (IpNet::V6(allowed), IpNet::V6(candidate)) => {
            allowed.prefix_len() <= candidate.prefix_len() && allowed.contains(&candidate.network())
        }
        _ => false,
    }
}

/// Parses a list of strings to a Vec of IpNet, dropping
/// and warning about parse failures.
fn parse_prefixes(prefixes: &[String]) -> Vec<IpNet> {
    prefixes
        .iter()
        .filter_map(|prefix| match prefix.parse::<IpNet>() {
            Ok(prefix) => Some(prefix),
            Err(e) => {
                tracing::warn!(
                    prefix = %prefix,
                    error = %e,
                    "dropping unparseable VPC anycast prefix"
                );
                None
            }
        })
        .collect()
}

pub fn build(conf: NvueConfig) -> eyre::Result<String> {
    let template = template_for(conf.vpc_virtualization_type)?;
    let use_admin_network = conf.use_admin_network;
    let is_etv = matches!(
        conf.vpc_virtualization_type,
        VpcVirtualizationType::EthernetVirtualizer
            | VpcVirtualizationType::EthernetVirtualizerWithNvue
    );
    let is_dpu_os = conf.is_dpu_os;
    let fmds_gateway_vlan = conf.fmds_gateway_vlan;
    // HostInterfaces is the legacy template shape. The same host-facing values
    // are mirrored into TmplConfigPort so templates can move off HostInterfaces.
    let host_interfaces: Vec<TmplHostInterfaces> = conf
        .ct_access_vlans
        .into_iter()
        .map(|vl| TmplHostInterfaces {
            ID: vl.vlan_id,
            HostIP: vl.ip,
            HostIPv6: vl.ipv6_vlan_config.as_ref().map(|v6| v6.ip.clone()),
            HostRoute: vl.network,
        })
        .collect();

    let deprecated_routing_profile = conf.ct_routing_profile.clone();
    let deprecated_tenant_routing_profile = deprecated_routing_profile
        .as_ref()
        .map(TmplRoutingProfile::try_from)
        .transpose()?;

    // There are two assumptions about pre-FNN...
    // 1 - ManagedHostNetworkConfigResponse only has rules inherited either from VPC or Instance,
    //     and VPC-spanning per-interface isn't possible.
    // 2 - There is only one DPU.
    //
    // Both of these are valid assumptions right now because L3 EVPN and multi-DPU are only possible with FNN,
    // We probably shouldn't warn anymore, but we probably should drop info for now.

    if conf.network_security_groups.len() > 1 {
        tracing::info!(
            "Found more than one interface with network security group applied in ManagedHostNetworkConfigResponse, so rules will be merged when FNN is not in use.",
        );
    }

    let mut nsg_id_index_map = HashMap::<String, u16>::new();
    let mut network_security_groups =
        Vec::<TmplNetworkSecurityGroup>::with_capacity(conf.network_security_groups.len());

    // Pre-FNN will still expect a merged/flattened version.
    let mut merged_ingress_ipv4_nsg_rules = vec![];
    let mut merged_ingress_ipv6_nsg_rules = vec![];
    let mut merged_egress_ipv4_nsg_rules = vec![];
    let mut merged_egress_ipv6_nsg_rules = vec![];

    let has_network_security_group = !conf.network_security_groups.is_empty();

    for (i, nsg) in conf.network_security_groups.into_iter().enumerate() {
        let idx = i.try_into().wrap_err_with(|| {
            format!(
                "number of unique network security groups exceeds {} limit",
                u16::MAX
            )
        })?;

        nsg_id_index_map.insert(nsg.id, idx);

        let (ingress_ipv4_rules, egress_ipv4_rules, ingress_ipv6_rules, egress_ipv6_rules) =
            prepare_network_security_group_rules(nsg.rules)?;

        merged_ingress_ipv4_nsg_rules.extend_from_slice(&ingress_ipv4_rules);
        merged_ingress_ipv6_nsg_rules.extend_from_slice(&ingress_ipv6_rules);
        merged_egress_ipv4_nsg_rules.extend_from_slice(&egress_ipv4_rules);
        merged_egress_ipv6_nsg_rules.extend_from_slice(&egress_ipv6_rules);

        network_security_groups.push(TmplNetworkSecurityGroup {
            Index: idx,
            StatefulEgress: nsg.stateful_egress,
            IngressNetworkSecurityGroupRulesIpv4: ingress_ipv4_rules,
            IngressNetworkSecurityGroupRulesIpv6: ingress_ipv6_rules,
            EgressNetworkSecurityGroupRulesIpv4: egress_ipv4_rules,
            EgressNetworkSecurityGroupRulesIpv6: egress_ipv6_rules,
        });
    }

    let mut port_configs = Vec::with_capacity(conf.ct_port_configs.len());
    let mut vpc_configs = HashMap::<u32, TmplVpc>::new();

    // For non-FNN (ETV), tenant-wide VPC peer prefixes and VNIs come from
    // the first port config that has them. Extract these before the loop.
    let (vpc_peer_prefixes, vpc_peer_prefixes_ipv6) = if is_etv {
        conf.ct_port_configs
            .iter()
            .find(|p| !p.vpc_peer_prefixes.is_empty())
            .map(|p| split_prefixes_by_family(&p.vpc_peer_prefixes, None, 1))
            .unwrap_or_default()
    } else {
        (vec![], vec![])
    };
    let vpc_peer_vnis: Vec<TmplVni> = if is_etv {
        conf.ct_port_configs
            .iter()
            .find(|p| !p.vpc_peer_vnis.is_empty())
            .map(|p| {
                p.vpc_peer_vnis
                    .iter()
                    .map(|vni| TmplVni { Vni: *vni })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        vec![]
    };

    if is_etv
        && conf
            .ct_port_configs
            .iter()
            .filter(|p| !p.vpc_peer_prefixes.is_empty())
            .count()
            > 1
    {
        tracing::info!(
            "Found more than one tenant interface, so VPC peering details of only the first found will be used when FNN is not in use."
        );
    }

    let mut has_any_vpc_vrf_loopback = false;
    let mut fmds_gateway_matched = false;
    let mut vpc_anycast_prefix_cache = HashMap::<u32, Vec<IpNet>>::new();

    for (base_i, network) in conf.ct_port_configs.into_iter().enumerate() {
        let l3_vni = network.l3_vni.unwrap_or_default();
        // Prefer the per-port VPC routing profile, falling back to the deprecated tenant-level profile.
        let vpc_routing_profile = network
            .routing_profile
            .as_ref()
            .or(deprecated_routing_profile.as_ref());

        // This check is already done in the primary caller, but it's cheap and it matters here,
        // so just being extra defensive.
        if conf.vpc_virtualization_type == VpcVirtualizationType::Fnn
            && vpc_routing_profile.is_none()
        {
            return Err(eyre::eyre!(
                "BUG: FNN config provided without routing-profile"
            ));
        }

        // Cache the allowed_anycast_prefixes for the first VPC seen for this l3_vni
        // so that we don't keep reparsing in the event that multiple interfaces are in the same VPC.
        // l3_vni to VPC is 1:1, and the same l3_vni shouldn't see a different profile.
        // This only matters for FNN, and we've just checked that a routing profile exists
        // if this is an FNN config.
        // Here's what we expect:
        // - If a user wants to apply per-interface prefix filters, there must be a VPC-level
        //   prefix list specified to compare for validity.
        // - If the list in the VPC profile is empty, then we're going to end up intentionally
        //   filtering out any per-interface anycast prefixes.
        // - The template then, for now, provides a fallback that allows anything in site_anycast_prefixes,
        //   which will soon be ignored for FNN.
        // - Once that fallback is removed, an empty VPC profile prefix list filters out all interface-level prefixes.
        // This continues the pattern of explicit opt-in for for anycast prefix filtering by VPC profile
        // until we finally remove the site_anycast_prefix support for FNN.
        vpc_anycast_prefix_cache.entry(l3_vni).or_insert_with(|| {
            parse_prefixes(
                vpc_routing_profile
                    .map(|p| p.allowed_anycast_prefixes.as_slice())
                    .unwrap_or_default(),
            )
        });

        let routing_profile = vpc_routing_profile
            .map(TmplRoutingProfile::try_from)
            .transpose()?;
        let interface_profile = network.interface_routing_profile.as_ref();
        let interface_routing_profile = {
            match (vpc_routing_profile, interface_profile) {
                // If there's an interface-specific profile, make sure it's a subset of what's
                // on the VPC.
                (Some(_), Some(interface_profile)) => {
                    let filter = vpc_anycast_prefix_cache
                        .get(&l3_vni)
                        .map(|v| v.as_slice())
                        .unwrap_or_default();

                    let (v4, v6) = split_prefixes_by_family(
                        &interface_profile.allowed_anycast_prefixes,
                        Some(filter),
                        1,
                    );

                    Some(TmplInterfaceRoutingProfile {
                        HasAllowedAnycastPrefixesIpv4: !v4.is_empty(),
                        HasAllowedAnycastPrefixesIpv6: !v6.is_empty(),
                        AllowedAnycastPrefixesIpv4: v4,
                        AllowedAnycastPrefixesIpv6: v6,
                    })
                }
                // If there's no interface-specific profile, just inherit from the VPC.
                // Let this happen in the template for now.
                (Some(_), None) => None,

                // If there's no VPC routing profile, then lock it down by default.
                // For FNN, there should always be a routing profile.
                // For the legacy ETV, it won't be referencing interface routing profiles.
                (None, _) => None,
            }
        };
        let svi_mac = vni_to_svi_mac(network.vni.unwrap_or(0))?.to_string();

        let (vpc_ipv4, _) =
            split_prefixes_by_family(&network.vpc_prefixes, None, (base_i + 1) * 10);
        let router_advertisement = network
            .ipv6_port_config
            .as_ref()
            .and_then(|ipv6| ipv6.router_advertisement.as_ref());
        // A validated admin L2 RA proves this is the host-facing boundary for
        // the stretched admin segment. Tenant ports do not inherit this ACL.
        let has_admin_ipv6_overlay_containment =
            use_admin_network && network.is_l2_segment && router_advertisement.is_some();
        // FRR accepts repeated RDNSS commands, so retain only the first
        // occurrence of each resolver while preserving discovery order.
        let mut rendered_rdnss_servers = HashSet::new();
        let ipv6_rdnss_servers = router_advertisement
            .into_iter()
            .flat_map(|ra| ra.rdnss_servers.iter())
            .filter(|server| rendered_rdnss_servers.insert(**server))
            .map(ToString::to_string)
            .collect();

        let port = TmplConfigPort {
            InterfaceName: network.interface_name.clone(),
            Index: format!("{}", (base_i + 1) * 10),
            VlanID: network.vlan,
            HostIP: network.host_ip.clone(),
            HostIPv6: network
                .host_ipv6
                .clone()
                .filter(|address| !address.is_empty()),
            HostRoute: network.host_route.clone(),
            HostIPv6Route: network.host_ipv6_route.clone(),
            // HasRoutingProfile means this port has an interface override; otherwise templates inherit from the VPC profile.
            HasRoutingProfile: interface_routing_profile.is_some(),
            RoutingProfile: interface_routing_profile.unwrap_or_default(),
            IsPhy: network.is_phy,
            L2VNI: network.vni.map(|x| x.to_string()).unwrap_or_default(),
            // Preserve empty scalar gateway omission for legacy `write nvue` inputs.
            IPs: network
                .gateway_cidrs
                .into_iter()
                .filter(|address| !address.is_empty())
                .collect(),
            IPsIpv6: network
                .ipv6_port_config
                .iter()
                .flat_map(|v6| &v6.gateway_cidrs)
                .filter(|address| !address.is_empty())
                .cloned()
                .collect(),
            HasIpv6RouterAdvertisement: router_advertisement.is_some(),
            HasAdminIpv6OverlayContainment: has_admin_ipv6_overlay_containment,
            // Validated routed RA uses the physical port, while
            // validated admin L2 RA uses its already-rendered VLAN SVI.
            Ipv6RouterAdvertisementInterface: router_advertisement
                .map(|_| {
                    if network.is_l2_segment {
                        format!("vlan{}", network.vlan)
                    } else {
                        network.interface_name.clone()
                    }
                })
                .unwrap_or_default(),
            Ipv6RouterAdvertisementPrefix: router_advertisement
                .map(|ra| ra.prefix.clone())
                .unwrap_or_default(),
            Ipv6RouterAdvertisementManagedConfig: router_advertisement
                .is_some_and(|ra| ra.mode == Ipv6RouterAdvertisementMode::Stateful),
            Ipv6RouterAdvertisementAutoconfig: router_advertisement
                .is_some_and(|ra| ra.mode == Ipv6RouterAdvertisementMode::Slaac),
            Ipv6RouterLifetimeSecs: IPV6_ROUTER_LIFETIME_SECS,
            Ipv6RdnssServers: ipv6_rdnss_servers,
            Ipv6RdnssLifetimeSecs: IPV6_RDNSS_LIFETIME_SECS,
            SviIPs: network.svi_ip.iter().cloned().collect(),
            SviIPsIpv6: network
                .ipv6_port_config
                .as_ref()
                .and_then(|v6| v6.svi_ip.clone())
                .into_iter()
                .collect(),
            SviMAC: svi_mac,
            VrfName: format!("vpc_{l3_vni}"),
            // Only ETV uses VPC prefixes for tenant-wide isolation ACL permits.
            VpcPrefixes: vpc_ipv4,
            IsL2Segment: network.is_l2_segment,
            StorageTarget: false, // XXX (Classic, L3)
            HasNetworkSecurityGroup: network.network_security_group_id.is_some(),
            NetworkSecurityGroupIndex: network
                .network_security_group_id
                .as_ref()
                .map(|nid| {
                    nsg_id_index_map
                    .get(nid)
                    .copied()
                    .ok_or_else(|| {
                    eyre::eyre!(
                        "BUG: PortConfig references network security group ID that does not exist",
                    )
                    })
                })
                .transpose()?,
            // FMDS is host-only, so a hidden service port must never claim its gateway role.
            HasFmdsGateway: !is_dpu_os
                && !network.is_service
                && fmds_gateway_vlan == Some(network.vlan),
        };
        if port.HasFmdsGateway {
            fmds_gateway_matched = true;
        }
        let port_has_neighbor = !port.HostIP.is_empty() || port.HostIPv6.is_some();
        let port_has_ipv4_host_route = !port.HostRoute.is_empty();
        let port_has_ipv6_host_route = port
            .HostIPv6Route
            .as_deref()
            .is_some_and(|route| !route.is_empty());

        // Render the VRF loopback as IPv4 /32 or IPv6 /128, independently of the port's link address family.
        let vrf_loopback = network
            .tenant_vrf_loopback_ip
            .as_deref()
            .map(|address| {
                address
                    .parse::<IpAddr>()
                    .map(|address| IpNet::from(address).to_string())
                    .wrap_err_with(|| format!("invalid tenant VRF loopback {address}"))
            })
            .transpose()?;
        has_any_vpc_vrf_loopback = has_any_vpc_vrf_loopback || vrf_loopback.is_some();

        vpc_configs
            .entry(l3_vni)
            .and_modify(|v| {
                if let (Some(existing_profile), Some(next_profile)) =
                    (v.RoutingProfile.as_ref(), routing_profile.as_ref())
                    && existing_profile != next_profile
                {
                    tracing::warn!(
                        l3_vni,
                        "found different routing profiles for the same VPC L3 VNI; using the first profile"
                    );
                }
                if v.RoutingProfile.is_none() {
                    v.RoutingProfile = routing_profile.clone();
                }
                // A service-only port can supply the VPC loopback after a host port created the
                // shared VRF.
                if !v.HasVrfLoopback
                    && let Some(loopback) = vrf_loopback.as_ref()
                {
                    v.HasVrfLoopback = true;
                    v.VrfLoopback.clone_from(loopback);
                }
                v.HasNeighbors |= port_has_neighbor;
                v.HasIpv4HostRoutes |= port_has_ipv4_host_route;
                v.HasIpv6HostRoutes |= port_has_ipv6_host_route;
                v.PortConfigs.push(port.clone());
            })
            .or_insert_with(|| TmplVpc {
                VrfName: port.VrfName.clone(),
                L3VNI: l3_vni,
                HasVrfLoopback: vrf_loopback.is_some(),
                VrfLoopback: vrf_loopback.unwrap_or_default(),
                HasNeighbors: port_has_neighbor,
                HasIpv4HostRoutes: port_has_ipv4_host_route,
                HasIpv6HostRoutes: port_has_ipv6_host_route,
                PortConfigs: vec![port.clone()],
                VpcPeerVnis: network
                    .vpc_peer_vnis
                    .iter()
                    .map(|vni| TmplVni { Vni: *vni })
                    .collect(),
                RoutingProfile: routing_profile.clone(),
                EvpnRouteTargetImports: Vec::new(),
                EvpnRouteTargetExports: Vec::new(),
                ImportRouteTargetsAutomatically: false,
                HasTray: false,
                Tray: TmplTrayInternet::default(),
                IsGw: false,
                Gw: TmplGwVpc::default(),
                HasNatAnchor: false,
                ExportsNatAnchor: false,
                NatAnchor: String::new(),
                GwAddressPrefixes: Vec::new(),
            });

        port_configs.push(port);
    }

    if let Some(vlan) = fmds_gateway_vlan
        && !fmds_gateway_matched
    {
        tracing::error!(
            vlan,
            "fmds_gateway_vlan not found in any port config; FMDS gateway address will not be configured"
        );
    }

    let include_bridge = !port_configs.is_empty() && port_configs.iter().all(|b| b.IsL2Segment);

    let (
        ingress_ipv4_override_rules,
        egress_ipv4_override_rules,
        ingress_ipv6_override_rules,
        egress_ipv6_override_rules,
    ) = prepare_network_security_group_rules(conf.network_security_policy_override_rules)?;

    let (site_fabric_ipv4, site_fabric_ipv6) = split_prefixes_by_family(
        &conf.site_fabric_prefixes,
        None,
        SITE_FABRIC_RULE_INDEX_START,
    );

    let mut vpcs = vpc_configs.into_values().collect::<Vec<TmplVpc>>();
    vpcs.sort_by_key(|a| a.L3VNI);

    if !is_etv {
        let common_export =
            conf.common_internal_route_target
                .as_ref()
                .map(|target| TmplRouteTargetConfig {
                    ASN: target.asn,
                    VNI: target.vni,
                });
        let site_imports = conf
            .additional_route_target_imports
            .iter()
            .map(|target| TmplRouteTargetConfig {
                ASN: target.asn,
                VNI: target.vni,
            })
            .collect::<Vec<_>>();

        // The VPC's VRF uses the first selected routing profile.
        // Compose targets from that shared profile after grouping the ports.
        for vpc in &mut vpcs {
            let contributions = RouteTargetContributions {
                profile_imports: vpc
                    .RoutingProfile
                    .as_ref()
                    .map(|profile| profile.RouteTargetImports.as_slice())
                    .unwrap_or_default(),
                profile_exports: vpc
                    .RoutingProfile
                    .as_ref()
                    .map(|profile| profile.RouteTargetsOnExports.as_slice())
                    .unwrap_or_default(),
                common_export: common_export.as_ref(),
                site_imports: &site_imports,
            };
            let peers = vpc
                .VpcPeerVnis
                .iter()
                .map(|peer| TmplRouteTargetConfig {
                    ASN: conf.datacenter_asn,
                    VNI: peer.Vni,
                })
                .collect::<Vec<_>>();
            let targets = contributions.compose(
                TmplRouteTargetConfig {
                    ASN: conf.datacenter_asn,
                    VNI: vpc.L3VNI,
                },
                &peers,
            );
            vpc.EvpnRouteTargetImports = targets.imports;
            vpc.EvpnRouteTargetExports = targets.exports;
            vpc.ImportRouteTargetsAutomatically = targets.import_automatically;
        }
    }

    let (vpc_isolation_prefixes, etv_isolation_next_index) = if is_etv {
        let PreparedAclPrefixes {
            prefixes,
            next_index,
        } = deduplicate_acl_prefixes(
            port_configs
                .iter()
                .flat_map(|port| port.VpcPrefixes.iter().cloned()),
        )?;
        (prefixes, next_index)
    } else {
        (vec![], VPC_ISOLATION_RULE_INDEX_START)
    };
    let site_fabric_ipv4 = if is_etv {
        reindex_acl_prefixes(
            &site_fabric_ipv4,
            etv_isolation_next_index.max(SITE_FABRIC_RULE_INDEX_START),
        )?
    } else {
        site_fabric_ipv4
    };

    // Preserve the established deny-rule floor unless ETV permits occupy it.
    let legacy_deny_prefix_rule_index_start = SITE_FABRIC_RULE_INDEX_START
        .checked_add(conf.site_fabric_prefixes.len())
        .ok_or_else(|| eyre::eyre!("deny-prefix rule index overflow"))?;
    let deny_prefix_rule_index_start = if is_etv && !has_network_security_group {
        legacy_deny_prefix_rule_index_start.max(etv_isolation_next_index)
    } else {
        legacy_deny_prefix_rule_index_start
    };

    let mut tenant_host_routes_to_underlay = Vec::new();
    let mut tenant_host_routes_to_underlay_ipv6 = Vec::new();
    for vpc in vpcs.iter().filter(|vpc| {
        vpc.RoutingProfile
            .as_ref()
            .is_some_and(|profile| profile.LeakTenantHostRoutesToUnderlay)
    }) {
        for port in &vpc.PortConfigs {
            tenant_host_routes_to_underlay.extend_from_slice(&port.IPs);
            // Keep admin PF leaks at /128 without changing routed service-port leaks.
            if port.IsL2Segment || (use_admin_network && port.IsPhy) {
                // A stretched segment installs its shared prefix on every SVI,
                // but only this host's /128 may be leaked to the underlay.
                if let Some(host_route) = assigned_ipv6_host_route(
                    port.HostIPv6.as_deref(),
                    port.HostIPv6Route.as_deref(),
                ) {
                    tenant_host_routes_to_underlay_ipv6.push(host_route.to_owned());
                }
            } else {
                // A routed interface leaks the CIDR installed on the DPU. For
                // stateful IPv6 this is its authoritative /127 link prefix.
                tenant_host_routes_to_underlay_ipv6.extend_from_slice(&port.IPsIpv6);
            }
        }
    }

    // NVUE allows one prefix match per rule, so index both families separately.
    let [
        tenant_host_routes_to_underlay,
        tenant_host_routes_to_underlay_ipv6,
    ] = [
        tenant_host_routes_to_underlay,
        tenant_host_routes_to_underlay_ipv6,
    ]
    .map(|prefixes| {
        prefixes
            .into_iter()
            .enumerate()
            .map(|(offset, prefix)| Prefix {
                Index: (65002 + offset).to_string(),
                Prefix: prefix,
            })
            .collect::<Vec<_>>()
    });

    let (anycast_ipv4, anycast_ipv6) =
        split_prefixes_by_family(&conf.anycast_site_prefixes, None, 1000);
    let (deny_ipv4, deny_ipv6) =
        split_prefixes_by_family(&conf.deny_prefixes, None, deny_prefix_rule_index_start);
    let has_global_interface_acls = !deny_ipv4.is_empty()
        || !deny_ipv6.is_empty()
        || !ingress_ipv4_override_rules.is_empty()
        || !egress_ipv4_override_rules.is_empty()
        || !ingress_ipv6_override_rules.is_empty()
        || !egress_ipv6_override_rules.is_empty();

    let (site_fabric_prefixes, site_fabric_null_routes, site_fabric_null_routes_ipv6) = if is_etv {
        (site_fabric_ipv4, Vec::new(), Vec::new())
    } else {
        (Vec::new(), site_fabric_ipv4, site_fabric_ipv6)
    };

    // `update_nvue` constructs tenant and admin port models in mutually
    // exclusive branches, so tenant RA cannot survive a transition to admin.
    // Both modes validate RA before setting per-port desired state; the
    // renderer therefore needs no separate `use_admin_network` exclusion.
    let has_ipv6_router_advertisements = port_configs
        .iter()
        .any(|port| port.HasIpv6RouterAdvertisement);
    let has_admin_ipv6_overlay_containment = port_configs
        .iter()
        .any(|port| port.HasAdminIpv6OverlayContainment);

    // TODO: Remove the version check when all supported FNN deployments (including
    // standalone installs and DPF overrides) require HBN 3.6.0 or later.
    let ipv6_stateful_acls_enabled = conf.stateful_acls_enabled
        && conf
            .hbn_version
            .as_deref()
            .and_then(Version::from)
            .is_some_and(|version| {
                // Compare the HBN release components independently of packaging metadata.
                matches!(
                    version.parts(),
                    [Part::Number(major), Part::Number(minor), Part::Number(patch), ..]
                        if (*major, *minor, *patch) >= (3, 6, 0)
                )
            });

    // A link goes into the VPC's own VRF, so it renders only for a VNI this DPU has a tenant VRF
    // for, and never on the admin network.
    let mut tray_internet_links = Vec::new();
    if !is_etv && !conf.use_admin_network {
        let mut interfaces = HashSet::new();
        for link in &conf.tray_internet_links {
            let Some(vpc) = vpcs
                .iter_mut()
                .find(|vpc| vpc.L3VNI == link.vni && !vpc.HasTray)
            else {
                continue;
            };
            let Some(row) = tray_internet_row(link, &vpc.VrfName) else {
                continue;
            };
            if !interfaces.insert(row.Interface.clone()) {
                continue;
            }
            vpc.HasTray = true;
            vpc.Tray = row.clone();
            tray_internet_links.push(row);
        }
    }
    let tray_evpn_drop_prefixes = tray_evpn_drop_prefixes(&tray_internet_links);

    // The anchor goes into the VPC's own VRF, like a tray internet link.
    if !is_etv && !conf.use_admin_network {
        for anchor in &conf.nat_anchors {
            let Some(vpc) = vpcs
                .iter_mut()
                .find(|vpc| vpc.L3VNI == anchor.vni && !vpc.HasNatAnchor)
            else {
                continue;
            };
            let mut seen = HashSet::from([anchor.anchor]);
            vpc.HasNatAnchor = true;
            vpc.NatAnchor = anchor.anchor.to_string();
            vpc.GwAddressPrefixes = anchor
                .gw_addresses
                .iter()
                .filter(|address| seen.insert(**address))
                .enumerate()
                .map(|(i, address)| Prefix {
                    Index: (i + 1).to_string(),
                    Prefix: format!("{address}/32"),
                })
                .collect();
            vpc.ExportsNatAnchor = !vpc.GwAddressPrefixes.is_empty();
        }
    }

    // A GW VPC is a VRF of its own, with no host port. A VNI this DPU already has a VRF for is
    // never rendered twice.
    let has_non_gw_vpcs = !vpcs.is_empty();
    let mut gw_vpcs = Vec::new();
    if !is_etv {
        let mut vnis: HashSet<u32> = vpcs.iter().map(|vpc| vpc.L3VNI).collect();
        let mut interfaces: HashSet<String> = tray_internet_links
            .iter()
            .map(|link| link.Interface.clone())
            .collect();
        for gw in &conf.gw_vpcs {
            let row = gw_vpc_row(gw);
            if vnis.contains(&gw.vni) || interfaces.contains(&row.Interface) {
                continue;
            }
            vnis.insert(gw.vni);
            interfaces.insert(row.Interface.clone());
            let gw_target = TmplRouteTargetConfig {
                ASN: gw.gw_route_target.asn,
                VNI: gw.gw_route_target.vni,
            };
            vpcs.push(TmplVpc {
                VrfName: row.VrfName.clone(),
                L3VNI: gw.vni,
                HasVrfLoopback: false,
                VrfLoopback: String::new(),
                HasNeighbors: false,
                HasIpv4HostRoutes: false,
                HasIpv6HostRoutes: false,
                PortConfigs: Vec::new(),
                VpcPeerVnis: Vec::new(),
                // The template reads profile fields on every VRF.
                RoutingProfile: Some(TmplRoutingProfile::default()),
                EvpnRouteTargetImports: vec![
                    TmplRouteTargetConfig {
                        ASN: conf.datacenter_asn,
                        VNI: gw.vni,
                    },
                    gw_target.clone(),
                ],
                EvpnRouteTargetExports: vec![gw_target],
                // Only those two, so no other VPC's anchor resolves the /32s.
                ImportRouteTargetsAutomatically: false,
                HasTray: false,
                Tray: TmplTrayInternet::default(),
                IsGw: true,
                Gw: row.clone(),
                HasNatAnchor: false,
                ExportsNatAnchor: false,
                NatAnchor: String::new(),
                GwAddressPrefixes: Vec::new(),
            });
            gw_vpcs.push(row);
        }
        vpcs.sort_by_key(|vpc| vpc.L3VNI);
    }
    let has_nat = !tray_internet_links.is_empty() || gw_vpcs.iter().any(|gw| gw.HasPublicIps);

    let params = TmplNvue {
        HasBgpLeafSessionPassword: conf.bgp_leaf_session_password.is_some(),
        BgpLeafSessionPassword: conf.bgp_leaf_session_password.unwrap_or_default(),
        HasGwSlotRoutes: gw_vpcs.iter().any(|gw| gw.HasRoutes),
        GwVpcs: gw_vpcs,
        HasNat: has_nat,
        HasNonGwVpcs: has_non_gw_vpcs,
        HasTrayInternet: !tray_internet_links.is_empty(),
        TrayInternetLinks: tray_internet_links,
        TrayEvpnDropPrefixes: tray_evpn_drop_prefixes,
        UseAdminNetwork: conf.use_admin_network,
        LoopbackIP: conf.loopback_ip.to_string(),
        HasLoopbackIpv6: conf.loopback_ip_v6.is_some(),
        LoopbackIpv6: conf
            .loopback_ip_v6
            .map(|ip| ip.to_string())
            .unwrap_or_default(),
        HasSiteGlobalVpcVni: conf.site_global_vpc_vni.is_some(),
        SiteGlobalVpcVni: conf.site_global_vpc_vni.unwrap_or_default(),
        HasAnyVpcTenantHostLeakToUnderlay: !tenant_host_routes_to_underlay.is_empty(),
        TenantHostRoutesToUnderlay: tenant_host_routes_to_underlay,
        HasAnyVpcTenantHostLeakToUnderlayIpv6: !tenant_host_routes_to_underlay_ipv6.is_empty(),
        TenantHostRoutesToUnderlayIpv6: tenant_host_routes_to_underlay_ipv6,
        HasAnyVpcVrfLoopback: has_any_vpc_vrf_loopback,
        ASN: conf.asn,
        DPUHostname: conf.dpu_hostname,
        SearchDomain: conf.dpu_search_domain,
        Uplinks: conf.uplinks.clone(),
        RouteServers: conf.route_servers.iter().map(|ip| ip.to_string()).collect(),
        DHCPServers: conf.dhcp_servers.iter().map(|ip| ip.to_string()).collect(),
        AnycastSitePrefixes: anycast_ipv4,
        AnycastSitePrefixesIpv6: anycast_ipv6,
        HasSiteFabricPrefixes: !site_fabric_prefixes.is_empty(),
        SiteFabricPrefixes: site_fabric_prefixes,
        HasSiteFabricNullRoutes: !site_fabric_null_routes.is_empty(),
        SiteFabricNullRoutes: site_fabric_null_routes,
        HasSiteFabricNullRoutesIpv6: !site_fabric_null_routes_ipv6.is_empty(),
        SiteFabricNullRoutesIpv6: site_fabric_null_routes_ipv6,
        HasDenyPrefixes: !deny_ipv4.is_empty(),
        DenyPrefixes: deny_ipv4,
        HasDenyPrefixesIpv6: !deny_ipv6.is_empty(),
        DenyPrefixesIpv6: deny_ipv6,
        HasGlobalInterfaceAcls: has_global_interface_acls,
        VpcIsolationRouteDistance: FNN_VPC_ISOLATION_ROUTE_DISTANCE,
        StatefulAclsEnabled: conf.stateful_acls_enabled,
        Ipv6StatefulAclsEnabled: ipv6_stateful_acls_enabled,
        HasIpv6RouterAdvertisements: has_ipv6_router_advertisements,
        HasAdminIpv6OverlayContainment: has_admin_ipv6_overlay_containment,
        UseVpcIsolation: conf.use_vpc_isolation,
        HasIpv4IngressSecurityPolicyOverrideRules: !ingress_ipv4_override_rules.is_empty(),
        HasIpv4EgressSecurityPolicyOverrideRules: !egress_ipv4_override_rules.is_empty(),
        HasIpv6IngressSecurityPolicyOverrideRules: !ingress_ipv6_override_rules.is_empty(),
        HasIpv6EgressSecurityPolicyOverrideRules: !egress_ipv6_override_rules.is_empty(),
        Ipv4IngressNetworkSecurityPolicyOverrideRules: ingress_ipv4_override_rules,
        Ipv4EgressNetworkSecurityPolicyOverrideRules: egress_ipv4_override_rules,
        Ipv6IngressNetworkSecurityPolicyOverrideRules: ingress_ipv6_override_rules,
        Ipv6EgressNetworkSecurityPolicyOverrideRules: egress_ipv6_override_rules,
        HbnVersion: conf.hbn_version,
        Tenant: TmplComputeTenant {
            RoutingProfile: deprecated_tenant_routing_profile,
            Vpcs: vpcs,
            VpcIsolationPrefixes: vpc_isolation_prefixes,
            VrfName: conf.ct_vrf_name,
            L3VNI: conf.ct_l3_vni.unwrap_or_default().to_string(),
            PortConfigs: port_configs,
            HasHostASN: conf.tenant_host_asn.is_some(),
            HostASN: conf.tenant_host_asn.unwrap_or_default(),
            // Keep legacy tenant-wide HostInterfaces for pre-FNN templates; new templates should use PortConfigs.
            HostInterfaces: host_interfaces,
            NetworkSecurityGroups: network_security_groups,
            HasNetworkSecurityGroup: has_network_security_group,
            HasIpv4IngressSecurityGroupRules: !merged_ingress_ipv4_nsg_rules.is_empty(),
            HasIpv4EgressSecurityGroupRules: !merged_egress_ipv4_nsg_rules.is_empty(),
            HasIpv6IngressSecurityGroupRules: !merged_ingress_ipv6_nsg_rules.is_empty(),
            HasIpv6EgressSecurityGroupRules: !merged_egress_ipv6_nsg_rules.is_empty(),
            IngressNetworkSecurityGroupRulesIpv4: merged_ingress_ipv4_nsg_rules,
            EgressNetworkSecurityGroupRulesIpv4: merged_egress_ipv4_nsg_rules,
            IngressNetworkSecurityGroupRulesIpv6: merged_ingress_ipv6_nsg_rules,
            EgressNetworkSecurityGroupRulesIpv6: merged_egress_ipv6_nsg_rules,
            HasVpcPeerPrefixes: !vpc_peer_prefixes.is_empty(),
            VpcPeerPrefixes: vpc_peer_prefixes,
            HasVpcPeerPrefixesIpv6: !vpc_peer_prefixes_ipv6.is_empty(),
            VpcPeerPrefixesIpv6: vpc_peer_prefixes_ipv6,
            HasVpcPeerVnis: !vpc_peer_vnis.is_empty(),
            VpcPeerVnis: vpc_peer_vnis,
        },
        // XXX: Unused placeholders for later.
        IsStorageClient: false,                   // XXX (Classic, L3)
        StorageDpuIP: "127.9.9.9".to_string(),    // XXX (Classic, L3)
        l3vnistorageVLAN: "vlan1337".to_string(), // XXX (Classic, L3)
        StorageL3VNI: 0,                          // XXX (Classic, L3)
        StorageLoopback: "127.8.8.8".to_string(), // XXX (Classic, L3)
        DPUstorageprefix: "127.7.7.7/32".to_string(),
        IncludeBridge: include_bridge,
        IsDpuOs: is_dpu_os,
        FmdsIpv6Gateway: conf
            .fmds_ipv6_gateway
            .map(|gateway| gateway.to_string())
            .unwrap_or_default(),
        FmdsIpv6Prefix: conf
            .fmds_ipv6_gateway
            .map(|gateway| format!("{}/{}", gateway.network(), gateway.prefix()))
            .unwrap_or_default(),
    };

    gtmpl::template(template, params).map_err(|e| {
        println!("ERR filling template: {e}",);
        e.into()
    })
}

/// Rejects NSGs above the renderer's expanded-rule limit so fetch admission and rendering accept
/// the same policy size without allocating expanded rules during validation.
pub(super) fn validate_network_security_group_rule_count(
    rules: &[NetworkSecurityGroupRule],
) -> eyre::Result<()> {
    let mut total_rule_count: usize = 0;

    for rule in rules.iter() {
        // Calculate and accumulate what the number of rules
        // would be after expansion so we can cut things off
        // and err if we got a bad payload that could risk
        // the DPU itself.
        total_rule_count = match total_rule_count.overflowing_add(
            rule.src_prefixes
                .len()
                .saturating_mul(rule.dst_prefixes.len())
                .saturating_mul(
                    (rule
                        .src_port_end
                        .unwrap_or_default()
                        .saturating_sub(rule.src_port_start.unwrap_or_default())
                        + 1) as usize,
                )
                .saturating_mul(
                    (rule
                        .dst_port_end
                        .unwrap_or_default()
                        .saturating_sub(rule.dst_port_start.unwrap_or_default())
                        + 1) as usize,
                ),
        ) {
            (_, true) => {
                return Err(eyre::eyre!(
                    "supplied network security group rule count exceeds limit of {}",
                    NETWORK_SECURITY_GROUP_RULE_COUNT_MAX
                ));
            }
            (v, false) => v,
        };

        if total_rule_count > NETWORK_SECURITY_GROUP_RULE_COUNT_MAX {
            return Err(eyre::eyre!(
                "supplied network security group rule count exceeds limit of {}",
                NETWORK_SECURITY_GROUP_RULE_COUNT_MAX
            ));
        }
    }

    Ok(())
}

/// Prepares a set of network security groups rules for template use.
/// In the process, it expands the rules and evaluates whether they
/// exceed predefined limits.
///
/// * `rules` - A list of network security group rules
#[allow(clippy::type_complexity)]
fn prepare_network_security_group_rules(
    rules: Vec<NetworkSecurityGroupRule>,
) -> Result<
    (
        Vec<TmplNetworkSecurityGroupRule>,
        Vec<TmplNetworkSecurityGroupRule>,
        Vec<TmplNetworkSecurityGroupRule>,
        Vec<TmplNetworkSecurityGroupRule>,
    ),
    eyre::Error,
> {
    validate_network_security_group_rule_count(&rules)?;

    let mut ingress_ipv4_rules: Vec<&NetworkSecurityGroupRule> = vec![];
    let mut egress_ipv4_rules: Vec<&NetworkSecurityGroupRule> = vec![];
    let mut ingress_ipv6_rules: Vec<&NetworkSecurityGroupRule> = vec![];
    let mut egress_ipv6_rules: Vec<&NetworkSecurityGroupRule> = vec![];

    for rule in rules.iter() {
        match (rule.ingress, rule.ipv6) {
            (true, false) => ingress_ipv4_rules.push(rule),
            (false, false) => egress_ipv4_rules.push(rule),
            (true, true) => ingress_ipv6_rules.push(rule),
            (false, true) => egress_ipv6_rules.push(rule),
        }
    }

    // Order the rules by priority
    ingress_ipv4_rules.sort_by_key(|nsg| nsg.priority);
    egress_ipv4_rules.sort_by_key(|nsg| nsg.priority);
    ingress_ipv6_rules.sort_by_key(|nsg| nsg.priority);
    egress_ipv6_rules.sort_by_key(|nsg| nsg.priority);

    Ok((
        expand_network_security_group_rules(ingress_ipv4_rules),
        expand_network_security_group_rules(egress_ipv4_rules),
        expand_network_security_group_rules(ingress_ipv6_rules),
        expand_network_security_group_rules(egress_ipv6_rules),
    ))
}

/// Expands a set of network security group rules.
/// Source and destination port ranges and prefix lists will
/// be expanded to a set of individual rules.
/// A new vector of template-ready expanded network security
/// groups will be returned.
///
/// * `nsgs` - A list of references to network security groups to expand.
fn expand_network_security_group_rules(
    rules: Vec<&NetworkSecurityGroupRule>,
) -> Vec<TmplNetworkSecurityGroupRule> {
    let mut tmpl_rules: Vec<TmplNetworkSecurityGroupRule> = vec![];

    // NVUE config keys rules on priority, meaning no two rules can
    // have the same priority in a given list.
    // NOTE: This implicitly gives us at least one rule limit:
    // If no two rules in a list can have the same priority, and the
    // priority value max in nvue is limited to an unsigned 16-bit value,
    // that u16 max priority number becomes the max number of rules in a
    // given list.

    for rule in rules {
        for src_prefix in &rule.src_prefixes {
            for dst_prefix in &rule.dst_prefixes {
                if let (Some(src_start), Some(src_end)) = (rule.src_port_start, rule.src_port_end) {
                    if let (Some(dst_start), Some(dst_end)) =
                        (rule.dst_port_start, rule.dst_port_end)
                    {
                        for si in src_start..=src_end {
                            for di in dst_start..=dst_end {
                                tmpl_rules.push(TmplNetworkSecurityGroupRule {
                                    Id: rule.id.clone(),
                                    HasSrcPort: true,
                                    SrcPort: si,
                                    HasDstPort: true,
                                    DstPort: di,
                                    CanMatchAnyProtocol: rule.can_match_any_protocol,
                                    CanBeStateful: rule.can_be_stateful,
                                    Protocol: rule.protocol.clone(),
                                    Action: rule.action.clone(),
                                    SrcPrefix: src_prefix.clone(),
                                    DstPrefix: dst_prefix.clone(),
                                    OriginalPriority: rule.priority,
                                    Priority: tmpl_rules.len() as u32
                                        + NETWORK_SECURITY_GROUP_RULE_PRIORITY_START,
                                });
                            }
                        }
                    } else {
                        for si in src_start..=src_end {
                            tmpl_rules.push(TmplNetworkSecurityGroupRule {
                                Id: rule.id.clone(),
                                HasSrcPort: true,
                                SrcPort: si,
                                HasDstPort: false,
                                DstPort: 0,
                                CanMatchAnyProtocol: rule.can_match_any_protocol,
                                CanBeStateful: rule.can_be_stateful,
                                Protocol: rule.protocol.clone(),
                                Action: rule.action.clone(),
                                SrcPrefix: src_prefix.clone(),
                                DstPrefix: dst_prefix.clone(),
                                OriginalPriority: rule.priority,
                                Priority: tmpl_rules.len() as u32
                                    + NETWORK_SECURITY_GROUP_RULE_PRIORITY_START,
                            });
                        }
                    }
                } else if let (Some(dst_start), Some(dst_end)) =
                    (rule.dst_port_start, rule.dst_port_end)
                {
                    for di in dst_start..=dst_end {
                        tmpl_rules.push(TmplNetworkSecurityGroupRule {
                            Id: rule.id.clone(),
                            HasSrcPort: false,
                            SrcPort: 0,
                            HasDstPort: true,
                            DstPort: di,
                            CanMatchAnyProtocol: rule.can_match_any_protocol,
                            CanBeStateful: rule.can_be_stateful,
                            Protocol: rule.protocol.clone(),
                            Action: rule.action.clone(),
                            SrcPrefix: src_prefix.clone(),
                            DstPrefix: dst_prefix.clone(),
                            OriginalPriority: rule.priority,
                            Priority: tmpl_rules.len() as u32
                                + NETWORK_SECURITY_GROUP_RULE_PRIORITY_START,
                        });
                    }
                } else {
                    tmpl_rules.push(TmplNetworkSecurityGroupRule {
                        Id: rule.id.clone(),
                        HasSrcPort: false,
                        SrcPort: 0,
                        HasDstPort: false,
                        DstPort: 0,
                        CanMatchAnyProtocol: rule.can_match_any_protocol,
                        CanBeStateful: rule.can_be_stateful,
                        Protocol: rule.protocol.clone(),
                        Action: rule.action.clone(),
                        SrcPrefix: src_prefix.clone(),
                        DstPrefix: dst_prefix.clone(),
                        OriginalPriority: rule.priority,
                        Priority: tmpl_rules.len() as u32
                            + NETWORK_SECURITY_GROUP_RULE_PRIORITY_START,
                    });
                }
            }
        }
    }

    tmpl_rules
}

// Add a hack to completely overwrite the cl-platform check. New hardware has decided to change a
// value in sys_vendor, and this causes the cl-platform script to fail and not detect the vendor
// which causes nvued to fail as well.
pub async fn hack_platform_config_for_nvue() -> eyre::Result<()> {
    let container_id = super::hbn::get_hbn_container_id().await?;

    let stdout = super::hbn::run_in_container(&container_id, &["platform-detect"], true).await?;

    // the bug in new hardware causes the previous command to emit nothing, so if it is not emitting
    // anything, assume the hack needs to be applied.
    if stdout.is_empty() {
        let stdout = super::hbn::run_in_container(
            &container_id,
            &[
                "bash",
                "-c",
                "echo echo -n mlnx,bluefield > /usr/lib/cumulus/cl-platform", // yes, thats two echo on purpose
            ],
            true,
        )
        .await?;
        if !stdout.is_empty() {
            tracing::info!("config hack to replace platform: {stdout}");
        }
    }

    Ok(())
}

// Apply the config at `config_path`.
//
// Returns true if we performed `nv config apply`, false when pending config matched
// applied config and was detached without applying.
pub async fn apply(hbn_root: &Path, config_path: &super::FPath) -> eyre::Result<bool> {
    match run_apply(hbn_root, &config_path.0).await {
        Ok(applied) => {
            config_path.del("BAK");
            Ok(applied)
        }
        Err(err) => {
            tracing::error!(
                error = %err,
                error_chain = format!("{err:#}").replace('\n', "; "),
                "NVUE post command failed"
            );

            // If the config apply failed, we won't be using it, so move it out
            // of the way to an .error file for others to enjoy (while attempting
            // to remove any previous .error file in the process).
            let path_error = config_path.with_ext("error");
            if path_error.exists()
                && let Err(e) = fs::remove_file(&path_error)
            {
                tracing::warn!(
                    error_file_path = %path_error.display(),
                    error = %e,
                    "Failed to remove previous error file"
                );
            }

            if let Err(err) = fs::rename(config_path, &path_error) {
                eyre::bail!(
                    "rename {config_path} to {} on error: {err:#}",
                    path_error.display()
                );
            }
            // .. and copy the old one back.
            // This also ensures that we retry writing the config on subsequent runs.
            let path_bak = config_path.backup();
            if path_bak.exists()
                && let Err(err) = fs::rename(&path_bak, config_path)
            {
                eyre::bail!(
                    "rename {} to {config_path}, reverting on error: {err:#}",
                    path_bak.display(),
                );
            }

            Err(err)
        }
    }
}

// Ask NVUE to use the config at `path`
async fn run_apply(hbn_root: &Path, path: &Path) -> eyre::Result<bool> {
    let mut in_container_path = path
        .strip_prefix(hbn_root)
        .wrap_err("stripping hbn_root prefix from path to make in-container path")?
        .to_path_buf();
    // If hbn_root ends with "/", the stripped path will have it removed from start. Add back.
    if !in_container_path.has_root() {
        in_container_path = Path::new("/").join(in_container_path);
    }
    let container_id = super::hbn::get_hbn_container_id().await?;

    // Set this config as the pending one. This is where we'd get yaml parse errors and
    // other validation errors. Stores the pending config internally somewhere.
    let stdout = super::hbn::run_in_container(
        &container_id,
        &[
            "nv",
            "config",
            "replace",
            &in_container_path.to_string_lossy(),
        ],
        true,
    )
    .await?;
    if !stdout.is_empty() {
        tracing::info!("nv config replace: {stdout}");
    }

    // Compare pending to applied config at NVUE layer.
    // This avoids no-op apply cycles when textual YAML ordering changes but
    // semantic config does not.
    //
    // BUG: It seems like under some conditions (which I don't really
    // understand) this diff can return some output, but then the subsequent
    // `nv config apply` will warn about "config apply executed with no config
    // diff". This can result in needless PostConfigCheckWait health alerts, so
    // we're working around this by avoiding even calling this code if we see
    // unchanged config versions in the main loop. -drew
    let stdout =
        super::hbn::run_in_container(&container_id, &["nv", "config", "diff"], true).await?;
    if stdout.is_empty() {
        let stdout =
            super::hbn::run_in_container(&container_id, &["nv", "config", "detach"], true).await?;
        if !stdout.is_empty() {
            tracing::info!("nv config detach: {stdout}");
        }
        return Ok(false);
    }
    let config_diff_stdout = stdout;

    // Apply the pending config.
    //
    // - Writes:
    //   . /etc/frr/frr.conf
    //   . /etc/network/interfaces
    //   . /etc/frr/daemons
    //   . /etc/supervisor/conf.d/isc-dhcp-relay-default
    //   . and others (acls, nginx, ...)
    // - Restarts necessary services.
    // - Log is in /var/lib/hbn/var/lib/nvue/config/apply_log.txt
    // Once this returns networking should be ready to use.
    let stdout =
        super::hbn::run_in_container(&container_id, &["nv", "config", "apply", "-y"], true).await?;
    if !stdout.is_empty() {
        tracing::info!("nv config apply: {stdout}");
        // We're logging this just to see what was in there, in case it can help
        // explain the "config apply executed with no config diff" message.
        tracing::info!("nv config diff: {config_diff_stdout}");
    }

    // Restart nl2doca
    // This is a workaround for a bug in versions of HBN 3.2.0 and older that
    // will sometimes lead to loss of connectivity when switch over to an L3 evpn overlay.
    let stdout = super::hbn::run_in_container(
        &container_id,
        &["supervisorctl", "restart", "nl2doca"],
        false,
    )
    .await?;
    if !stdout.is_empty() {
        tracing::info!("nl2doca restart: {stdout}");
    }

    Ok(true)
}

/// vni_to_svimac takes an VNI (which is a 24 bit integer whose range
/// is 0-16777215), pads it with zeroes (so its 12 characters long), and
/// then turns it into a MAC address for the purpose of having a consistent
/// SVI MAC address value for all DPUs in a given VPC.
///
/// e.g, an L2VNI of 1637817 would result in an SviMAC of 00:00:01:63:78:17
/// for all DPUs in the VPC.
fn vni_to_svi_mac(vni: u32) -> eyre::Result<MacAddress> {
    sanitized_mac(&format!("{vni:012}"))
}

#[derive(Clone, Deserialize, Debug, PartialEq)]
pub struct RouteTargetConfig {
    pub asn: u32,
    pub vni: u32,
}

/// Converts a routing profile while validating conditional exports before NVUE publication.
impl TryFrom<&RoutingProfile> for TmplRoutingProfile {
    type Error = eyre::Report;

    /// Validates conditional rules and prepares their ordered NVUE actions.
    fn try_from(profile: &RoutingProfile) -> Result<Self, Self::Error> {
        PrefixRouteTargetConfig::validate_entries(&profile.route_targets_on_exports_by_prefix)?;
        let mut conditional_ipv4 = BTreeMap::<_, BTreeSet<_>>::new();
        let mut conditional_ipv6 = BTreeMap::<_, BTreeSet<_>>::new();
        for entry in &profile.route_targets_on_exports_by_prefix {
            let maximum = entry.validate()?;
            let prefix = entry.prefix.trunc();
            let rules = if prefix.addr().is_ipv4() {
                &mut conditional_ipv4
            } else {
                &mut conditional_ipv6
            };
            // Group concrete targets and keep one copy of each canonical match for the prefix list.
            for target in &entry.route_targets {
                target.validate()?;
                rules
                    .entry((target.asn, target.vni))
                    .or_default()
                    .insert((prefix, maximum));
            }
        }
        // Order targets and prefix matches independently of input order to keep NVUE rule numbers stable.
        let [conditional_ipv4, conditional_ipv6] =
            [conditional_ipv4, conditional_ipv6].map(|rules| {
                rules
                    .into_iter()
                    .enumerate()
                    .map(|(index, ((asn, vni), prefixes))| TmplPrefixRouteTarget {
                        Index: (index + 1).to_string(),
                        RouteTarget: TmplRouteTargetConfig { ASN: asn, VNI: vni },
                        Prefixes: prefixes
                            .into_iter()
                            .enumerate()
                            .map(|(index, (prefix, maximum))| TmplExportPrefixMatch {
                                Index: (index + 1).to_string(),
                                Prefix: prefix.to_string(),
                                Exact: maximum == u32::from(prefix.prefix_len()),
                                MaxPrefixLength: maximum,
                            })
                            .collect(),
                    })
                    .collect::<Vec<_>>()
            });
        // Split mixed-family prefix lists before passing them to the template.
        let (v4leaks, v6leaks) =
            split_prefixes_by_family(&profile.accepted_leaks_from_underlay, None, 1);
        let (v4allowed_anycast, v6allowed_anycast) =
            split_prefixes_by_family(&profile.allowed_anycast_prefixes, None, 1);
        let has_leaks_from_underlay_ipv4 =
            profile.leak_default_route_from_underlay || !v4leaks.is_empty();
        let has_leaks_from_underlay_ipv6 =
            profile.leak_default_route_from_underlay || !v6leaks.is_empty();

        Ok(TmplRoutingProfile {
            RouteTargetsOnExportsByPrefixIpv4: conditional_ipv4,
            RouteTargetsOnExportsByPrefixIpv6: conditional_ipv6,
            TenantLeakCommunitiesAccepted: profile.tenant_leak_communities_accepted,
            LeakDefaultRouteFromUnderlay: profile.leak_default_route_from_underlay,
            LeakTenantHostRoutesToUnderlay: profile.leak_tenant_host_routes_to_underlay,
            HasLeaksFromUnderlayIpv4: has_leaks_from_underlay_ipv4,
            HasLeaksFromUnderlayIpv6: has_leaks_from_underlay_ipv6,
            AcceptedLeaksFromUnderlayIpv4: v4leaks,
            AcceptedLeaksFromUnderlayIpv6: v6leaks,
            HasAllowedAnycastPrefixesIpv4: !v4allowed_anycast.is_empty(),
            HasAllowedAnycastPrefixesIpv6: !v6allowed_anycast.is_empty(),
            AllowedAnycastPrefixesIpv4: v4allowed_anycast,
            AllowedAnycastPrefixesIpv6: v6allowed_anycast,
            RouteTargetImports: profile
                .route_target_imports
                .iter()
                .map(|rt| TmplRouteTargetConfig {
                    ASN: rt.asn,
                    VNI: rt.vni,
                })
                .collect(),
            RouteTargetsOnExports: profile
                .route_targets_on_exports
                .iter()
                .map(|rt| TmplRouteTargetConfig {
                    ASN: rt.asn,
                    VNI: rt.vni,
                })
                .collect(),
        })
    }
}

// What we need to configure NVUE
pub struct NvueConfig {
    pub is_fnn: bool,
    pub is_dpu_os: bool,
    /// In containerized mode, the vlan ID of the pf0hpf-facing SVI that should
    /// carry 169.254.169.253/30 as the FMDS gateway address.
    pub fmds_gateway_vlan: Option<u16>,
    /// Optional local FMDS IPv6 peer, resolved from the agent's configured
    /// endpoint. `None` preserves IPv4-only gateway and export configuration.
    pub fmds_ipv6_gateway: Option<Ipv6Network>,
    pub vpc_virtualization_type: VpcVirtualizationType,
    pub use_admin_network: bool,
    pub tenancy_enabled: bool,
    pub loopback_ip: IpAddr,
    pub loopback_ip_v6: Option<Ipv6Addr>,
    pub asn: u32,
    pub datacenter_asn: u32,
    pub site_global_vpc_vni: Option<u32>,
    pub common_internal_route_target: Option<RouteTargetConfig>,
    pub additional_route_target_imports: Vec<RouteTargetConfig>,
    pub bgp_leaf_session_password: Option<String>,

    pub dpu_hostname: String,
    pub dpu_search_domain: String,
    pub hbn_version: Option<String>,
    pub uplinks: Vec<String>,
    pub route_servers: Vec<IpAddr>,
    pub dhcp_servers: Vec<IpAddr>,
    pub l3_domains: Vec<L3Domain>,
    pub deny_prefixes: Vec<String>,
    pub site_fabric_prefixes: Vec<String>,
    pub anycast_site_prefixes: Vec<String>,
    pub tenant_host_asn: Option<u32>,
    pub use_vpc_isolation: bool,
    pub stateful_acls_enabled: bool,

    pub network_security_groups: Vec<NetworkSecurityGroup>,

    pub network_security_policy_override_rules: Vec<NetworkSecurityGroupRule>,

    // Currently we have a single tenant, hence the single ct_ prefix.
    // Later this will be Vec<ComputeTenant>.

    // ct_vrf_name is the VRF name. This value needs to be 15 characters
    // or less, somehow derived from the VPC, and is the same for all
    // DPUs in a VPC. To achieve this, we currently take the L3VNI of the
    // VPC, and assign this as "vrf_<l3vni>". This ensures we keep the
    // character count below 15, and by using the L3VNI, we're able to
    // directly correlate that back to the VPC.
    pub ct_vrf_name: String,
    pub ct_l3_vni: Option<u32>,
    pub ct_vrf_loopback: String,
    pub ct_port_configs: Vec<PortConfig>,
    pub ct_access_vlans: Vec<VlanConfig>,
    pub ct_routing_profile: Option<RoutingProfile>,

    /// In tray placement, the DPU's links toward the leaf's internet VRF, one per VPC of its
    /// instance with a public IP.
    pub tray_internet_links: Vec<TrayInternetLink>,

    /// On a GW DPU, the VPCs it carries.
    pub gw_vpcs: Vec<GwVpc>,

    /// At a site with GW DPUs, the NAT anchor of each VPC of the DPU's instance.
    pub nat_anchors: Vec<VpcNatAnchor>,
}

/// One VPC a GW DPU carries: the VPC's routing instance, with no host port, and its internet slot
/// toward the border. The instance imports the VPC's own route target and exports under the GW
/// route target only, so a peered VPC, which imports the own target, learns nothing from it.
#[derive(Clone, Debug, PartialEq)]
pub struct GwVpc {
    /// The VPC's L3 VNI.
    pub vni: u32,
    /// The VLAN of the L3 VNI, fixed by Core so that adding a VPC never moves another VPC's.
    pub l3vni_vlan: u16,
    pub gw_route_target: RouteTargetConfig,
    pub internet_slot: GwInternetSlot,
    pub public_ips: Vec<PublicIpNat>,
    /// How many times this DPU prepends its own ASN on the slot routes it exports and on what it
    /// announces to the border. 0 on the VPC's preferred GW DPU.
    pub standby_prepend: u32,
    /// The address the VPC's tray DPUs originate. Each public /32 is a static route through it,
    /// so the border hears the address only while a tray DPU of the VPC is reachable.
    pub nat_anchor: Option<Ipv4Addr>,
}

/// The sub-interface of a GW VPC toward the border, with an eBGP session to the border on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GwInternetSlot {
    pub uplink: String,
    pub vlan_id: u16,
    /// The DPU's address on the slot.
    pub address: Ipv4Network,
    /// The border's address on the slot.
    pub gateway: Ipv4Addr,
    pub border_asn: u32,
    /// The only routes accepted from the border, each matched exactly.
    pub routes: Vec<Ipv4Network>,
}

/// On a tray DPU, the NAT anchor of one VPC. The DPU drops the anchor and each GW address in the
/// VPC's VRF, and exports the anchor into EVPN while the VPC has a GW address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VpcNatAnchor {
    /// The VPC's L3 VNI.
    pub vni: u32,
    pub anchor: Ipv4Addr,
    /// The VPC's addresses that its GW DPUs translate.
    pub gw_addresses: Vec<Ipv4Addr>,
}

/// A tray DPU's link toward the leaf's internet VRF for one VPC: a sub-interface of the uplink in
/// the VPC's VRF, an eBGP session to the leaf that hears only a default and announces only the
/// public /32s, and the 1:1 translation of the instance's public IPs on that sub-interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayInternetLink {
    /// The VPC's L3 VNI.
    pub vni: u32,
    pub uplink: String,
    pub vlan_id: u16,
    /// The DPU's address on the /31.
    pub address: Ipv4Network,
    /// The leaf's address on the /31.
    pub gateway: Ipv4Addr,
    pub peer_asn: u32,
    pub public_ips: Vec<PublicIpNat>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicIpNat {
    pub public_address: Ipv4Addr,
    pub private_address: Ipv4Addr,
}

impl RouteTargetConfig {
    /// Rejects concrete targets that cannot fit either ASN-specific BGP encoding.
    pub(crate) fn validate(&self) -> eyre::Result<()> {
        eyre::ensure!(
            self.asn <= u16::MAX as u32 || self.vni <= u16::MAX as u32,
            "route target ASN {} and local administrator {} cannot both exceed 65535",
            self.asn,
            self.vni,
        );
        Ok(())
    }
}

/// Uses the shared prefix contract with the concrete targets required by NVUE.
pub type PrefixRouteTargetConfig =
    carbide_network::virtualization::PrefixRouteTargetConfig<RouteTargetConfig>;

#[derive(Clone, Deserialize, Debug, PartialEq)]
pub struct RoutingProfile {
    pub leak_default_route_from_underlay: bool,
    pub leak_tenant_host_routes_to_underlay: bool,
    pub route_target_imports: Vec<RouteTargetConfig>,
    pub route_targets_on_exports: Vec<RouteTargetConfig>,
    /// Adds concrete targets to every matching export; omission preserves existing behavior.
    #[serde(default)]
    pub route_targets_on_exports_by_prefix: Vec<PrefixRouteTargetConfig>,
    pub tenant_leak_communities_accepted: bool,
    pub accepted_leaks_from_underlay: Vec<String>,
    #[serde(default)]
    pub allowed_anycast_prefixes: Vec<String>,
}

#[derive(Clone, Deserialize, Debug, PartialEq)]
pub struct InterfaceRoutingProfile {
    pub allowed_anycast_prefixes: Vec<String>,
}

#[derive(Clone, Deserialize, Debug)]
pub struct NetworkSecurityGroup {
    pub id: String,
    pub stateful_egress: bool,
    pub rules: Vec<NetworkSecurityGroupRule>,
}

#[derive(Clone, Deserialize, Debug)]
pub struct NetworkSecurityGroupRule {
    pub id: String,
    pub ingress: bool,
    pub ipv6: bool,
    pub priority: u32,
    pub src_port_start: Option<u32>,
    pub src_port_end: Option<u32>,
    pub dst_port_start: Option<u32>,
    pub dst_port_end: Option<u32>,
    pub can_match_any_protocol: bool,
    pub can_be_stateful: bool,
    pub protocol: String,
    pub action: String,
    pub src_prefixes: Vec<String>,
    pub dst_prefixes: Vec<String>,
}

impl TryFrom<&rpc::ResolvedNetworkSecurityGroupRule> for NetworkSecurityGroupRule {
    type Error = eyre::Error;

    fn try_from(
        resolved_rule: &rpc::ResolvedNetworkSecurityGroupRule,
    ) -> Result<Self, Self::Error> {
        let Some(ref rule) = resolved_rule.rule else {
            return Err(eyre::eyre!("BUG: attempting to convert empty NSG rule"));
        };

        Ok(NetworkSecurityGroupRule {
            id: rule.id.clone().unwrap_or_default(),
            ingress: rule.direction()
                == rpc::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress,
            can_match_any_protocol: rule.protocol()
                == rpc::NetworkSecurityGroupRuleProtocol::NsgRuleProtoAny,
            // We'll only automatically handle stateful tracking for egress rules
            // that specify TCP/UDP, a dst port, and NO src port because it becomes
            // extremely difficult for users to get rule combinations for common
            // use-cases if the stateful option isn't narrowly implemented.
            // ICMP is _technically_ documented as valid for stateful tracking,
            // but it's not throroughly tested/validated, and the user would have
            // no way to achieve non-stateful ICMP if stateful is enabled for the
            // NSG, so it's being left out.
            can_be_stateful: rule.direction()
                == rpc::NetworkSecurityGroupRuleDirection::NsgRuleDirectionEgress
                && matches!(
                    rule.protocol(),
                    rpc::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp
                        | rpc::NetworkSecurityGroupRuleProtocol::NsgRuleProtoUdp
                )
                && rule.dst_port_start.is_some()
                && rule.src_port_start.is_none(),
            ipv6: rule.ipv6,
            priority: rule.priority,
            src_port_start: rule.src_port_start,
            src_port_end: rule.src_port_end,
            dst_port_start: rule.dst_port_start,
            dst_port_end: rule.dst_port_end,
            protocol: rpc::NetworkSecurityGroupRuleProtocol::to_string_from_enum_i32(
                rule.protocol,
            )?
            .to_lowercase(),
            action: rpc::NetworkSecurityGroupRuleAction::to_string_from_enum_i32(rule.action)?
                .to_lowercase(),
            src_prefixes: resolved_rule.src_prefixes.clone(),
            dst_prefixes: resolved_rule.dst_prefixes.clone(),
        })
    }
}

pub struct VlanConfig {
    pub vlan_id: u32,
    pub network: String,
    pub ip: String,
    pub ipv6_vlan_config: Option<Ipv6VlanConfig>,
}

#[derive(Clone, Deserialize, Debug)]
pub struct Ipv6VlanConfig {
    pub network: String,
    pub ip: String,
}

#[derive(Deserialize, Debug)]
pub struct L3Domain {
    pub l3_domain_name: String,
    pub services: Vec<String>,
}

/// Accepts scalar and list gateway CIDRs so `write nvue` can read the former host-port JSON form.
fn deserialize_gateway_cidrs<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum GatewayCidrs {
        One(String),
        Many(Vec<String>),
    }

    Ok(match GatewayCidrs::deserialize(deserializer)? {
        GatewayCidrs::One(address) => vec![address],
        GatewayCidrs::Many(addresses) => addresses,
    })
}

/// IPv6 configuration for a port.
#[derive(Clone, Deserialize, Debug)]
pub struct Ipv6PortConfig {
    /// IPv6 values configured on the DPU in CIDR notation. Routed tenant ports
    /// derive one value from the canonical segment prefix: the first address of a
    /// stateful `/127` linknet (RFC 6164), or the selected `/64` for SLAAC.
    /// Grouped service ports retain every `/127` HBN peer.
    /// Admin L2 uses its containing segment prefix on the VLAN VRR;
    /// routed admin uses the same prefix directly on the PF.
    #[serde(alias = "gateway_cidr", deserialize_with = "deserialize_gateway_cidrs")]
    pub gateway_cidrs: Vec<String>,
    /// SVI IP for L2 segments -- the DPU's gateway address on the VLAN.
    pub svi_ip: Option<String>,
    /// Validated FNN router-advertisement behavior. Routed tenant stateful RA
    /// requires a `/127`, tenant SLAAC requires a `/64`, and admin stateful RA
    /// advertises the containing segment on its VLAN SVI or routed PF.
    #[serde(default)]
    pub router_advertisement: Option<Ipv6RouterAdvertisementConfig>,
}

/// Address-assignment mode advertised to an IPv6 host.
#[derive(Clone, Copy, Deserialize, Debug, PartialEq, Eq)]
pub enum Ipv6RouterAdvertisementMode {
    /// DHCPv6 assigns the address (M=1, O=1, A=0).
    Stateful,
    /// SLAAC assigns the address while DHCPv6 remains options-only (M=0, O=1, A=1).
    Slaac,
}

/// Router-advertisement inputs retained separately from the interface linknet.
#[derive(Clone, Deserialize, Debug)]
pub struct Ipv6RouterAdvertisementConfig {
    /// Routed tenant segment (`/127` for stateful or `/64` for SLAAC), or the
    /// containing admin segment advertised by the stateful VLAN SVI or routed PF.
    pub prefix: String,
    /// Explicit address-assignment mode for this prefix.
    pub mode: Ipv6RouterAdvertisementMode,
    /// Startup-resolved IPv6 DNS servers advertised through RDNSS.
    pub rdnss_servers: Vec<Ipv6Addr>,
}

#[derive(Deserialize, Debug)]
pub struct PortConfig {
    pub interface_name: String,
    pub vlan: u16,
    pub host_ip: String,
    pub host_route: String,
    pub host_ipv6: Option<String>,
    pub host_ipv6_route: Option<String>,
    pub vni: Option<u32>, // In FNN, admin network has both an l2vni and an l3vni
    pub l3_vni: Option<u32>,
    /// DPU-side IPv4 addresses in CIDR notation. An empty list configures no IPv4 addresses.
    /// JSON accepts the `gateway_cidr` alias and scalar strings for existing `write nvue` inputs.
    /// Empty strings are ignored when rendering addresses.
    #[serde(alias = "gateway_cidr", deserialize_with = "deserialize_gateway_cidrs")]
    pub gateway_cidrs: Vec<String>,
    /// Optional IPv6 configuration for interfaces that include IPv6.
    pub ipv6_port_config: Option<Ipv6PortConfig>,
    pub vpc_prefixes: Vec<String>,
    /// Peer prefixes consumed by ETV; FNN peering uses only `vpc_peer_vnis`.
    pub vpc_peer_prefixes: Vec<String>,
    /// Peer VNIs imported as EVPN route targets by FNN.
    pub vpc_peer_vnis: Vec<u32>,
    /// SVI IP for L2 segments -- the DPU's gateway address on the VLAN (IPv4).
    pub svi_ip: Option<String>,
    /// Optional DPU-local VPC VRF loopback as a bare IPv4 or IPv6 address.
    pub tenant_vrf_loopback_ip: Option<String>,
    pub is_l2_segment: bool,
    pub is_phy: bool,
    /// Hidden service ports must not acquire host-only FMDS behavior.
    #[serde(default)]
    pub is_service: bool,
    pub network_security_group_id: Option<String>,
    #[serde(default)]
    pub routing_profile: Option<RoutingProfile>,
    pub interface_routing_profile: Option<InterfaceRoutingProfile>,
}

//
// Go template objects, hence allow(non_snake_case)
//

#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug)]
struct TmplNvue {
    UseAdminNetwork: bool, // akak service network
    HasSiteGlobalVpcVni: bool,
    SiteGlobalVpcVni: u32,
    LoopbackIP: String,
    HasLoopbackIpv6: bool,
    LoopbackIpv6: String,
    /// Does any opted-in VPC have an IPv4 host route to leak to the underlay?
    HasAnyVpcTenantHostLeakToUnderlay: bool,
    /// Indexed IPv4 host routes prepared for the underlay prefix list.
    TenantHostRoutesToUnderlay: Vec<Prefix>,

    /// Does any opted-in VPC have an IPv6 host route to leak to the underlay?
    HasAnyVpcTenantHostLeakToUnderlayIpv6: bool,
    /// Indexed IPv6 host routes prepared for the underlay prefix list.
    TenantHostRoutesToUnderlayIpv6: Vec<Prefix>,

    /// Does any VPC have a VRF loopback?
    HasAnyVpcVrfLoopback: bool,

    ASN: u32,

    DPUHostname: String,  // The first part of the FQDN
    SearchDomain: String, // The rest of the FQDN
    Uplinks: Vec<String>,
    RouteServers: Vec<String>,

    /// Format: IPv4 address of (per tenant) dhcp server
    DHCPServers: Vec<String>, // Previously 'Servers'

    /// Format: CIDR of the infastructure prefixes to block. Origin is carbide-api config file.
    DenyPrefixes: Vec<Prefix>,
    DenyPrefixesIpv6: Vec<Prefix>,

    HasDenyPrefixes: bool,
    HasDenyPrefixesIpv6: bool,
    /// Whether every tenant interface has at least one global ACL policy to attach.
    HasGlobalInterfaceAcls: bool,
    /// Administrative distance for FNN site-fabric null routes.
    VpcIsolationRouteDistance: u8,

    /// Site prefixes rendered as ETV isolation ACL entries.
    SiteFabricPrefixes: Vec<Prefix>,
    HasSiteFabricPrefixes: bool,

    /// Site-fabric null routes rendered in every FNN tenant VRF.
    SiteFabricNullRoutes: Vec<Prefix>,
    SiteFabricNullRoutesIpv6: Vec<Prefix>,
    HasSiteFabricNullRoutes: bool,
    HasSiteFabricNullRoutesIpv6: bool,

    /// Format: CIDR of the site prefixes that tenants are allowed to
    /// from the host to the DPU.
    AnycastSitePrefixes: Vec<Prefix>,
    AnycastSitePrefixesIpv6: Vec<Prefix>,

    // Whether VPC-isolation should be applied.
    UseVpcIsolation: bool,

    HbnVersion: Option<String>,

    /// Whether stateful ACLs are possible and we
    /// should perform any extra config to prepare
    /// for them.
    StatefulAclsEnabled: bool,
    Ipv6StatefulAclsEnabled: bool,

    /// Whether this desired configuration contains validated tenant or admin RA.
    HasIpv6RouterAdvertisements: bool,
    /// Whether a validated admin L2 segment needs directional IPv6 containment.
    HasAdminIpv6OverlayContainment: bool,

    /// Whether there are global policies that should be evaluated
    /// after deny prefixes but before any tenant-defined rules.
    HasIpv4IngressSecurityPolicyOverrideRules: bool,
    HasIpv4EgressSecurityPolicyOverrideRules: bool,
    HasIpv6IngressSecurityPolicyOverrideRules: bool,
    HasIpv6EgressSecurityPolicyOverrideRules: bool,
    Ipv4IngressNetworkSecurityPolicyOverrideRules: Vec<TmplNetworkSecurityGroupRule>,
    Ipv4EgressNetworkSecurityPolicyOverrideRules: Vec<TmplNetworkSecurityGroupRule>,
    Ipv6IngressNetworkSecurityPolicyOverrideRules: Vec<TmplNetworkSecurityGroupRule>,
    Ipv6EgressNetworkSecurityPolicyOverrideRules: Vec<TmplNetworkSecurityGroupRule>,

    /// For when we have more than one tenant
    Tenant: TmplComputeTenant,

    // XXX: These are unused placeholders for later.
    // StorageDpuIP is an interface that should exist on
    // client nodes that are NOT storage targets, so in the
    // case where StorageTarget is false, we would expect
    // there to be a StorageDpuIP.
    IsStorageClient: bool,    // XXX (Classic, L3)
    StorageDpuIP: String,     // XXX (Classic, L3)
    l3vnistorageVLAN: String, // XXX (Classic, L3)
    StorageL3VNI: u32,        // XXX (Classic, L3)
    StorageLoopback: String,  // XXX (Classic, L3)
    DPUstorageprefix: String, // XXX (Classic, L3)
    IncludeBridge: bool,
    IsDpuOs: bool,
    FmdsIpv6Gateway: String,
    FmdsIpv6Prefix: String,

    HasBgpLeafSessionPassword: bool,
    /// A password to use for the BGP session with the
    /// leaf TOR.
    BgpLeafSessionPassword: String,

    HasTrayInternet: bool,
    TrayInternetLinks: Vec<TmplTrayInternet>,
    TrayEvpnDropPrefixes: Vec<Prefix>,

    GwVpcs: Vec<TmplGwVpc>,
    /// A GW VPC takes routes from its border, and `dpu_to_evpn` passes them by their tag.
    HasGwSlotRoutes: bool,
    /// The DPU translates on a tray internet link or a GW slot.
    HasNat: bool,
    /// Some VRF is not a GW VPC. Only those leak into the underlay.
    HasNonGwVpcs: bool,
}

#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug, PartialEq)]
struct TmplRouteTargetConfig {
    ASN: u32,
    VNI: u32,
}

/// Template-ready representation of a network security group rule.
/// Direction (ingress/egress), ipv (4/6), and priority
/// ordering will be grouped and ordered in advance.
/// Priority is still included mostly as a convenience,
/// but we'll also pad the value to a minimum of 100
/// so that there's room for low-priority "system rules"
/// to be inserted if needed.
#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug)]
struct TmplNetworkSecurityGroupRule {
    Id: String,
    HasSrcPort: bool,
    SrcPort: u32,
    HasDstPort: bool,
    DstPort: u32,
    CanMatchAnyProtocol: bool,
    CanBeStateful: bool,
    Protocol: String,
    Action: String,
    SrcPrefix: String,
    DstPrefix: String,
    Priority: u32,
    OriginalPriority: u32,
}

#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug, PartialEq, Default)]
struct TmplRoutingProfile {
    RouteTargetsOnExportsByPrefixIpv4: Vec<TmplPrefixRouteTarget>,
    RouteTargetsOnExportsByPrefixIpv6: Vec<TmplPrefixRouteTarget>,
    LeakTenantHostRoutesToUnderlay: bool,
    LeakDefaultRouteFromUnderlay: bool,
    RouteTargetImports: Vec<TmplRouteTargetConfig>,
    RouteTargetsOnExports: Vec<TmplRouteTargetConfig>,
    TenantLeakCommunitiesAccepted: bool,
    /// Whether there are _any_ leaks from the default
    /// VRF into the tenant VRF being used.
    HasLeaksFromUnderlayIpv4: bool,
    HasLeaksFromUnderlayIpv6: bool,
    AcceptedLeaksFromUnderlayIpv4: Vec<Prefix>,
    AcceptedLeaksFromUnderlayIpv6: Vec<Prefix>,
    HasAllowedAnycastPrefixesIpv4: bool,
    HasAllowedAnycastPrefixesIpv6: bool,
    AllowedAnycastPrefixesIpv4: Vec<Prefix>,
    AllowedAnycastPrefixesIpv6: Vec<Prefix>,
}

/// Carries one continuing RT action and its family-specific prefix-list matches.
#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug, PartialEq)]
struct TmplPrefixRouteTarget {
    Index: String,
    RouteTarget: TmplRouteTargetConfig,
    Prefixes: Vec<TmplExportPrefixMatch>,
}

/// Preserves one canonical prefix and length bound within a grouped RT prefix list.
#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug, PartialEq)]
struct TmplExportPrefixMatch {
    Index: String,
    Prefix: String,
    Exact: bool,
    MaxPrefixLength: u32,
}

#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug, PartialEq, Default)]
struct TmplInterfaceRoutingProfile {
    HasAllowedAnycastPrefixesIpv4: bool,
    HasAllowedAnycastPrefixesIpv6: bool,
    AllowedAnycastPrefixesIpv4: Vec<Prefix>,
    AllowedAnycastPrefixesIpv6: Vec<Prefix>,
}

#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug)]
struct TmplComputeTenant {
    Vpcs: Vec<TmplVpc>,
    PortConfigs: Vec<TmplConfigPort>,
    /// Deduplicated IPv4 prefixes used only by ETV's tenant-wide VPC isolation policies.
    VpcIsolationPrefixes: Vec<Prefix>,
    NetworkSecurityGroups: Vec<TmplNetworkSecurityGroup>,

    // TODO:  Everything thing from here down should remain for pre-FNN purposes,
    //        but they now live in the Vecs above to support multiple VPCs per DPU.
    //
    /// Tenant name/id with a max of 15 chars, because it's also used for the interface name.
    /// Linux is limited to 15 chars for interface names.
    VrfName: String,

    /// L3VNI VPC-specifc VNI, which is globally unique. GNI allocates us
    /// a pool of VNIs to assign as we see fit, so we carve out blocks
    /// per-site, and then manage them via the VPC_VNI (vpc-vni) resource
    /// pool.
    // TODO(chet): Does this need to be a string?
    L3VNI: String,

    HasHostASN: bool,
    /// An ASN allocated for tenants to use
    /// when they peer with the DPU.
    /// If configured, the DPU will expect the host
    /// to peer with this ASN.  If left unset
    /// remote-as external will be used, allowing
    /// any ASN.
    HostASN: u32,

    HostInterfaces: Vec<TmplHostInterfaces>,

    HasVpcPeerPrefixes: bool,
    VpcPeerPrefixes: Vec<Prefix>,
    HasVpcPeerPrefixesIpv6: bool,
    VpcPeerPrefixesIpv6: Vec<Prefix>,

    HasVpcPeerVnis: bool,
    VpcPeerVnis: Vec<TmplVni>,

    RoutingProfile: Option<TmplRoutingProfile>,

    HasNetworkSecurityGroup: bool,
    IngressNetworkSecurityGroupRulesIpv4: Vec<TmplNetworkSecurityGroupRule>,
    IngressNetworkSecurityGroupRulesIpv6: Vec<TmplNetworkSecurityGroupRule>,
    EgressNetworkSecurityGroupRulesIpv4: Vec<TmplNetworkSecurityGroupRule>,
    EgressNetworkSecurityGroupRulesIpv6: Vec<TmplNetworkSecurityGroupRule>,
    HasIpv4IngressSecurityGroupRules: bool,
    HasIpv4EgressSecurityGroupRules: bool,
    HasIpv6IngressSecurityGroupRules: bool,
    HasIpv6EgressSecurityGroupRules: bool,
    // /////////////
}

#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug)]
struct TmplNetworkSecurityGroup {
    Index: u16,
    StatefulEgress: bool,
    IngressNetworkSecurityGroupRulesIpv4: Vec<TmplNetworkSecurityGroupRule>,
    IngressNetworkSecurityGroupRulesIpv6: Vec<TmplNetworkSecurityGroupRule>,
    EgressNetworkSecurityGroupRulesIpv4: Vec<TmplNetworkSecurityGroupRule>,
    EgressNetworkSecurityGroupRulesIpv6: Vec<TmplNetworkSecurityGroupRule>,
}

#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug)]
struct TmplVpc {
    /// Tenant name/id with a max of 15 chars, because it's also used for the interface name.
    /// Linux is limited to 15 chars for interface names.
    VrfName: String,

    /// VPC-specifc VNI, which must be unique within a given site but
    /// not necessarily globally unique.
    L3VNI: u32,

    // VrfLoopback is the tenant loopback IP assigned to each DPU.
    // It was originally expected to be allocated from an interface-specific
    // /30 (as the first IP in the allocation), but it's actually allocated
    // from a dedicated resource-pool as individual host addresses, and
    // FNN point-to-point interfaces get separate /31 or /127 linknets.
    /// Whether this DPU's tenant VRF has a loopback.
    HasVrfLoopback: bool,
    /// DPU-local tenant VRF loopback in /32 or /128 CIDR notation.
    VrfLoopback: String,

    HasNeighbors: bool,
    /// Whether any port has an IPv4 host route, so IPv6-only VRFs omit the BGP network map.
    HasIpv4HostRoutes: bool,
    /// Whether any port has an IPv6 host route, so IPv4-only VRFs omit the BGP network map.
    HasIpv6HostRoutes: bool,
    PortConfigs: Vec<TmplConfigPort>,

    VpcPeerVnis: Vec<TmplVni>,

    RoutingProfile: Option<TmplRoutingProfile>,
    /// Imports from the VPC's own target, authorized peers, profile, and site.
    EvpnRouteTargetImports: Vec<TmplRouteTargetConfig>,
    /// Exports carrying the VPC's own target plus site and profile additions.
    EvpnRouteTargetExports: Vec<TmplRouteTargetConfig>,
    /// Whether to include NVUE's automatic EVPN imports; FNN enables them.
    ImportRouteTargetsAutomatically: bool,

    /// The VRF has a tray internet link.
    HasTray: bool,
    Tray: TmplTrayInternet,

    /// The VRF is a GW VPC of this GW DPU.
    IsGw: bool,
    Gw: TmplGwVpc,

    /// The VRF drops the VPC's NAT anchor.
    HasNatAnchor: bool,
    /// The VRF exports the anchor into EVPN, because the VPC has GW addresses.
    ExportsNatAnchor: bool,
    NatAnchor: String,
    /// The VPC's GW addresses as /32s, each dropped in the VRF.
    GwAddressPrefixes: Vec<Prefix>,
}

#[allow(non_snake_case)]
#[derive(Clone, Debug, Gtmpl)]
struct TmplHostInterfaces {
    ID: u32,
    HostIP: String,
    /// IPv6 host address, when configured.
    HostIPv6: Option<String>,

    // HostRoute in the context of FNN-L3 is the /31 prefix allocation.
    // This used to be populated as the HostIP + "/32", but then with
    // the advent of interface prefix allocations (where ETV is just a /32,
    // and FNN-L3 is a /31), HostRoute became the allocation (which was
    // a drop-in replacement for ETV/Classic environments).
    HostRoute: String,
}

#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug)]
struct TmplConfigPort {
    InterfaceName: String,
    Index: String,
    VlanID: u16,
    HostIP: String,
    HostIPv6: Option<String>,
    HostRoute: String,
    HostIPv6Route: Option<String>,
    HasRoutingProfile: bool,
    RoutingProfile: TmplInterfaceRoutingProfile,

    /// Format: 24bit integer (usable range: 4096 to 16777215).
    /// Empty string if no tenant
    L2VNI: String, // Previously called VNIDevice
    /// DPU-side IPv4 addresses with their prefix lengths.
    IPs: Vec<String>,
    /// DPU-side IPv6 addresses with their prefix lengths.
    IPsIpv6: Vec<String>,
    HasIpv6RouterAdvertisement: bool,
    HasAdminIpv6OverlayContainment: bool,
    Ipv6RouterAdvertisementInterface: String,
    Ipv6RouterAdvertisementPrefix: String,
    Ipv6RouterAdvertisementManagedConfig: bool,
    Ipv6RouterAdvertisementAutoconfig: bool,
    Ipv6RouterLifetimeSecs: u32,
    Ipv6RdnssServers: Vec<String>,
    Ipv6RdnssLifetimeSecs: u32,

    /// IPv4 SVI addresses for symmetrical EVPN. These are plain addresses
    /// without prefix lengths, typically the second usable address in the prefix.
    SviIPs: Vec<String>,
    /// IPv6 SVI addresses for symmetrical EVPN, without prefix lengths.
    SviIPsIpv6: Vec<String>,

    /// VRR, the distributed gateway, needs a manually defined MAC address. This can be overlapping
    /// on the different VTEPs, but it is very convenient to be unique on the same VTEP.
    ///
    /// In other words, this is the same value for all DPUs in a given VPC.
    ///
    /// TO MAKE THIS THE SAME FOR A GIVEN VPC, we take the L2VNI (which is a 24bit integer),
    /// pad it with zeroes so its 12 characters long, and then shove some colons in there.
    ///
    /// For example, for a VPC with an L2VNI of 1683714, the SviMAC would
    /// be configured as 00:00:01:68:37:14.
    ///
    /// Format: 48bit mac address in standard hex notation, e.g: 00:00:00:00:00:10
    SviMAC: String,

    /// The name of the VRF this interface belongs to.
    VrfName: String,

    /// IPv4 VPC prefixes used by ETV's tenant-wide isolation ACL.
    VpcPrefixes: Vec<Prefix>,

    // XXX: all of these added so the L3 template can build, need
    // to really actually wire them up.
    StorageTarget: bool, // XXX (Classic, L3)

    // does this segment support L2?
    IsL2Segment: bool,

    IsPhy: bool,

    HasNetworkSecurityGroup: bool,
    NetworkSecurityGroupIndex: Option<u16>,
    HasFmdsGateway: bool,
}

/// The template row of one link, or `None` when it has no public IP to translate.
fn tray_internet_row(link: &TrayInternetLink, vrf_name: &str) -> Option<TmplTrayInternet> {
    let mut seen = HashSet::new();
    let public_ips: Vec<&PublicIpNat> = link
        .public_ips
        .iter()
        .filter(|nat| seen.insert(nat.public_address))
        .collect();
    if public_ips.is_empty() {
        return None;
    }
    let index = |i: usize| (i + 1).to_string();
    Some(TmplTrayInternet {
        Vni: link.vni,
        VrfName: vrf_name.to_string(),
        Interface: format!("{}.{}", link.uplink, link.vlan_id),
        Uplink: link.uplink.clone(),
        Vlan: link.vlan_id.into(),
        Address: link.address.to_string(),
        LinkPrefix: format!("{}/{}", link.address.network(), link.address.prefix()),
        Gateway: link.gateway.to_string(),
        PeerAs: link.peer_asn,
        PublicIps: public_ips
            .iter()
            .enumerate()
            .map(|(i, nat)| TmplPublicIp {
                Index: index(i),
                PublicAddress: nat.public_address.to_string(),
                PrivateAddress: nat.private_address.to_string(),
            })
            .collect(),
        PublicPrefixes: public_ips
            .iter()
            .enumerate()
            .map(|(i, nat)| Prefix {
                Index: index(i),
                Prefix: format!("{}/32", nat.public_address),
            })
            .collect(),
    })
}

/// What the links add to `DPU_TO_EVPN_DROP_PREFIX_LIST`, all exact: each link's /31 and each
/// public /32. What the leaf sends carries the leaf's AS and `dpu_to_evpn` drops it already.
fn tray_evpn_drop_prefixes(links: &[TmplTrayInternet]) -> Vec<Prefix> {
    let mut seen = HashSet::new();
    links
        .iter()
        .flat_map(|link| {
            std::iter::once(link.LinkPrefix.clone()).chain(
                link.PublicPrefixes
                    .iter()
                    .map(|prefix| prefix.Prefix.clone()),
            )
        })
        .filter(|prefix| seen.insert(prefix.clone()))
        .enumerate()
        .map(|(i, prefix)| Prefix {
            Index: (i + 1).to_string(),
            Prefix: prefix,
        })
        .collect()
}

/// An AS_PATH segment holds at most 255 ASNs.
const GW_MAX_STANDBY_PREPEND: u32 = 255;

/// The template row of one GW VPC.
fn gw_vpc_row(gw: &GwVpc) -> TmplGwVpc {
    let slot = &gw.internet_slot;
    let mut seen = HashSet::new();
    let public_ips: Vec<&PublicIpNat> = gw
        .public_ips
        .iter()
        .filter(|nat| seen.insert(nat.public_address))
        .collect();
    let numbered = |prefixes: Vec<String>| -> Vec<Prefix> {
        prefixes
            .into_iter()
            .enumerate()
            .map(|(i, prefix)| Prefix {
                Index: ((i + 1) * 10).to_string(),
                Prefix: prefix,
            })
            .collect()
    };
    // Without an anchor nothing would withdraw a /32 once no tray DPU of the VPC is left, so the
    // border hears none.
    let border_prefixes = match gw.nat_anchor {
        Some(_) => numbered(
            public_ips
                .iter()
                .map(|nat| format!("{}/32", nat.public_address))
                .collect(),
        ),
        None => Vec::new(),
    };
    // The preferred GW DPU passes a route with one rule. A standby prepends its ASN once per
    // rule, and each rule goes on to the next.
    let prepends = gw.standby_prepend.min(GW_MAX_STANDBY_PREPEND);
    let path_rules = (0..prepends.max(1))
        .map(|i| TmplPathRule {
            Index: (10 + i).to_string(),
            HasNext: i + 1 < prepends,
            Next: 11 + i,
            Prepend: prepends > 0,
        })
        .collect();
    let routes = numbered(slot.routes.iter().map(|route| route.to_string()).collect());
    TmplGwVpc {
        Vni: gw.vni,
        VrfName: format!("vpc_{}", gw.vni),
        L3VniVlan: gw.l3vni_vlan.into(),
        Interface: format!("{}.{}", slot.uplink, slot.vlan_id),
        Uplink: slot.uplink.clone(),
        Vlan: slot.vlan_id.into(),
        Address: slot.address.to_string(),
        Gateway: slot.gateway.to_string(),
        BorderAs: slot.border_asn,
        HasRoutes: !routes.is_empty(),
        Routes: routes,
        HasPublicIps: !public_ips.is_empty(),
        PublicIps: public_ips
            .iter()
            .enumerate()
            .map(|(i, nat)| TmplPublicIp {
                Index: (i + 1).to_string(),
                PublicAddress: nat.public_address.to_string(),
                PrivateAddress: nat.private_address.to_string(),
            })
            .collect(),
        HasBorderPrefixes: !border_prefixes.is_empty(),
        BorderPrefixes: border_prefixes,
        NatAnchor: gw
            .nat_anchor
            .map(|anchor| anchor.to_string())
            .unwrap_or_default(),
        PathRules: path_rules,
    }
}

/// One GW VPC. Object names carry the VNI, so two VPCs never collide.
#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug, Default)]
struct TmplGwVpc {
    Vni: u32,
    VrfName: String,
    L3VniVlan: u32,
    /// `<uplink>.<vlan>`
    Interface: String,
    Uplink: String,
    Vlan: u32,
    /// The DPU's address with the slot's length.
    Address: String,
    /// The border, which is the eBGP neighbor.
    Gateway: String,
    BorderAs: u32,
    HasRoutes: bool,
    /// The routes taken from the border, numbered for `GW_SLOT_ROUTE_PREFIX_LIST`.
    Routes: Vec<Prefix>,
    HasPublicIps: bool,
    PublicIps: Vec<TmplPublicIp>,
    HasBorderPrefixes: bool,
    /// The public /32s, routed through the anchor and announced to the border.
    BorderPrefixes: Vec<Prefix>,
    NatAnchor: String,
    /// The rules of the route-maps toward and from the border.
    PathRules: Vec<TmplPathRule>,
}

#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug)]
struct TmplPathRule {
    Index: String,
    HasNext: bool,
    Next: u32,
    /// The rule prepends the DPU's own ASN.
    Prepend: bool,
}

/// One tray internet link. Object names carry the VNI, so two VPCs' links never collide.
#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug, Default)]
struct TmplTrayInternet {
    Vni: u32,
    VrfName: String,
    /// `<uplink>.<vlan>`
    Interface: String,
    Uplink: String,
    Vlan: u32,
    /// The DPU's address with the /31's length.
    Address: String,
    /// The /31 itself.
    LinkPrefix: String,
    /// The leaf, which is the eBGP neighbor.
    Gateway: String,
    PeerAs: u32,
    PublicIps: Vec<TmplPublicIp>,
    /// The public /32s, numbered for the prefix list the leaf hears.
    PublicPrefixes: Vec<Prefix>,
}

#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug)]
struct TmplPublicIp {
    Index: String,
    PublicAddress: String,
    PrivateAddress: String,
}

#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug, PartialEq)]
struct Prefix {
    Index: String,
    Prefix: String,
}

#[allow(non_snake_case)]
#[derive(Clone, Gtmpl, Debug)]
struct TmplVni {
    Vni: u32,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use carbide_test_support::Outcome::Yields;
    use carbide_test_support::{Check, check_values, scenarios, value_scenarios};

    use super::*;

    /// One `split_prefixes_by_family` scenario: the input prefixes, an optional
    /// VPC allow-list `filter` (as prefix strings, parsed inside the run), the
    /// `start_index` each family bucket counts from, and the `(ipv4, ipv6)`
    /// `Prefix` buckets the split should yield.
    struct SplitRow {
        prefixes: Vec<&'static str>,
        filter: Option<Vec<&'static str>>,
        start_index: usize,
    }

    /// Builds a `Prefix` from its index and CIDR string -- the shape
    /// `split_prefixes_by_family` produces -- so expected buckets read as a list
    /// of `(index, prefix)` pairs.
    fn prefix(index: &str, cidr: &str) -> Prefix {
        Prefix {
            Index: index.to_string(),
            Prefix: cidr.to_string(),
        }
    }

    /// Verifies a distinct prefix that reuses an occupied key is relocated after the existing
    /// range, because deduplication alone cannot make that ACL mapping valid.
    #[test]
    fn test_deduplicate_acl_prefixes_relocates_distinct_index_collision() {
        // Keep two established indices and collide a third distinct prefix with the latter.
        let prepared = deduplicate_acl_prefixes(vec![
            prefix("10", "10.0.0.0/24"),
            prefix("20", "10.0.1.0/24"),
            prefix("20", "10.0.2.0/24"),
        ])
        .expect("prefix preparation should succeed");

        // Only the conflicting rule moves, and the next free index advances with it.
        assert_eq!(
            prepared.prefixes,
            vec![
                prefix("10", "10.0.0.0/24"),
                prefix("20", "10.0.1.0/24"),
                prefix("21", "10.0.2.0/24"),
            ]
        );
        assert_eq!(prepared.next_index, 22);
    }

    #[test]
    fn test_split_prefixes_by_family() {
        value_scenarios!(run = |row: SplitRow| {
            let prefixes: Vec<String> = row.prefixes.iter().map(|s| s.to_string()).collect();
            let filter = row
                .filter
                .map(|f| parse_prefixes(&f.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
            split_prefixes_by_family(&prefixes, filter.as_deref(), row.start_index)
        };
            "mixed families share the start index" {
                SplitRow {
                    prefixes: vec!["10.0.0.0/8", "2001:db8::/32", "192.168.0.0/16", "fd00::/8"],
                    filter: None,
                    start_index: 1000,
                } => (
                    vec![prefix("1000", "10.0.0.0/8"), prefix("1001", "192.168.0.0/16")],
                    vec![prefix("1000", "2001:db8::/32"), prefix("1001", "fd00::/8")],
                ),
            }

            "ipv4 only" {
                SplitRow {
                    prefixes: vec!["10.0.0.0/8", "172.16.0.0/12"],
                    filter: None,
                    start_index: 1,
                } => (
                    vec![prefix("1", "10.0.0.0/8"), prefix("2", "172.16.0.0/12")],
                    vec![],
                ),
            }

            "ipv6 only" {
                SplitRow {
                    prefixes: vec!["2001:db8::/32", "fd00::/8"],
                    filter: None,
                    start_index: 1,
                } => (
                    vec![],
                    vec![prefix("1", "2001:db8::/32"), prefix("2", "fd00::/8")],
                ),
            }

            "empty input" {
                SplitRow {
                    prefixes: vec![],
                    filter: None,
                    start_index: 1000,
                } => (vec![], vec![]),
            }

            "unparseable prefixes are dropped" {
                SplitRow {
                    prefixes: vec!["not-a-cidr", "10.0.0.0/8"],
                    filter: None,
                    start_index: 1,
                } => (vec![prefix("1", "10.0.0.0/8")], vec![]),
            }

            "ipv4-mapped ipv6 sorts into the v6 bucket" {
                // IPv4-mapped IPv6 addresses (::ffff:x.x.x.x) parse as V6.
                SplitRow {
                    prefixes: vec!["::ffff:192.0.2.33/128", "10.0.0.0/8", "2001:db8::/32"],
                    filter: None,
                    start_index: 1,
                } => (
                    vec![prefix("1", "10.0.0.0/8")],
                    vec![prefix("1", "::ffff:192.0.2.33/128"), prefix("2", "2001:db8::/32")],
                ),
            }

            "filter keeps only prefixes contained by the allow-list" {
                // One contained and one excluded prefix per family; family-specific
                // indexes are preserved.
                SplitRow {
                    prefixes: vec![
                        "192.0.2.64/26",
                        "198.51.100.0/24",
                        "2001:db8:1::/64",
                        "2001:db9::/48",
                    ],
                    filter: Some(vec!["192.0.2.0/24", "2001:db8::/32"]),
                    start_index: 1,
                } => (
                    vec![prefix("1", "192.0.2.64/26")],
                    vec![prefix("1", "2001:db8:1::/64")],
                ),
            }
        );
    }

    /// Helper to build a minimal NvueConfig for template rendering tests.
    /// Uses EthernetVirtualizer (ETV) by default.
    fn minimal_nvue_config() -> NvueConfig {
        NvueConfig {
            bgp_leaf_session_password: None,
            is_fnn: false,
            is_dpu_os: true,
            fmds_gateway_vlan: None,
            fmds_ipv6_gateway: None,
            vpc_virtualization_type: VpcVirtualizationType::EthernetVirtualizer,
            use_admin_network: false,
            tenancy_enabled: true,
            loopback_ip: "10.0.0.1".parse().unwrap(),
            loopback_ip_v6: None,
            asn: 65000,
            datacenter_asn: 11414,
            site_global_vpc_vni: None,
            common_internal_route_target: None,
            additional_route_target_imports: vec![],
            dpu_hostname: "test-dpu".to_string(),
            dpu_search_domain: "test.local".to_string(),
            hbn_version: None,
            uplinks: vec!["p0_if".to_string()],
            route_servers: vec![],
            dhcp_servers: vec![],
            l3_domains: vec![],
            deny_prefixes: vec![],
            site_fabric_prefixes: vec![],
            anycast_site_prefixes: vec![],
            tenant_host_asn: Some(65100),
            use_vpc_isolation: false,
            stateful_acls_enabled: false,
            network_security_groups: vec![],
            network_security_policy_override_rules: vec![],
            ct_vrf_name: "vpc_100".to_string(),
            ct_l3_vni: Some(100),
            ct_vrf_loopback: "10.0.0.2".to_string(),
            ct_port_configs: vec![],
            ct_access_vlans: vec![],
            ct_routing_profile: None,
            tray_internet_links: vec![],
            gw_vpcs: vec![],
            nat_anchors: vec![],
        }
    }

    struct LoopbackRenderRow {
        virtualization_type: VpcVirtualizationType,
        loopback_ip_v6: Option<Ipv6Addr>,
    }

    fn address_set(addresses: &[&str]) -> BTreeSet<String> {
        addresses
            .iter()
            .map(|address| (*address).to_string())
            .collect()
    }

    fn yaml_mapping_keys(value: &serde_yaml::Value) -> BTreeSet<String> {
        match value {
            serde_yaml::Value::Null => BTreeSet::new(),
            serde_yaml::Value::Mapping(mapping) => mapping
                .keys()
                .map(|key| {
                    key.as_str()
                        .expect("mapping key should be a string")
                        .to_string()
                })
                .collect(),
            value => panic!("expected a YAML mapping or null, got {value:?}"),
        }
    }

    /// Verifies the former scalar gateway fields and omitted service flag deserialize as one
    /// ordinary host port, avoiding an unnecessary break for existing `write nvue` inputs.
    #[test]
    fn write_nvue_accepts_former_scalar_gateway_fields() {
        // Supply only required host-port fields plus both former scalar gateway representations.
        let port: PortConfig = serde_json::from_str(
            r#"{
                "interface_name": "pf0vf0_if",
                "vlan": 100,
                "host_ip": "10.0.1.1",
                "host_route": "10.0.1.0/31",
                "gateway_cidr": "10.0.1.0/31",
                "ipv6_port_config": {
                    "gateway_cidr": "2001:db8::/127"
                },
                "vpc_prefixes": [],
                "vpc_peer_prefixes": [],
                "vpc_peer_vnis": [],
                "is_l2_segment": false,
                "is_phy": false
            }"#,
        )
        .expect("former write nvue port JSON should deserialize");

        // Scalar addresses become one-element collections and omitted service metadata stays host-only.
        assert_eq!(port.gateway_cidrs, ["10.0.1.0/31"]);
        assert_eq!(
            port.ipv6_port_config
                .expect("IPv6 port configuration")
                .gateway_cidrs,
            ["2001:db8::/127"]
        );
        assert!(!port.is_service);
    }

    /// Verifies empty former scalar gateways omit address keys and canonical arrays retain and
    /// render every IPv4 and IPv6 address, preserving omitted address families and preventing
    /// truncated address lists in `write nvue` inputs.
    #[test]
    fn write_nvue_renders_scalar_and_list_gateways() {
        check_values(
            [
                // Empty scalar aliases preserve omitted address families in existing command inputs.
                Check {
                    scenario: "empty former scalar gateways",
                    input: ("gateway_cidr", serde_json::json!(""), serde_json::json!("")),
                    expect: (
                        vec!["".into()],
                        vec!["".into()],
                        Some("vpc_100".into()),
                        BTreeSet::new(),
                    ),
                },
                // Canonical arrays must retain every address so multiple peers survive deserialization.
                Check {
                    scenario: "canonical gateway arrays",
                    input: (
                        "gateway_cidrs",
                        serde_json::json!(["10.0.1.0/31", "10.0.1.2/31"]),
                        serde_json::json!(["2001:db8::/127", "2001:db8::2/127"]),
                    ),
                    expect: (
                        vec!["10.0.1.0/31".into(), "10.0.1.2/31".into()],
                        vec!["2001:db8::/127".into(), "2001:db8::2/127".into()],
                        Some("vpc_100".into()),
                        address_set(&[
                            "10.0.1.0/31",
                            "10.0.1.2/31",
                            "2001:db8::/127",
                            "2001:db8::2/127",
                        ]),
                    ),
                },
            ],
            |(gateway_field, ipv4_gateways, ipv6_gateways)| {
                // Gateway field names and values drive each case; the remaining fields provide a routed host port.
                let port: PortConfig = serde_json::from_value(serde_json::json!({
                    "interface_name": "pf0vf0_if",
                    "vlan": 100,
                    "l3_vni": 100,
                    "host_ip": "10.0.1.1",
                    "host_route": "10.0.1.0/31",
                    (gateway_field): ipv4_gateways, // Exercise the legacy alias or canonical IPv4 list.
                    "ipv6_port_config": {
                        (gateway_field): ipv6_gateways // Exercise the same representation for IPv6.
                    },
                    "vpc_prefixes": [],
                    "vpc_peer_prefixes": [],
                    "vpc_peer_vnis": [],
                    "is_l2_segment": false,
                    "is_phy": false
                }))
                .expect("write nvue port JSON should deserialize");

                // Retain the deserialized lists separately so rendering cannot hide a dropped address.
                let retained_ipv4_gateways = port.gateway_cidrs.clone();
                let retained_ipv6_gateways = port
                    .ipv6_port_config
                    .as_ref()
                    .expect("IPv6 port configuration")
                    .gateway_cidrs
                    .clone();

                // Supply FNN routing context so each deserialized port reaches the routed address stanza.
                let mut conf = minimal_nvue_config();
                conf.is_fnn = true;
                conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
                conf.ct_routing_profile = Some(minimal_fnn_routing_profile());
                conf.ct_port_configs = vec![port];

                // Render the deserialized command input through the routed FNN address stanza.
                let output = build(conf).expect("write nvue gateways should render");
                let documents: serde_yaml::Value =
                    serde_yaml::from_str(&output).expect("rendered NVUE should be valid YAML");
                let port = &documents.as_sequence().expect("NVUE documents")[1]["set"]["interface"]
                    ["pf0vf0_if"];

                // Return the retained lists and rendered VRF/address keys for the table's exact comparisons.
                (
                    retained_ipv4_gateways,
                    retained_ipv6_gateways,
                    port["ip"]["vrf"].as_str().map(ToString::to_string),
                    yaml_mapping_keys(&port["ip"]["address"]),
                )
            },
        );
    }

    #[test]
    fn test_build_renders_ipv6_loopback_only_for_fnn() {
        value_scenarios!(run = |row: LoopbackRenderRow| {
            let mut conf = minimal_nvue_config();
            conf.is_fnn = row.virtualization_type == VpcVirtualizationType::Fnn;
            conf.vpc_virtualization_type = row.virtualization_type;
            conf.loopback_ip_v6 = row.loopback_ip_v6;

            let rendered = build(conf).unwrap();
            let rendered_yaml: serde_yaml::Value = serde_yaml::from_str(&rendered).unwrap();
            let loopback_addresses = rendered_yaml.as_sequence().unwrap()[1]["set"]["interface"]
                ["lo"]["ip"]["address"]
                .as_mapping()
                .unwrap()
                .keys()
                .map(|address| address.as_str().unwrap().to_string())
                .collect();
            let ipv6_underlay_prefixes = rendered_yaml.as_sequence().unwrap()[1]["set"]["router"]
                ["policy"]["prefix-list"]["ALLOW_TO_UNDERLAY_PREFIX_LIST_IPV6"]["rule"]["65000"]
                ["match"]
                .as_mapping()
                .into_iter()
                .flat_map(|mapping| mapping.keys())
                .map(|address| address.as_str().unwrap().to_string())
                .collect();

            assert!(
                rendered.contains("address: 10.0.0.1"),
                "the IPv4 loopback must remain the VXLAN VTEP"
            );
            assert!(
                rendered.contains("router-id: 10.0.0.1"),
                "the IPv4 loopback must remain the BGP router ID"
            );

            (loopback_addresses, ipv6_underlay_prefixes)
        };
            "FNN loopback rendering" {
                LoopbackRenderRow {
                    virtualization_type: VpcVirtualizationType::Fnn,
                    loopback_ip_v6: Some("2001:db8::1".parse().unwrap()),
                } => (
                    address_set(&["10.0.0.1/32", "2001:db8::1/128"]),
                    address_set(&["2001:db8::1/128"]),
                ),
                LoopbackRenderRow {
                    virtualization_type: VpcVirtualizationType::Fnn,
                    loopback_ip_v6: None,
                } => (address_set(&["10.0.0.1/32"]), address_set(&[])),
            }

            "ETV ignores the IPv6 loopback" {
                LoopbackRenderRow {
                    virtualization_type: VpcVirtualizationType::EthernetVirtualizer,
                    loopback_ip_v6: Some("2001:db8::1".parse().unwrap()),
                } => (address_set(&["10.0.0.1/32"]), address_set(&[])),
                LoopbackRenderRow {
                    virtualization_type: VpcVirtualizationType::EthernetVirtualizerWithNvue,
                    loopback_ip_v6: Some("2001:db8::1".parse().unwrap()),
                } => (address_set(&["10.0.0.1/32"]), address_set(&[])),
            }
        );
    }

    #[test]
    fn test_template_for_etv() {
        assert!(template_for(VpcVirtualizationType::EthernetVirtualizer).is_ok());
    }

    #[test]
    fn test_template_for_etv_with_nvue() {
        // EthernetVirtualizerWithNvue is the same as EthernetVirtualizer
        // now, and while we shouldn't see it coming through anymore, lets
        // still make sure we support it.
        assert!(template_for(VpcVirtualizationType::EthernetVirtualizerWithNvue).is_ok());
    }

    #[test]
    fn test_template_for_fnn() {
        assert!(template_for(VpcVirtualizationType::Fnn).is_ok());
    }

    /// Helper to compare build() output against a golden file, using the same
    /// diff-based comparison as the ethernet_virtualization tests.
    fn assert_build_matches_golden(conf: NvueConfig, golden_file: &str) {
        let output = build(conf).expect("build should succeed");
        let output = output.trim_end_matches('\n');
        let expected = golden_file.trim_end_matches('\n');
        let r = crate::util::compare_lines(output, expected, None);
        if !r.is_identical() {
            eprintln!("Golden file diff:\n{}", r.report());
            panic!("build output does not match golden file");
        }
    }

    #[test]
    fn test_build_accepts_ethernet_virtualizer() {
        let mut conf = minimal_nvue_config();
        conf.vpc_virtualization_type = VpcVirtualizationType::EthernetVirtualizer;
        assert!(build(conf).is_ok());
    }

    #[test]
    fn test_build_etv_no_ipv6_acls_even_with_ipv6_data() {
        // ETV templates do not support IPv6 ACLs. Even when IPv6 prefix data
        // is provided, the ETV template should not emit any IPv6 ACL blocks.
        let mut conf = minimal_nvue_config();
        conf.use_vpc_isolation = true;
        conf.deny_prefixes = vec!["192.0.2.0/24".into(), "2001:db8:dead::/48".into()];
        conf.site_fabric_prefixes = vec!["10.0.0.0/16".into(), "fd00::/48".into()];
        conf.ct_port_configs = vec![PortConfig {
            interface_name: "pf0vf0_if".into(),
            vlan: 100,
            host_ip: "10.0.1.2".into(),
            host_route: "10.0.1.0/24".into(),
            host_ipv6: None,
            host_ipv6_route: None,
            vni: Some(1000),
            l3_vni: Some(100),
            gateway_cidrs: vec!["10.0.1.1/24".into()],
            vpc_prefixes: vec!["10.0.1.0/24".into(), "2001:db8:1::/48".into()],
            vpc_peer_prefixes: vec!["10.0.2.0/24".into(), "2001:db8:2::/48".into()],
            vpc_peer_vnis: vec![],
            svi_ip: None,
            tenant_vrf_loopback_ip: None,
            is_l2_segment: true,
            is_phy: false,
            is_service: false,
            network_security_group_id: None,
            routing_profile: None,
            interface_routing_profile: None,
            ipv6_port_config: None,
        }];
        conf.ct_access_vlans = vec![VlanConfig {
            vlan_id: 100,
            network: "10.0.1.0/24".into(),
            ip: "10.0.1.2".into(),
            ipv6_vlan_config: None,
        }];
        assert_build_matches_golden(
            conf,
            include_str!("../templates/tests/nvue_build_etv_ipv6_data.yaml.expected"),
        );
    }

    /// Verifies the FNN golden renders family-specific blackhole routes while ordinary deny
    /// prefixes remain ACLs.
    #[test]
    fn test_build_fnn_dual_stack_isolation_routes() {
        let mut conf = minimal_nvue_config();
        conf.is_fnn = true;
        conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
        conf.use_vpc_isolation = true;
        conf.deny_prefixes = vec!["192.0.2.0/24".into(), "2001:db8:bad::/48".into()];
        conf.site_fabric_prefixes = vec!["10.0.0.0/16".into(), "fd00:abcd::/32".into()];
        conf.ct_routing_profile = Some(RoutingProfile {
            route_targets_on_exports_by_prefix: vec![],
            tenant_leak_communities_accepted: false,
            leak_default_route_from_underlay: false,
            leak_tenant_host_routes_to_underlay: false,
            route_target_imports: vec![],
            route_targets_on_exports: vec![],
            accepted_leaks_from_underlay: vec![],
            allowed_anycast_prefixes: vec![],
        });
        conf.ct_port_configs = vec![PortConfig {
            interface_name: "pf0vf0_if".into(),
            vlan: 100,
            host_ip: "10.0.1.2".into(),
            host_route: "10.0.1.0/24".into(),
            host_ipv6: None,
            host_ipv6_route: None,
            vni: Some(1000),
            l3_vni: Some(100),
            gateway_cidrs: vec!["10.0.1.1/24".into()],
            vpc_prefixes: vec!["10.0.1.0/24".into(), "2001:db8:1::/48".into()],
            vpc_peer_prefixes: vec!["10.0.2.0/24".into(), "2001:db8:2::/48".into()],
            vpc_peer_vnis: vec![],
            svi_ip: Some("10.0.1.254".into()),
            tenant_vrf_loopback_ip: Some("10.0.0.2".into()),
            is_l2_segment: false,
            is_phy: false,
            is_service: false,
            network_security_group_id: None,
            routing_profile: None,
            interface_routing_profile: None,
            ipv6_port_config: None,
        }];
        conf.ct_access_vlans = vec![VlanConfig {
            vlan_id: 100,
            network: "10.0.1.0/24".into(),
            ip: "10.0.1.2".into(),
            ipv6_vlan_config: None,
        }];
        assert_build_matches_golden(
            conf,
            include_str!(
                "../templates/tests/nvue_build_fnn_dual_stack_isolation_routes.yaml.expected"
            ),
        );
    }

    #[test]
    fn test_build_ipv4_only_no_ipv6_acls() {
        let mut conf = minimal_nvue_config();
        conf.use_vpc_isolation = true;
        conf.deny_prefixes = vec!["192.0.2.0/24".into()];
        conf.site_fabric_prefixes = vec!["10.0.0.0/16".into()];
        conf.ct_port_configs = vec![PortConfig {
            interface_name: "pf0vf0_if".into(),
            vlan: 100,
            host_ip: "10.0.1.2".into(),
            host_route: "10.0.1.0/24".into(),
            host_ipv6: None,
            host_ipv6_route: None,
            vni: Some(1000),
            l3_vni: Some(100),
            gateway_cidrs: vec!["10.0.1.1/24".into()],
            vpc_prefixes: vec!["10.0.1.0/24".into()],
            vpc_peer_prefixes: vec!["10.0.2.0/24".into()],
            vpc_peer_vnis: vec![],
            svi_ip: None,
            tenant_vrf_loopback_ip: None,
            is_l2_segment: true,
            is_phy: false,
            is_service: false,
            network_security_group_id: None,
            routing_profile: None,
            interface_routing_profile: None,
            ipv6_port_config: None,
        }];
        conf.ct_access_vlans = vec![VlanConfig {
            vlan_id: 100,
            network: "10.0.1.0/24".into(),
            ip: "10.0.1.2".into(),
            ipv6_vlan_config: None,
        }];
        assert_build_matches_golden(
            conf,
            include_str!("../templates/tests/nvue_build_etv_ipv4_only.yaml.expected"),
        );
    }

    #[test]
    fn test_build_deny_prefix_index_offset() {
        // When site_fabric_prefixes has entries, deny prefix indices should
        // start after them (offset by site_fabric_prefixes.len()).
        let mut conf = minimal_nvue_config();
        conf.deny_prefixes = vec!["192.0.2.0/24".into(), "2001:db8:bad::/48".into()];
        conf.site_fabric_prefixes = vec![
            "10.0.0.0/16".into(),
            "172.16.0.0/12".into(),
            "fd00::/48".into(),
        ];
        conf.ct_port_configs = vec![PortConfig {
            interface_name: "pf0vf0_if".into(),
            vlan: 100,
            host_ip: "10.0.1.2".into(),
            host_route: "10.0.1.0/24".into(),
            host_ipv6: None,
            host_ipv6_route: None,
            vni: Some(1000),
            l3_vni: Some(100),
            gateway_cidrs: vec!["10.0.1.1/24".into()],
            vpc_prefixes: vec!["10.0.1.0/24".into()],
            vpc_peer_prefixes: vec![],
            vpc_peer_vnis: vec![],
            svi_ip: None,
            tenant_vrf_loopback_ip: None,
            is_l2_segment: true,
            is_phy: false,
            is_service: false,
            network_security_group_id: None,
            routing_profile: None,
            interface_routing_profile: None,
            ipv6_port_config: None,
        }];
        conf.ct_access_vlans = vec![VlanConfig {
            vlan_id: 100,
            network: "10.0.1.0/24".into(),
            ip: "10.0.1.2".into(),
            ipv6_vlan_config: None,
        }];
        assert_build_matches_golden(
            conf,
            include_str!("../templates/tests/nvue_build_etv_deny_prefix_offset.yaml.expected"),
        );
    }

    /// Builds the dual-stack FNN fixture shared by the address and route-leak tests.
    fn dual_stack_fnn_config() -> NvueConfig {
        let mut conf = minimal_nvue_config();
        conf.is_fnn = true;
        conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
        conf.use_vpc_isolation = true;
        conf.site_fabric_prefixes = vec!["10.0.0.0/16".into(), "fd00::/32".into()];
        conf.ct_routing_profile = Some(RoutingProfile {
            route_targets_on_exports_by_prefix: vec![],
            leak_default_route_from_underlay: false,
            leak_tenant_host_routes_to_underlay: false,
            tenant_leak_communities_accepted: false,
            route_target_imports: vec![],
            route_targets_on_exports: vec![],
            accepted_leaks_from_underlay: vec![],
            allowed_anycast_prefixes: vec![],
        });
        conf.ct_port_configs = vec![PortConfig {
            interface_name: "pf0vf0_if".into(),
            vlan: 100,
            host_ip: "10.0.1.1".into(),
            host_route: "10.0.1.0/31".into(),
            host_ipv6: Some("2001:db8::1".into()),
            host_ipv6_route: Some("2001:db8::1/128".into()),
            vni: Some(1000),
            l3_vni: Some(100),
            gateway_cidrs: vec!["10.0.1.0/31".into()],
            ipv6_port_config: Some(Ipv6PortConfig {
                gateway_cidrs: vec!["2001:db8::0/127".into()],
                svi_ip: None,
                router_advertisement: Some(Ipv6RouterAdvertisementConfig {
                    prefix: "2001:db8::/127".into(),
                    mode: Ipv6RouterAdvertisementMode::Stateful,
                    rdnss_servers: vec![
                        "2001:db8::53".parse().unwrap(),
                        "2001:db8::54".parse().unwrap(),
                    ],
                }),
            }),
            vpc_prefixes: vec!["10.0.1.0/24".into(), "2001:db8::/48".into()],
            vpc_peer_prefixes: vec![],
            vpc_peer_vnis: vec![],
            svi_ip: Some("10.0.1.254".into()),
            tenant_vrf_loopback_ip: Some("10.0.0.2".into()),
            is_l2_segment: false,
            is_phy: false,
            is_service: false,
            network_security_group_id: None,
            routing_profile: None,
            interface_routing_profile: None,
        }];
        conf.ct_access_vlans = vec![VlanConfig {
            vlan_id: 100,
            network: "10.0.1.0/31".into(),
            ip: "10.0.1.1".into(),
            ipv6_vlan_config: Some(Ipv6VlanConfig {
                network: "2001:db8::0/127".into(),
                ip: "2001:db8::1".into(),
            }),
        }];
        conf
    }

    /// Verifies direct NVUE builds reject malformed VRF loopbacks so `write nvue` inputs
    /// retain address validation without passing through fetched-configuration validation.
    #[test]
    fn test_build_rejects_invalid_tenant_vrf_loopback() {
        // Change only the loopback in an otherwise complete FNN configuration.
        let mut conf = dual_stack_fnn_config();
        conf.ct_port_configs[0].tenant_vrf_loopback_ip = Some("not-an-address".into());

        // Build directly, as the manual command does.
        let error = build(conf).expect_err("malformed tenant VRF loopback must fail");

        // Require the loopback error so an unrelated fixture failure cannot satisfy the test.
        assert!(error.to_string().contains("invalid tenant VRF loopback"));
    }

    /// Verifies configured rules produce scoped, continuing export maps that disappear when the rules are cleared.
    /// Shared targets retain distinct prefix bounds in one list while equivalent matches collapse.
    ///
    /// Terminal permits and unchanged ordinary RT sources keep the generated policy additive;
    /// advertised RT attributes still require qualification on the supported HBN image.
    #[test]
    fn conditional_exports_render_scoped_continuing_maps_and_remove_cleanly() {
        // Render the same complete two-VPC fixture with only the first VPC's rules varied.
        let render = |entries| {
            let mut conf = dual_stack_fnn_config();
            conf.common_internal_route_target = Some(RouteTargetConfig {
                asn: 65002,
                vni: 22,
            });
            let profile = conf.ct_routing_profile.as_mut().expect("FNN profile");
            profile.route_targets_on_exports = vec![RouteTargetConfig {
                asn: 64512,
                vni: 90,
            }];
            profile.route_targets_on_exports_by_prefix = entries;
            let mut other_port = dual_stack_fnn_config().ct_port_configs.swap_remove(0);
            other_port.interface_name = "pf0vf1_if".into();
            other_port.vlan = 101;
            other_port.vni = Some(1001);
            other_port.l3_vni = Some(200); // This VPC must not inherit the first VPC's conditional tags.
            other_port.routing_profile = Some(minimal_fnn_routing_profile());
            conf.ct_port_configs.push(other_port);
            build(conf).expect("valid conditional export policy")
        };
        // Reuse targets across bounds and families, including duplicate targets and equivalent match modes.
        let mut entries: Vec<PrefixRouteTargetConfig> = serde_json::from_str(r#"[
            {"prefix":"0.0.0.0/0","match_type":"exact","route_targets":[{"asn":64512,"vni":50000}]},
            {"prefix":"10.0.0.0/8","route_targets":[{"asn":64512,"vni":50001}]},
            {"prefix":"10.0.0.7/16","match_type":"le","max_prefix_length":24,"route_targets":[{"asn":64512,"vni":50002},{"asn":64512,"vni":50003},{"asn":64512,"vni":50001},{"asn":64512,"vni":50002}]},
            {"prefix":"::/0","match_type":"exact","route_targets":[{"asn":64512,"vni":50000}]},
            {"prefix":"2001:db8::/32","match_type":"le","max_prefix_length":64,"route_targets":[{"asn":64512,"vni":50000}]},
            {"prefix":"10.0.0.0/8","match_type":"le","route_targets":[{"asn":64512,"vni":50001}]},
            {"prefix":"10.0.0.0/16","match_type":"le","max_prefix_length":25,"route_targets":[{"asn":64512,"vni":50001}]},
            {"prefix":"0.0.0.0/0","match_type":"le","max_prefix_length":0,"route_targets":[{"asn":64512,"vni":50000}]},
            {"prefix":"10.0.9.1/16","match_type":"le","max_prefix_length":24,"route_targets":[{"asn":64512,"vni":50001}]}
        ]"#).expect("mixed-family overlapping rules");

        // Compare configured output with the complete replacement after removing its rules.
        let configured = render(entries.clone());
        let removed = render(vec![]);
        let configured: serde_yaml::Value =
            serde_yaml::from_str(&configured).expect("configured YAML");
        let removed: serde_yaml::Value = serde_yaml::from_str(&removed).expect("replacement YAML");
        let active = &configured.as_sequence().expect("documents")[1]["set"];
        let cleared = &removed.as_sequence().expect("documents")[1]["set"];
        let maps = &active["router"]["policy"]["route-map"];

        // Every matched action must continue, and every family must end with an unconditional permit.
        for (family, action_count) in [
            // IPv4 carries overlapping rules and multiple targets on one prefix.
            ("4", 4),
            // IPv6 shares its own action between an exact default and a bounded prefix.
            ("6", 1),
        ] {
            let map_name = format!("EXPORT_RT_vpc_100_V{family}");
            let rules = &maps[&map_name]["rule"];
            assert_eq!(
                rules.as_mapping().expect("export rules").len(),
                action_count + 1
            );
            for index in 1..=action_count {
                assert!(
                    rules[index.to_string()]["action"]["permit"]["exit-policy"]["next-rule"]
                        .is_mapping()
                );
            }
            assert!(rules["65535"]["action"]["permit"].is_mapping());
            assert!(rules["65535"]["match"].is_null());
            let address_family = format!("ipv{family}-unicast");
            assert_eq!(
                active["vrf"]["vpc_100"]["router"]["bgp"]["address-family"][&address_family]["route-export"]
                    ["to-evpn"]["route-map"],
                map_name
            );
            assert!(active["vrf"]["vpc_200"]["router"]["bgp"]["address-family"][&address_family]
                ["route-export"]["to-evpn"]["route-map"].is_null());
            assert!(cleared["router"]["policy"]["route-map"][&map_name].is_null());
            assert!(cleared["router"]["policy"]["prefix-list"][format!("{map_name}_1")].is_null());
            assert!(cleared["vrf"]["vpc_100"]["router"]["bgp"]["address-family"][&address_family]
                ["route-export"]["to-evpn"]["route-map"].is_null());
        }
        // Pair each action with its complete prefix list and target to detect lost or misdirected tags.
        let lists = &active["router"]["policy"]["prefix-list"];
        for (family, index, prefix_rules, target) in [
            // Exact and LE /0 matches with a zero maximum must collapse into one default-route entry.
            (
                "4",
                "1",
                serde_json::json!({
                    "1": {"action": "permit", "match": {"0.0.0.0/0": {}}},
                }),
                "64512:50000",
            ),
            // Group GE and bounded matches under their RT while keeping distinct maxima on the same prefix.
            (
                "4",
                "2",
                serde_json::json!({
                    "1": {"action": "permit", "match": {"10.0.0.0/8": {"max-prefix-len": 32}}},
                    "2": {"action": "permit", "match": {"10.0.0.0/16": {"max-prefix-len": 24}}},
                    "3": {"action": "permit", "match": {"10.0.0.0/16": {"max-prefix-len": 25}}},
                }),
                "64512:50001",
            ),
            // Repeating one target inside a rule must not repeat its canonical /16 prefix-list entry.
            (
                "4",
                "3",
                serde_json::json!({
                    "1": {"action": "permit", "match": {"10.0.0.0/16": {"max-prefix-len": 24}}},
                }),
                "64512:50002",
            ),
            // Keep the second /16 target independent so matching routes still receive both targets.
            (
                "4",
                "4",
                serde_json::json!({
                    "1": {"action": "permit", "match": {"10.0.0.0/16": {"max-prefix-len": 24}}},
                }),
                "64512:50003",
            ),
            // Reusing the IPv4 RT must retain a separate IPv6 list with both exact and bounded matches.
            (
                "6",
                "1",
                serde_json::json!({
                    "1": {"action": "permit", "match": {"::/0": {}}},
                    "2": {"action": "permit", "match": {"2001:db8::/32": {"max-prefix-len": 64}}},
                }),
                "64512:50000",
            ),
        ] {
            let map_name = format!("EXPORT_RT_vpc_100_V{family}");
            let list_name = format!("{map_name}_{index}");
            let rule = &maps[&map_name]["rule"][index];

            // Require the action to reference the prefix list for its own family and sequence.
            assert_eq!(
                rule["match"],
                serde_yaml::to_value(serde_json::json!({
                    "type": format!("ipv{family}"),
                    "ip-prefix-list": list_name,
                }))
                .expect("expected action match")
            );
            let matched_list_name = rule["match"]["ip-prefix-list"]
                .as_str()
                .expect("matched prefix-list name");

            // Follow the action's reference to prove its full prefix bounds stay paired with its RT.
            // Parse JSON text to retain numeric bounds when serde_json's arbitrary_precision feature is enabled.
            assert_eq!(
                lists[matched_list_name],
                serde_yaml::from_str::<serde_yaml::Value>(
                    &serde_json::json!({
                        "type": format!("ipv{family}"),
                        "rule": prefix_rules,
                    })
                    .to_string(),
                )
                .expect("expected matched prefix list")
            );
            assert_eq!(rule["set"]["ext-community-rt"], target);
        }

        // Preserve native, site, and unconditional profile targets alongside the session-level filter.
        assert_eq!(
            yaml_mapping_keys(
                &active["vrf"]["vpc_100"]["router"]["bgp"]["route-export"]["to-evpn"]["route-target"]
            ),
            ["11414:100", "65002:22", "64512:90"]
                .map(String::from)
                .into_iter()
                .collect()
        );
        assert_eq!(
            maps["dpu_to_evpn"],
            cleared["router"]["policy"]["route-map"]["dpu_to_evpn"]
        );

        // Reordering either cumulative collection must preserve the parsed policy.
        entries.reverse();
        for entry in &mut entries {
            entry.route_targets.reverse();
        }
        let reordered: serde_yaml::Value =
            serde_yaml::from_str(&render(entries)).expect("reordered YAML");
        assert_eq!(reordered, configured);
    }

    /// Verifies shared targets group compactly while the configured-pair limit still applies
    /// before duplicate removal, preventing rendering compression from bypassing admission.
    #[test]
    fn conditional_export_grouping_preserves_configured_pair_limit() {
        use carbide_network::virtualization::ExportPrefixMatchType;
        use carbide_test_support::Outcome::Fails;

        // Keep one concrete target and exact matching while varying prefix count and repetition.
        let repeated = PrefixRouteTargetConfig {
            prefix: "198.18.0.1/32".parse().expect("host prefix"),
            match_type: ExportPrefixMatchType::Exact,
            max_prefix_length: None,
            route_targets: vec![RouteTargetConfig {
                asn: 64512,
                vni: 50000,
            }],
        };
        let distinct_prefixes = (1..=200)
            .map(|index| PrefixRouteTargetConfig {
                prefix: format!("198.18.0.{index}/32").parse().expect("host prefix"),
                ..repeated.clone()
            })
            .collect::<Vec<_>>();

        scenarios!(run = |entries| {
            // Supply empty ordinary policy so only conditional grouping and admission vary.
            let mut profile = minimal_fnn_routing_profile();
            profile.route_targets_on_exports_by_prefix = entries;
            TmplRoutingProfile::try_from(&profile)
                .map(|profile| profile.RouteTargetsOnExportsByPrefixIpv4
                    .iter().map(|group| group.Prefixes.len()).collect::<Vec<_>>())
                .map_err(drop)
        };
            "grouped rendering with configured-pair admission" {
                // Many distinct prefixes sharing one RT must produce one group without losing matches.
                distinct_prefixes => Yields(vec![200]),
                // The inclusive input limit remains accepted even when all pairs render as one match.
                vec![repeated.clone(); 256] => Yields(vec![1]),
                // One extra configured pair must fail before deduplication can reduce the rendered count.
                vec![repeated; 257] => Fails,
            }
        );
    }

    /// Verifies the VPC uses its first selected profile, including when a later
    /// interface supplies different import and export targets.
    #[test]
    fn fnn_route_targets_follow_first_vpc_profile() {
        let mut conf = dual_stack_fnn_config();
        conf.ct_routing_profile = None;
        conf.ct_port_configs[0].vpc_peer_vnis = vec![200];
        conf.common_internal_route_target = Some(RouteTargetConfig {
            asn: 65002,
            vni: 22,
        });
        conf.additional_route_target_imports = vec![RouteTargetConfig {
            asn: 65003,
            vni: 33,
        }];

        // A later interface disagrees, but the first profile remains the VPC's
        // policy. Site settings and peer imports still apply to that policy.
        let mut profile = minimal_fnn_routing_profile();
        profile.route_target_imports = vec![RouteTargetConfig {
            asn: 65001,
            vni: 11,
        }];
        profile.route_targets_on_exports = vec![RouteTargetConfig {
            asn: 65001,
            vni: 44,
        }];
        conf.ct_port_configs[0].routing_profile = Some(profile);
        let mut later_profile = minimal_fnn_routing_profile();
        later_profile.route_target_imports = vec![RouteTargetConfig {
            asn: 65004,
            vni: 55,
        }];
        later_profile.route_targets_on_exports = vec![RouteTargetConfig {
            asn: 65004,
            vni: 66,
        }];
        let mut later_port = dual_stack_fnn_config().ct_port_configs.swap_remove(0);
        later_port.interface_name = "pf0vf1_if".into();
        later_port.vlan = 101;
        later_port.vni = Some(1001);
        later_port.host_ip = "10.0.2.1".into();
        later_port.host_route = "10.0.2.0/31".into();
        later_port.gateway_cidrs = vec!["10.0.2.0/31".into()];
        later_port.svi_ip = Some("10.0.2.254".into());
        later_port.host_ipv6 = None;
        later_port.host_ipv6_route = None;
        later_port.ipv6_port_config = None;
        later_port.routing_profile = Some(later_profile);
        conf.ct_port_configs.push(later_port);

        let output = build(conf).expect("FNN with all route-target sources must render");
        let documents: serde_yaml::Value =
            serde_yaml::from_str(&output).expect("rendered route targets must be unique YAML keys");
        let set = &documents.as_sequence().expect("NVUE YAML documents")[1]["set"];
        assert_eq!(set["interface"]["pf0vf1_if"]["ip"]["vrf"], "vpc_100");
        let bgp = &set["vrf"]["vpc_100"]["router"]["bgp"];

        assert_eq!(
            yaml_mapping_keys(&bgp["route-export"]["to-evpn"]["route-target"]),
            ["11414:100", "65002:22", "65001:44"]
                .map(String::from)
                .into_iter()
                .collect()
        );
        assert_eq!(
            yaml_mapping_keys(&bgp["route-import"]["from-evpn"]["route-target"]),
            ["11414:100", "11414:200", "65001:11", "65003:33", "auto"]
                .map(String::from)
                .into_iter()
                .collect()
        );
    }

    /// Verifies FNN isolates every VPC with site-prefix blackholes while peering remains
    /// route-target imports, so ACL ordering cannot reopen tenant-to-tenant reachability.
    #[test]
    fn test_build_fnn_isolation_uses_routes_and_peering_uses_imports() {
        // Core has already resolved this list. Keep the explicit child routes:
        // each remains a stronger deny if an authorized parent route is imported.
        // Legacy peer-prefix data still exercises the ACL-removal boundary.
        let mut conf = dual_stack_fnn_config();
        conf.site_fabric_prefixes = vec![
            "10.0.0.0/8".into(),
            "10.2.0.0/24".into(),
            "fd00::/32".into(),
            "fd00:2::/48".into(),
        ];
        conf.ct_port_configs[0].vpc_peer_prefixes =
            vec!["10.20.0.0/16".into(), "2001:db9::/48".into()];
        conf.ct_port_configs[0].vpc_peer_vnis = vec![200];
        conf.ct_port_configs.push(PortConfig {
            interface_name: "pf0vf1_if".into(),
            vlan: 101,
            host_ip: "10.0.2.1".into(),
            host_route: "10.0.2.0/31".into(),
            host_ipv6: None,
            host_ipv6_route: None,
            vni: Some(2000),
            l3_vni: Some(200),
            gateway_cidrs: vec!["10.0.2.0/31".into()],
            ipv6_port_config: None,
            vpc_prefixes: vec!["10.0.2.0/24".into()],
            vpc_peer_prefixes: vec!["10.0.1.0/24".into()],
            vpc_peer_vnis: vec![100],
            svi_ip: Some("10.0.2.254".into()),
            tenant_vrf_loopback_ip: Some("10.0.0.3".into()),
            is_l2_segment: false,
            is_phy: false,
            is_service: false,
            network_security_group_id: None,
            routing_profile: None,
            interface_routing_profile: None,
        });

        // Render both VPCs and inspect the routing and ACL surfaces independently.
        let output = build(conf).expect("build should succeed");
        let documents: serde_yaml::Value =
            serde_yaml::from_str(&output).expect("output should have unique YAML keys");
        assert!(
            !has_null_leaf(&documents),
            "removed FNN ACLs must not leave null YAML mappings:\n\n{output}"
        );
        let set = &documents
            .as_sequence()
            .expect("output should be YAML documents")[1]["set"];

        // Every VRF gets every prefix boundary supplied by Core. In particular,
        // neither child route may disappear beneath its parent route.
        let isolation_distance = FNN_VPC_ISOLATION_ROUTE_DISTANCE.to_string();
        for (vrf, peer_route_target) in [("vpc_100", "11414:200"), ("vpc_200", "11414:100")] {
            let static_routes = &set["vrf"][vrf]["router"]["static"];
            assert_eq!(
                static_routes
                    .as_mapping()
                    .expect("static routes should be a mapping")
                    .len(),
                4
            );
            assert_eq!(
                static_routes["10.0.0.0/8"]["address-family"].as_str(),
                Some("ipv4-unicast")
            );
            assert_eq!(
                static_routes["fd00::/32"]["address-family"].as_str(),
                Some("ipv6-unicast")
            );
            for prefix in ["10.0.0.0/8", "10.2.0.0/24", "fd00::/32", "fd00:2::/48"] {
                assert_eq!(
                    static_routes[prefix]["distance"][&isolation_distance]["via"]["blackhole"]
                        ["type"]
                        .as_str(),
                    Some("blackhole")
                );
            }
            assert!(
                !set["vrf"][vrf]["router"]["bgp"]["route-import"]["from-evpn"]["route-target"]
                    [peer_route_target]
                    .is_null(),
                "{vrf} should import its peer VPC route target"
            );
        }

        // FNN no longer relies on either peer permits or site-fabric deny ACLs.
        for acl_name in yaml_mapping_keys(&set["acl"]) {
            assert!(!acl_name.starts_with("p0009_"));
            assert!(!acl_name.starts_with("p0010_"));
        }
        for interface in ["pf0vf0_if", "pf0vf1_if"] {
            for acl_name in yaml_mapping_keys(&set["interface"][interface]["acl"]) {
                assert!(!acl_name.starts_with("p0009_"));
                assert!(!acl_name.starts_with("p0010_"));
            }
        }

        // Open isolation leaves the same site roots routable and emits no static map.
        let mut open_conf = dual_stack_fnn_config();
        open_conf.use_vpc_isolation = false;
        let output = build(open_conf).expect("open FNN build should succeed");
        let documents: serde_yaml::Value =
            serde_yaml::from_str(&output).expect("open FNN output should be valid YAML");
        assert!(
            documents.as_sequence().expect("output should be YAML documents")[1]["set"]["vrf"]
                ["vpc_100"]["router"]["static"]
                .is_null()
        );
    }

    /// Proves port-local policies keep the interface ACL mapping present even
    /// when FNN has no global deny-prefix or override ACLs.
    #[test]
    fn test_build_fnn_interface_acl_gate_covers_port_local_policies() {
        let cases: &[(&str, bool, bool, &[&str])] = &[
            // An NSG is attached per interface, so it must create the mapping
            // even when no site-wide ACL supplies one.
            (
                "network security group only",
                true,
                false,
                &[
                    "p0005_0_security_group_ipv4_host_egress",
                    "p0005_0_security_group_ipv6_host_egress",
                    "p0005_0_security_group_ipv4_host_ingress",
                    "p0005_0_security_group_ipv6_host_ingress",
                ],
            ),
            // L2 DHCP protection is also interface-local, but exercises a
            // different disjunct and renders only its flood-prevention ACL.
            ("L2 segment only", false, true, &["dhcp_flood_prevention"]),
        ];

        for (scenario, has_nsg, is_l2_segment, expected_acl_names) in cases {
            // Remove every global ACL input so the selected port-local policy
            // is the only reason the interface mapping can exist.
            let mut conf = dual_stack_fnn_config();
            let port = &mut conf.ct_port_configs[0];
            port.is_l2_segment = *is_l2_segment;
            if *has_nsg {
                let nsg_id = "interface-only-nsg".to_string();
                port.network_security_group_id = Some(nsg_id.clone());
                conf.network_security_groups = vec![NetworkSecurityGroup {
                    id: nsg_id,
                    stateful_egress: false,
                    rules: vec![],
                }];
            }

            // Parse the real rendered YAML because a bare `acl:` key would
            // otherwise look present while remaining unusable by NVUE.
            let output = build(conf).expect(scenario);
            let documents: serde_yaml::Value =
                serde_yaml::from_str(&output).expect("output should be valid YAML");
            assert!(
                !has_null_leaf(&documents),
                "{scenario} rendered a null config leaf:\n\n{output}"
            );
            let interface_acl =
                &documents.as_sequence().unwrap()[1]["set"]["interface"]["pf0vf0_if"]["acl"];
            let expected = expected_acl_names
                .iter()
                .map(|name| (*name).to_string())
                .collect();

            // Exact keys distinguish a working local attachment from a map
            // accidentally populated by another policy family.
            assert_eq!(yaml_mapping_keys(interface_acl), expected, "{scenario}");
        }
    }

    /// Verifies FNN renders IPv6 connection tracking only with HBN support and NSG opt-in,
    /// preserving the default ingress deny and stateless behavior of other egress rules.
    #[test]
    fn test_build_fnn_ipv6_stateful_nsg() {
        // An explicit destination port makes the IPv6 TCP permit eligible for tracking.
        let permit = NetworkSecurityGroupRule::try_from(&rpc::ResolvedNetworkSecurityGroupRule {
            rule: Some(rpc::NetworkSecurityGroupRuleAttributes {
                direction: rpc::NetworkSecurityGroupRuleDirection::NsgRuleDirectionEgress.into(),
                ipv6: true,
                dst_port_start: Some(443),
                dst_port_end: Some(443),
                protocol: rpc::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                action: rpc::NetworkSecurityGroupRuleAction::NsgRuleActionPermit.into(),
                ..Default::default()
            }),
            src_prefixes: vec!["2001:db8::1/128".into()],
            dst_prefixes: vec!["::/0".into()],
        })
        .expect("valid IPv6 egress permit");

        // Keep a port-matched deny and a portless permit to exercise the exclusions.
        let deny = NetworkSecurityGroupRule {
            priority: 1,
            action: "deny".into(),
            ..permit.clone()
        };
        let portless = NetworkSecurityGroupRule {
            priority: 2,
            dst_port_start: None,
            dst_port_end: None,
            can_be_stateful: false,
            ..permit.clone()
        };
        let stateful = serde_yaml::to_value(serde_json::json!([
            {"new": {}, "established": {}},
            {"action": {"permit": {}}, "match": {"ip": {"protocol": "tcp"}, "conntrack": {"established": {}}}},
            {"action": {"permit": {}}, "match": {"ip": {"protocol": "udp"}, "conntrack": {"established": {}}}}
        ]))
        .expect("valid stateful ACL matches");
        let stateless = serde_yaml::Value::Sequence(vec![serde_yaml::Value::Null; 3]);

        value_scenarios!(run = |(version, site_enabled, stateful_egress): (Option<&str>, bool, bool)| {
            // Attach one NSG to the FNN host representor with the requested stateful settings.
            let mut conf = dual_stack_fnn_config();
            conf.ct_port_configs[0].network_security_group_id = Some("tenant-nsg".into());
            conf.hbn_version = version.map(str::to_owned);
            conf.stateful_acls_enabled = site_enabled;
            conf.network_security_groups = vec![NetworkSecurityGroup {
                id: "tenant-nsg".into(),
                stateful_egress,
                rules: vec![permit.clone(), deny.clone(), portless.clone()],
            }];

            // Render the config that NVUE receives and inspect both host ACLs.
            let output = build(conf).expect("FNN stateful NSG should render");
            let documents: serde_yaml::Value =
                serde_yaml::from_str(&output).expect("rendered NVUE YAML");
            let acl = &documents[1]["set"]["acl"];
            let egress = &acl["p0005_0_security_group_ipv6_host_egress"]["rule"];
            let ingress = &acl["p0005_0_security_group_ipv6_host_ingress"]["rule"];

            // Only the eligible permit may track connections, and unmatched ingress stays denied.
            assert!(egress["2001"]["match"]["conntrack"].is_null());
            assert!(egress["2002"]["match"]["conntrack"].is_null());
            assert!(ingress["65535"]["action"]["deny"].is_mapping());
            serde_yaml::Value::Sequence(vec![
                egress["2000"]["match"]["conntrack"].clone(),
                ingress["65532"].clone(),
                ingress["65533"].clone(),
            ])
        };
            // The first supported release also arrives as a container tag.
            "minimum HBN container version" {
                (Some("3.6.0-doca3.6.0"), true, true) => stateful.clone(),
            }
            // A different metadata suffix must leave the HBN release comparison intact.
            "different HBN tag metadata" {
                (Some("3.6.0+image.42"), true, true) => stateful.clone(),
            }
            // The NVUE build version has no DOCA suffix.
            "supported NVUE build version" { (Some("3.6.1"), true, true) => stateful }
            // Older DPUs can receive the same NSG without IPv6 conntrack.
            "older HBN" { (Some("3.5.0-doca3.5.0"), true, true) => stateless.clone() }
            // The renderer may be called without a version, such as from write nvue.
            "missing HBN version" { (None, true, true) => stateless.clone() }
            // A capable DPU cannot enable conntrack when the site disables stateful ACLs.
            "site disables stateful ACLs" { (Some("3.6.1"), false, true) => stateless.clone() }
            // A DPU with reflexive ACLs enabled still needs the NSG's opt-in.
            "NSG disables stateful egress" { (Some("3.6.1"), true, false) => stateless }
        );
    }

    /// Verifies the admin-only IPv6 containment policies deny only DHCPv6 and
    /// router-discovery traffic that could cross the stretched VNI boundary.
    #[test]
    fn test_build_fnn_admin_ipv6_overlay_containment_acl_bodies() {
        let mut conf = dual_stack_fnn_config();
        conf.use_admin_network = true;
        conf.ct_port_configs[0].is_l2_segment = true;

        let output = build(conf).expect("admin IPv6 containment should render");
        let documents: serde_yaml::Value =
            serde_yaml::from_str(&output).expect("output should be valid YAML");
        let acl = &documents.as_sequence().expect("two YAML documents")[1]["set"]["acl"];

        assert_eq!(
            acl["admin_ipv6_host_to_overlay_flood_prevention"],
            serde_yaml::from_str::<serde_yaml::Value>(
                r#"rule:
  '10':
    action:
      deny: {}
    hw-offload: off
    match:
      ip:
        dest-ip: ff02::1:2
        dest-port:
          '547': {}
        protocol: udp
        source-port:
          '546': {}
  '20':
    action:
      deny: {}
    hw-offload: off
    match:
      ip:
        icmpv6-type: router-solicitation
        protocol: icmpv6
type: ipv6
"#,
            )
            .expect("expected inbound ACL should be valid YAML")
        );
        assert_eq!(
            acl["admin_ipv6_overlay_to_host_flood_prevention"],
            serde_yaml::from_str::<serde_yaml::Value>(
                r#"rule:
  '20':
    action:
      deny: {}
    hw-offload: off
    match:
      ip:
        icmpv6-type: router-advertisement
        protocol: icmpv6
type: ipv6
"#,
            )
            .expect("expected outbound ACL should be valid YAML")
        );
    }

    /// `write nvue` accepts several admin ports in one VPC. An IPv6-only port
    /// must not remove another port's IPv4 route or add an empty route key.
    #[test]
    fn test_build_fnn_admin_host_routes_accumulate_across_ports() {
        value_scenarios!(run = |ipv4_first: bool| {
            let mut conf = minimal_nvue_config();
            conf.is_fnn = true;
            conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
            conf.use_admin_network = true;
            conf.ct_routing_profile = Some(minimal_fnn_routing_profile());
            // Keep one physical port for the DPU-OS FMDS interface.
            conf.ct_port_configs = vec![
                PortConfig {
                    host_route: "10.0.1.2/32".into(),
                    l3_vni: Some(100),
                    svi_ip: Some("10.0.1.3/24".into()),
                    ..phy_port_config(100)
                },
                PortConfig {
                    interface_name: "pf0vf0_if".into(),
                    is_phy: false,
                    host_ip: String::new(),
                    host_route: String::new(),
                    host_ipv6: Some("2001:db8::3".into()),
                    host_ipv6_route: Some("2001:db8::3/128".into()),
                    vni: Some(1001),
                    l3_vni: Some(100),
                    gateway_cidrs: vec![],
                    svi_ip: None,
                    ipv6_port_config: Some(Ipv6PortConfig {
                        gateway_cidrs: vec!["2001:db8::/64".into()],
                        svi_ip: Some("2001:db8::2/64".into()),
                        router_advertisement: None,
                    }),
                    ..phy_port_config(101)
                },
            ];
            if !ipv4_first {
                conf.ct_port_configs.reverse();
            }

            let output = build(conf).expect("mixed admin ports should render");
            let documents: serde_yaml::Value =
                serde_yaml::from_str(&output).expect("output should be valid YAML");
            let router = &documents.as_sequence().expect("two YAML documents")[1]["set"]
                ["vrf"]["vpc_100"]["router"];
            let address_families = &router["bgp"]["address-family"];

            (
                yaml_mapping_keys(&router["static"]),
                yaml_mapping_keys(&address_families["ipv4-unicast"]["network"]),
                yaml_mapping_keys(&address_families["ipv6-unicast"]["network"]),
            )
        };
            // A later IPv6-only port must preserve IPv4 support recorded by the first port.
            "IPv6-only port preserves an earlier IPv4 host route" {
                true => (
                    address_set(&["10.0.1.2/32", "2001:db8::3/128"]),
                    address_set(&["10.0.1.2/32"]),
                    address_set(&["2001:db8::3/128"]),
                ),
            }

            // An IPv6-only first port must not prevent a later port from enabling IPv4 routes.
            "IPv4 port adds a route after an IPv6-only port" {
                false => (
                    address_set(&["10.0.1.2/32", "2001:db8::3/128"]),
                    address_set(&["10.0.1.2/32"]),
                    address_set(&["2001:db8::3/128"]),
                ),
            }
        );
    }

    /// Verifies ETV advances site and deny rules only beyond permits in their respective
    /// tenant-wide ACL mappings, because those policies do not share their rule keys.
    #[test]
    fn test_build_scopes_etv_site_and_deny_indices_to_each_acl() {
        // Occupy ETV permit indices through 1001 in both tenant-wide policies.
        let mut conf = dual_stack_fnn_config();
        conf.is_fnn = false;
        conf.vpc_virtualization_type = VpcVirtualizationType::EthernetVirtualizer;
        conf.ct_routing_profile = None;
        conf.site_fabric_prefixes = vec!["192.0.2.0/24".into()];
        conf.deny_prefixes = vec!["198.51.100.0/24".into()];
        conf.ct_port_configs[0].vpc_prefixes = (0..992)
            .map(|index| format!("10.{}.{}.0/24", index / 256, index % 256))
            .collect();

        // Render and inspect the two independent ETV ACL mappings.
        let output = build(conf).expect("build should succeed");
        let documents: serde_yaml::Value =
            serde_yaml::from_str(&output).expect("output should have unique YAML keys");
        let acl = &documents.as_sequence().unwrap()[1]["set"]["acl"];

        // Both policies may independently use 1002 after their common permit range.
        assert_eq!(
            acl["p0010_vpc_isolation_ipv4"]["rule"]["1002"]["match"]["ip"]["dest-ip"].as_str(),
            Some("192.0.2.0/24")
        );
        assert_eq!(
            acl["p0000_deny_prefixes_ipv4"]["rule"]["1002"]["match"]["ip"]["dest-ip"].as_str(),
            Some("198.51.100.0/24")
        );
    }

    #[test]
    fn test_build_fnn_dual_stack_interface() {
        let mut conf = dual_stack_fnn_config();
        conf.ct_routing_profile
            .as_mut()
            .expect("fixture should have a routing profile")
            .leak_tenant_host_routes_to_underlay = true;
        assert_build_matches_golden(
            conf,
            include_str!("../templates/tests/nvue_build_fnn_dual_stack.yaml.expected"),
        );
    }

    /// Verifies repeated discovered resolvers produce one stable FRR command,
    /// because redundant RDNSS options add no guest-visible information.
    #[test]
    fn test_build_fnn_deduplicates_rdnss_commands() {
        let mut conf = dual_stack_fnn_config();
        let router_advertisement = conf.ct_port_configs[0]
            .ipv6_port_config
            .as_mut()
            .expect("fixture should have an IPv6 port config")
            .router_advertisement
            .as_mut()
            .expect("fixture should advertise an IPv6 prefix");
        router_advertisement.rdnss_servers = vec![
            "2001:db8::53".parse().unwrap(),
            "2001:db8::54".parse().unwrap(),
            "2001:db8::53".parse().unwrap(),
        ];

        // Render through the complete NVUE template so the snippet's YAML
        // representation is covered along with the FRR command text.
        let output = build(conf).expect("build should succeed");
        let docs: serde_yaml::Value = serde_yaml::from_str(&output).expect("valid YAML");
        let snippet = docs.as_sequence().expect("two YAML documents")[1]["set"]["system"]["config"]
            ["snippet"]["frr.conf"]
            .as_str()
            .expect("FRR snippet should be a string");

        // First-occurrence order keeps generated desired state deterministic.
        let rdnss = snippet
            .lines()
            .filter(|line| line.contains("ipv6 nd rdnss"))
            .collect::<Vec<_>>();
        assert_eq!(
            rdnss,
            [
                " ipv6 nd rdnss 2001:db8::53 1800",
                " ipv6 nd rdnss 2001:db8::54 1800",
            ]
        );
    }

    /// FMDS's connected prefix must not advertise on-link reachability or
    /// autoconfiguration to guests. The override belongs only on the container
    /// attachment that both has the IPv6 peer and sends router advertisements.
    #[test]
    fn fmds_ra_prefix_override_stays_on_the_container_attachment() {
        let peer = Some("fd00:76b9::255/127".parse().expect("FMDS IPv6 peer"));
        let tenant_ra = concat!(
            "interface pf0vf0_if vrf vpc_100\n",
            "ipv6 nd prefix 2001:db8::/127 no-autoconfig"
        );
        let metadata_prefix = "ipv6 nd prefix fd00:76b9::254/127 0 0 off-link no-autoconfig";

        scenarios!(run = |conf: NvueConfig| {
            let output = build(conf).map_err(|error| error.to_string())?;
            let docs: serde_yaml::Value =
                serde_yaml::from_str(&output).map_err(|error| error.to_string())?;
            let snippet = docs.as_sequence().expect("NVUE document sequence")[1]["set"]
                ["system"]["config"]["snippet"]["frr.conf"]
                .as_str()
                .expect("the tenant must retain router advertisements");
            Ok::<_, String>(snippet.lines()
                .map(str::trim)
                .filter(|line| line.starts_with("interface ") || line.starts_with("ipv6 nd prefix "))
                .collect::<Vec<_>>()
                .join("\n"))
        };
            // The selected routed attachment needs the override beside its tenant PIO.
            "container peer on the RA interface" {
                NvueConfig {
                    is_dpu_os: false,
                    fmds_gateway_vlan: Some(100),
                    fmds_ipv6_gateway: peer,
                    ..dual_stack_fnn_config()
                } => Yields(format!("{tenant_ra}\n{metadata_prefix}")),
            }
            // With no IPv6 opt-in there is no connected metadata prefix to override.
            "IPv6 peer omitted" {
                NvueConfig {
                    is_dpu_os: false,
                    fmds_gateway_vlan: Some(100),
                    ..dual_stack_fnn_config()
                } => Yields(tenant_ra.to_string()),
            }
            // A configured peer must not add a PIO to an unrelated tenant interface.
            "gateway VLAN does not match the RA interface" {
                NvueConfig {
                    is_dpu_os: false,
                    fmds_gateway_vlan: Some(999),
                    fmds_ipv6_gateway: peer,
                    ..dual_stack_fnn_config()
                } => Yields(tenant_ra.to_string()),
            }
            // DPU OS places its peer on the private ARM attachment, not this host link.
            "DPU OS private peer" {
                NvueConfig {
                    is_dpu_os: true,
                    fmds_gateway_vlan: Some(100),
                    fmds_ipv6_gateway: peer,
                    ..dual_stack_fnn_config()
                } => Yields(tenant_ra.to_string()),
            }
        );
    }

    #[test]
    fn test_build_fnn_ipv6_only_interface() {
        let mut conf = dual_stack_fnn_config();
        let port = conf
            .ct_port_configs
            .first_mut()
            .expect("fixture should have a port");
        port.host_ip.clear();
        port.host_route.clear();
        port.gateway_cidrs.clear();
        port.host_ipv6 = Some(String::new());
        port.host_ipv6_route = None;
        port.svi_ip = None;
        let ipv6 = port
            .ipv6_port_config
            .as_mut()
            .expect("fixture should have an IPv6 port config");
        ipv6.gateway_cidrs = vec!["2001:db8::/64".into()];
        let router_advertisement = ipv6
            .router_advertisement
            .as_mut()
            .expect("fixture should advertise an IPv6 prefix");
        router_advertisement.prefix = "2001:db8::/64".into();
        router_advertisement.mode = Ipv6RouterAdvertisementMode::Slaac;
        router_advertisement.rdnss_servers.clear();
        port.vpc_prefixes
            .retain(|prefix| matches!(prefix.parse::<IpNet>(), Ok(IpNet::V6(_))));

        let vlan = conf
            .ct_access_vlans
            .first_mut()
            .expect("fixture should have an access VLAN");
        vlan.ip.clear();
        vlan.network.clear();
        vlan.ipv6_vlan_config
            .as_mut()
            .expect("fixture should have an IPv6 VLAN config")
            .ip
            .clear();

        let output = build(conf).expect("build should succeed");
        let docs: serde_yaml::Value =
            serde_yaml::from_str(&output).expect("output should be valid YAML");
        let set = &docs.as_sequence().unwrap()[1]["set"];

        assert_eq!(
            yaml_mapping_keys(&set["interface"]["pf0vf0_if"]["ip"]["address"]),
            address_set(&["2001:db8::/64"]),
        );
        let snippet = set["system"]["config"]["snippet"]["frr.conf"]
            .as_str()
            .expect("SLAAC should render an FRR snippet");
        assert!(snippet.contains("interface pf0vf0_if vrf vpc_100"));
        assert!(snippet.contains(" ipv6 nd prefix 2001:db8::/64\n"));
        assert!(snippet.contains(" ipv6 nd other-config-flag"));
        assert!(snippet.contains(" ipv6 nd ra-lifetime 1800"));
        assert!(snippet.contains(" no ipv6 nd managed-config-flag"));
        assert!(
            !snippet.contains("no-autoconfig") && !snippet.contains("ipv6 nd rdnss"),
            "SLAAC must set A=1 and M=0 without advertising absent resolvers"
        );
        let bgp = &set["vrf"]["vpc_100"]["router"]["bgp"];
        assert!(
            bgp.get("neighbor").is_none(),
            "interface with no host address must omit the empty neighbor map"
        );
        assert!(
            !has_null_leaf(&docs),
            "interface with no host address rendered a null config leaf:\n\n{output}"
        );
    }

    #[test]
    fn test_build_fnn_dual_stack_l2_interface() {
        let mut conf = dual_stack_fnn_config();
        let port = conf
            .ct_port_configs
            .first_mut()
            .expect("fixture should have a port");
        port.is_l2_segment = true;
        port.gateway_cidrs = vec!["10.0.1.1/24".into()];
        port.svi_ip = Some("10.0.1.2".into());
        let ipv6 = port
            .ipv6_port_config
            .as_mut()
            .expect("fixture should have IPv6 port config");
        ipv6.gateway_cidrs = vec!["2001:db8::1/64".into()];
        ipv6.svi_ip = Some("2001:db8::2".into());
        // Tenant L2 construction never supplies validated RA desired state.
        ipv6.router_advertisement = None;

        let output = build(conf).expect("build should succeed");
        let docs: serde_yaml::Value =
            serde_yaml::from_str(&output).expect("output should be valid YAML");
        let vlan = &docs.as_sequence().unwrap()[1]["set"]["interface"]["vlan100"];

        assert_eq!(
            yaml_mapping_keys(&vlan["ip"]["address"]),
            address_set(&["10.0.1.2", "2001:db8::2"]),
        );
        assert!(docs.as_sequence().unwrap()[1]["set"]["system"]["config"]["snippet"].is_null());
        assert_eq!(
            yaml_mapping_keys(&vlan["ip"]["vrr"]["address"]),
            address_set(&["10.0.1.1/24", "2001:db8::1/64"]),
        );
    }

    /// Verifies complete desired-state rendering replaces an advertised prefix
    /// and removes the FRR snippet when IPv6 is withdrawn.
    #[test]
    fn test_build_fnn_replaces_and_removes_tenant_ra() {
        // A replacement must contain only the newly allocated prefix.
        let mut replacement = dual_stack_fnn_config();
        let port = &mut replacement.ct_port_configs[0];
        port.host_ipv6 = Some("2001:db8:1::1".to_string());
        port.host_ipv6_route = Some("2001:db8:1::1/128".to_string());
        let ipv6 = port
            .ipv6_port_config
            .as_mut()
            .expect("fixture should have IPv6 port config");
        ipv6.gateway_cidrs = vec!["2001:db8:1::/127".to_string()];
        ipv6.router_advertisement
            .as_mut()
            .expect("fixture should have tenant RA")
            .prefix = "2001:db8:1::/127".to_string();
        let output = build(replacement).expect("replacement should render");
        let docs: serde_yaml::Value = serde_yaml::from_str(&output).expect("valid YAML");
        let snippet = docs.as_sequence().expect("two YAML documents")[1]["set"]["system"]["config"]
            ["snippet"]["frr.conf"]
            .as_str()
            .expect("replacement should retain RA");
        assert!(snippet.contains("ipv6 nd prefix 2001:db8:1::/127 no-autoconfig"));
        assert!(!snippet.contains("2001:db8::/127"));

        // Removing IPv6 input must omit the complete desired RA/RDNSS subtree.
        let mut removal = dual_stack_fnn_config();
        let port = &mut removal.ct_port_configs[0];
        port.host_ipv6 = None;
        port.host_ipv6_route = None;
        port.ipv6_port_config = None;
        let output = build(removal).expect("removal should render");
        let docs: serde_yaml::Value = serde_yaml::from_str(&output).expect("valid YAML");
        assert!(docs.as_sequence().expect("two YAML documents")[1]["set"]["system"]["config"]
            ["snippet"]
            .is_null());
    }

    #[test]
    fn test_build_etv_dual_stack_interface() {
        let mut conf = dual_stack_fnn_config();
        conf.is_fnn = false;
        conf.vpc_virtualization_type = VpcVirtualizationType::EthernetVirtualizer;
        conf.ct_routing_profile = None;

        let output = build(conf).expect("build should succeed");
        let docs: serde_yaml::Value =
            serde_yaml::from_str(&output).expect("output should be valid YAML");
        let addresses =
            &docs.as_sequence().unwrap()[1]["set"]["interface"]["vlan100"]["ip"]["address"];

        assert_eq!(
            yaml_mapping_keys(addresses),
            address_set(&["10.0.1.0/31", "2001:db8::0/127"]),
        );
    }

    struct FnnUnderlayLeakRow {
        leak_tenant_host_routes_to_underlay: bool,
        include_ipv6: bool,
        is_l2_segment: bool,
    }

    #[derive(Debug, PartialEq)]
    struct FnnUnderlayLeakResult {
        interface_addresses: BTreeSet<String>,
        has_ipv4_leak_rule: bool,
        ipv4_leak_prefixes: BTreeSet<String>,
        has_ipv6_leak_rule: bool,
        ipv6_leak_prefixes: BTreeSet<String>,
    }

    #[test]
    fn test_build_fnn_underlay_leaks_follow_profile_and_address_family() {
        value_scenarios!(run = |row: FnnUnderlayLeakRow| {
            let mut conf = dual_stack_fnn_config();
            conf.ct_routing_profile
                .as_mut()
                .expect("fixture should have a routing profile")
                .leak_tenant_host_routes_to_underlay =
                row.leak_tenant_host_routes_to_underlay;
            let port = conf
                .ct_port_configs
                .first_mut()
                .expect("fixture should have a port");
            port.is_l2_segment = row.is_l2_segment;
            if row.is_l2_segment {
                port.ipv6_port_config
                    .as_mut()
                    .expect("fixture should have IPv6 port config")
                    .gateway_cidrs = vec!["2001:db8::/64".into()];
            }
            if !row.include_ipv6 {
                port.host_ipv6 = None;
                port.host_ipv6_route = None;
                port.ipv6_port_config = None;
                conf.ct_access_vlans
                    .first_mut()
                    .expect("fixture should have an access VLAN")
                    .ipv6_vlan_config = None;
            }

            let output = build(conf).expect("build should succeed");
            let docs: serde_yaml::Value =
                serde_yaml::from_str(&output).expect("output should be valid YAML");
            let set = &docs.as_sequence().unwrap()[1]["set"];
            let prefix_lists = &set["router"]["policy"]["prefix-list"];
            let ipv4_leak_rule =
                &prefix_lists["ALLOW_TO_UNDERLAY_PREFIX_LIST"]["rule"]["65002"];
            let ipv6_prefix_list = &prefix_lists["ALLOW_TO_UNDERLAY_PREFIX_LIST_IPV6"];
            let ipv6_leak_rule = &ipv6_prefix_list["rule"]["65002"];
            assert_eq!(
                ipv6_prefix_list["rule"]["65535"]["action"].as_str(),
                Some("deny"),
                "IPv6 underlay prefix list should retain its default deny",
            );
            assert!(
                ipv6_prefix_list["rule"]["65535"]["match"]["any"]
                    .as_mapping()
                    .is_some(),
                "IPv6 default deny should match any route",
            );

            FnnUnderlayLeakResult {
                interface_addresses: if row.is_l2_segment {
                    yaml_mapping_keys(&set["interface"]["vlan100"]["ip"]["vrr"]["address"])
                } else {
                    yaml_mapping_keys(&set["interface"]["pf0vf0_if"]["ip"]["address"])
                },
                has_ipv4_leak_rule: !ipv4_leak_rule.is_null(),
                ipv4_leak_prefixes: yaml_mapping_keys(&ipv4_leak_rule["match"]),
                has_ipv6_leak_rule: !ipv6_leak_rule.is_null(),
                ipv6_leak_prefixes: yaml_mapping_keys(&ipv6_leak_rule["match"]),
            }
        };
            "the routing profile and interface family select leak rules" {
                FnnUnderlayLeakRow {
                    leak_tenant_host_routes_to_underlay: false,
                    include_ipv6: true,
                    is_l2_segment: false,
                } => FnnUnderlayLeakResult {
                    interface_addresses: address_set(&["10.0.1.0/31", "2001:db8::0/127"]),
                    has_ipv4_leak_rule: false,
                    ipv4_leak_prefixes: address_set(&[]),
                    has_ipv6_leak_rule: false,
                    ipv6_leak_prefixes: address_set(&[]),
                },
                FnnUnderlayLeakRow {
                    leak_tenant_host_routes_to_underlay: true,
                    include_ipv6: true,
                    is_l2_segment: false,
                } => FnnUnderlayLeakResult {
                    interface_addresses: address_set(&["10.0.1.0/31", "2001:db8::0/127"]),
                    has_ipv4_leak_rule: true,
                    ipv4_leak_prefixes: address_set(&["10.0.1.0/31"]),
                    has_ipv6_leak_rule: true,
                    ipv6_leak_prefixes: address_set(&["2001:db8::0/127"]),
                },
                FnnUnderlayLeakRow {
                    leak_tenant_host_routes_to_underlay: true,
                    include_ipv6: false,
                    is_l2_segment: false,
                } => FnnUnderlayLeakResult {
                    interface_addresses: address_set(&["10.0.1.0/31"]),
                    has_ipv4_leak_rule: true,
                    ipv4_leak_prefixes: address_set(&["10.0.1.0/31"]),
                    has_ipv6_leak_rule: false,
                    ipv6_leak_prefixes: address_set(&[]),
                },
                FnnUnderlayLeakRow {
                    leak_tenant_host_routes_to_underlay: true,
                    include_ipv6: true,
                    is_l2_segment: true,
                } => FnnUnderlayLeakResult {
                    interface_addresses: address_set(&["10.0.1.0/31", "2001:db8::/64"]),
                    has_ipv4_leak_rule: true,
                    ipv4_leak_prefixes: address_set(&["10.0.1.0/31"]),
                    has_ipv6_leak_rule: true,
                    ipv6_leak_prefixes: address_set(&["2001:db8::1/128"]),
                },
            }
        );
    }

    #[test]
    fn test_build_fnn_l2_slaac_does_not_leak_shared_ipv6_prefix() {
        let mut conf = dual_stack_fnn_config();
        conf.ct_routing_profile
            .as_mut()
            .expect("fixture should have a routing profile")
            .leak_tenant_host_routes_to_underlay = true;
        let port = conf
            .ct_port_configs
            .first_mut()
            .expect("fixture should have a port");
        port.is_l2_segment = true;
        port.host_ipv6 = Some(String::new());
        port.host_ipv6_route = Some("2001:db8::/64".into());
        port.ipv6_port_config
            .as_mut()
            .expect("fixture should have IPv6 port config")
            .gateway_cidrs = vec!["2001:db8::/64".into()];

        let output = build(conf).expect("build should succeed");
        let docs: serde_yaml::Value = serde_yaml::from_str(&output).expect("valid YAML");
        let set = &docs.as_sequence().expect("two YAML documents")[1]["set"];
        let prefix_lists = &set["router"]["policy"]["prefix-list"];

        assert!(
            !prefix_lists["ALLOW_TO_UNDERLAY_PREFIX_LIST"]["rule"]["65002"].is_null(),
            "the enabled routing profile should still leak the IPv4 route"
        );
        assert!(
            prefix_lists["ALLOW_TO_UNDERLAY_PREFIX_LIST_IPV6"]["rule"]["65002"].is_null(),
            "SLAAC's shared L2 /64 is not an assigned host route"
        );
    }

    /// `serde_yaml::Value::Null` indicates a YAML key with no value (i.e. a
    /// bare `key:` followed by nothing). In cases like this, YAML parsing fails,
    /// and NVUE subsequently rejects with something like `Error: 'set' operation
    /// values must not be 'null'`.
    /// This helper exists so we can check for empty leaf renderings in general for
    /// any tests that would like to check for such a situation.
    fn has_null_leaf(v: &serde_yaml::Value) -> bool {
        match v {
            serde_yaml::Value::Null => true,
            serde_yaml::Value::Mapping(m) => m.values().any(has_null_leaf),
            serde_yaml::Value::Sequence(s) => s.iter().any(has_null_leaf),
            _ => false,
        }
    }

    /// When a DPU has no tenant VPCs assigned, the rendered FNN YAML must contain
    /// no null config leaves (like a `list:` with no entries, or `from-vrf:` with
    /// no subsequent config, etc).
    #[test]
    fn test_build_fnn_with_no_vpcs_emits_no_yaml_nulls() {
        let mut conf = minimal_nvue_config();
        conf.is_fnn = true;
        conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
        // For this one, we'll intentionally leave ct_port_configs / ct_access_vlans empty
        // to ensure $tenant.Vpcs is empty in the template, and that route-import
        // blocks that would otherwise have an empty VPC VRF list are excluded.
        assert!(conf.ct_port_configs.is_empty());

        let output = build(conf).expect("build should succeed with empty ct_port_configs");
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&output).expect("rendered YAML must parse");

        assert!(
            !has_null_leaf(&parsed),
            "rendered YAML contains a null leaf:\n\n{output}"
        );
    }

    fn phy_port_config(vlan: u16) -> PortConfig {
        PortConfig {
            interface_name: "pf0hpf_if".into(),
            vlan,
            host_ip: "10.0.1.2".into(),
            host_route: "10.0.1.0/24".into(),
            host_ipv6: None,
            host_ipv6_route: None,
            vni: Some(1000),
            l3_vni: Some(100),
            gateway_cidrs: vec!["10.0.1.1/24".into()],
            vpc_prefixes: vec![],
            vpc_peer_prefixes: vec![],
            vpc_peer_vnis: vec![],
            svi_ip: Some("10.0.1.2".into()),
            tenant_vrf_loopback_ip: None,
            is_l2_segment: true,
            is_phy: true,
            is_service: false,
            network_security_group_id: None,
            routing_profile: None,
            interface_routing_profile: None,
            ipv6_port_config: None,
        }
    }

    /// Checks each enabled FMDS gateway's exact attachment and the omitted
    /// IPv6 gateway's absence, so unrelated interfaces cannot hide misplacement.
    fn assert_fmds_gateway_interface(
        output: &str,
        expected_interface: &str,
        ipv6_gateway: Option<Ipv6Network>,
    ) {
        let docs: serde_yaml::Value = serde_yaml::from_str(output).expect("rendered NVUE YAML");
        let interfaces = docs.as_sequence().expect("NVUE document sequence")[1]["set"]["interface"]
            .as_mapping()
            .expect("NVUE interfaces");
        for (address, expected_owner) in [
            ("169.254.169.253/30", Some(expected_interface)),
            (
                "fd00:76b9::255/127",
                ipv6_gateway.map(|_| expected_interface),
            ),
        ] {
            let owners: Vec<_> = interfaces
                .iter()
                .filter(|(_, interface)| !interface["ip"]["address"][address].is_null())
                .map(|(name, _)| name.as_str().expect("interface name"))
                .collect();
            assert_eq!(
                owners,
                expected_owner.into_iter().collect::<Vec<_>>(),
                "gateway {address}"
            );
        }
    }

    /// Containerized ETV puts FMDS peers on the selected SVI. IPv4 must
    /// remain available whether or not the operator enables IPv6.
    #[test]
    fn test_fmds_gateway_etv_container_mode_emits_address() {
        scenarios!(run = |gateway: Option<Ipv6Network>| {
            let mut conf = minimal_nvue_config();
            conf.is_dpu_os = false;
            conf.fmds_gateway_vlan = Some(274);
            conf.fmds_ipv6_gateway = gateway;
            conf.ct_port_configs = vec![phy_port_config(274)];
            let output = build(conf).map_err(|error| error.to_string())?;
            assert_fmds_gateway_interface(&output, "vlan274", gateway);
            Ok::<_, String>(())
        };
            // IPv4 placement cannot depend on the optional IPv6 template block.
            "IPv4 only" { None => Yields(()) }
            // Enabling IPv6 adds its peer at the same SVI without moving IPv4.
            "IPv6 enabled" {
                Some("fd00:76b9::255/127".parse().expect("FMDS peer")) => Yields(()),
            }
        );
    }

    /// DPU OS uses its dedicated ARM attachment for both peers, even when
    /// a container-mode VLAN is supplied. Neither peer belongs on the host SVI.
    #[test]
    fn test_fmds_gateway_etv_dpu_os_mode_uses_arm_attachment() {
        let mut conf = minimal_nvue_config();
        conf.is_dpu_os = true;
        conf.hbn_version = Some("2.3.0-doca2.8.0".into());
        conf.fmds_ipv6_gateway = Some("fd00:76b9::255/127".parse().expect("FMDS peer"));
        // Even if fmds_gateway_vlan is accidentally set, DPU-OS mode must ignore it.
        conf.fmds_gateway_vlan = Some(274);
        conf.ct_port_configs = vec![phy_port_config(274)];
        let gateway = conf.fmds_ipv6_gateway;
        let output = build(conf).expect("build should succeed");
        assert_fmds_gateway_interface(&output, "pf0dpu1_if", gateway);
    }

    /// An unmatched FMDS VLAN must not put either peer on an unrelated SVI;
    /// a warning permits rendering the remaining configuration.
    #[test]
    fn test_fmds_gateway_vlan_not_in_port_configs_still_builds() {
        let mut conf = minimal_nvue_config();
        conf.is_dpu_os = false;
        conf.fmds_gateway_vlan = Some(999); // no port has vlan 999
        conf.fmds_ipv6_gateway = Some("fd00:76b9::255/127".parse().expect("FMDS peer"));
        conf.ct_port_configs = vec![phy_port_config(274)];
        // Should succeed (just logs an error, does not fail the build).
        let output = build(conf).expect("build should succeed even when vlan is missing");
        assert!(
            !output.contains("169.254.169.253/30"),
            "mismatched vlan should not produce FMDS address in output"
        );
        assert!(!output.contains("fd00:76b9::255/127"));
    }

    // fmds_gateway_vlan=None should never emit the FMDS gateway address.
    #[test]
    fn test_fmds_gateway_none_emits_no_address() {
        let mut conf = minimal_nvue_config();
        conf.is_dpu_os = false;
        conf.fmds_gateway_vlan = None;
        conf.ct_port_configs = vec![phy_port_config(274)];
        let output = build(conf).expect("build should succeed");
        assert!(
            !output.contains("169.254.169.253/30"),
            "no fmds_gateway_vlan should not produce FMDS address in output"
        );
    }

    fn minimal_fnn_routing_profile() -> RoutingProfile {
        RoutingProfile {
            route_targets_on_exports_by_prefix: vec![],
            tenant_leak_communities_accepted: false,
            leak_default_route_from_underlay: false,
            leak_tenant_host_routes_to_underlay: false,
            route_target_imports: vec![],
            route_targets_on_exports: vec![],
            accepted_leaks_from_underlay: vec![],
            allowed_anycast_prefixes: vec![],
        }
    }

    /// Containerized FNN L2 uses the selected SVI for FMDS peers, with IPv4
    /// available independently of the IPv6 opt-in.
    #[test]
    fn test_fmds_gateway_fnn_container_mode_emits_address() {
        scenarios!(run = |gateway: Option<Ipv6Network>| {
            let mut conf = minimal_nvue_config();
            conf.is_fnn = true;
            conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
            conf.is_dpu_os = false;
            conf.fmds_gateway_vlan = Some(274);
            conf.fmds_ipv6_gateway = gateway;
            conf.ct_routing_profile = Some(minimal_fnn_routing_profile());
            conf.ct_port_configs = vec![phy_port_config(274)];
            let output = build(conf).map_err(|error| error.to_string())?;
            assert_fmds_gateway_interface(&output, "vlan274", gateway);
            Ok::<_, String>(())
        };
            // The SVI must retain its IPv4 peer without an IPv6 opt-in.
            "IPv4 only" { None => Yields(()) }
            // Both families must use the selected SVI when IPv6 is enabled.
            "IPv6 enabled" {
                Some("fd00:76b9::255/127".parse().expect("FMDS peer")) => Yields(()),
            }
        );
    }

    /// Verifies container-mode NVUE rendering assigns FMDS only to the host SVI when a hidden
    /// service port uses the same VLAN number, preventing tenant service connectivity to FMDS.
    #[test]
    fn test_fmds_gateway_fnn_container_mode_excludes_service_port() {
        // Use VLAN zero for both ports because fixed service ports always carry that internal value.
        let mut conf = minimal_nvue_config();
        conf.is_fnn = true;
        conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
        conf.is_dpu_os = false;
        conf.fmds_gateway_vlan = Some(0);
        conf.fmds_ipv6_gateway = Some("fd00:76b9::255/127".parse().expect("FMDS peer"));
        conf.ct_routing_profile = Some(minimal_fnn_routing_profile());
        conf.ct_port_configs = vec![
            phy_port_config(0),
            PortConfig {
                interface_name: "iface_svc_0".into(),
                vlan: 0, // Match the host FMDS VLAN to exercise exclusion.
                host_ip: String::new(),
                host_route: String::new(),
                host_ipv6: None,
                host_ipv6_route: None,
                vni: None,
                l3_vni: Some(200),
                gateway_cidrs: vec!["192.0.2.10/31".into()],
                ipv6_port_config: None,
                vpc_prefixes: vec!["192.0.2.0/24".into()],
                vpc_peer_prefixes: vec![],
                vpc_peer_vnis: vec![],
                svi_ip: None,
                tenant_vrf_loopback_ip: None,
                is_l2_segment: false,
                is_phy: false,
                is_service: true, // Keep host-only FMDS gateways off this port.
                network_security_group_id: None,
                routing_profile: Some(minimal_fnn_routing_profile()),
                interface_routing_profile: None,
            },
        ];

        // Render the same YAML body submitted through the containerized NVUE REST path.
        let gateway = conf.fmds_ipv6_gateway;
        let output = build(conf).expect("build should succeed");

        // Both FMDS families remain owned only by the host SVI.
        assert_fmds_gateway_interface(&output, "vlan0", gateway);
    }

    /// FNN on DPU OS must keep both FMDS peers on the ARM attachment rather
    /// than the tenant SVI, regardless of a supplied container-mode VLAN.
    #[test]
    fn test_fmds_gateway_fnn_dpu_os_mode_uses_arm_attachment() {
        let mut conf = minimal_nvue_config();
        conf.is_fnn = true;
        conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
        conf.is_dpu_os = true;
        conf.fmds_gateway_vlan = Some(274);
        conf.fmds_ipv6_gateway = Some("fd00:76b9::255/127".parse().expect("FMDS peer"));
        conf.ct_routing_profile = Some(minimal_fnn_routing_profile());
        conf.ct_port_configs = vec![phy_port_config(274)];
        let gateway = conf.fmds_ipv6_gateway;
        let output = build(conf).expect("build should succeed");
        assert_fmds_gateway_interface(&output, "pf0dpu1_if", gateway);
    }

    fn l3_phy_port_config(vlan: u16) -> PortConfig {
        PortConfig {
            is_l2_segment: false,
            svi_ip: None,
            ..phy_port_config(vlan)
        }
    }

    /// Routed FNN in container mode places FMDS peers on the physical
    /// interface, since there is no SVI. IPv4 does not require an IPv6 opt-in.
    #[test]
    fn test_fmds_gateway_fnn_l3_container_mode_emits_address() {
        scenarios!(run = |gateway: Option<Ipv6Network>| {
            let mut conf = minimal_nvue_config();
            conf.is_fnn = true;
            conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
            conf.is_dpu_os = false;
            conf.fmds_gateway_vlan = Some(274);
            conf.fmds_ipv6_gateway = gateway;
            conf.ct_routing_profile = Some(minimal_fnn_routing_profile());
            conf.ct_port_configs = vec![l3_phy_port_config(274)];
            let output = build(conf).map_err(|error| error.to_string())?;
            assert_fmds_gateway_interface(&output, "pf0hpf_if", gateway);
            Ok::<_, String>(())
        };
            // The routed host interface needs its IPv4 peer even without IPv6.
            "IPv4 only" { None => Yields(()) }
            // IPv6 must use that physical interface rather than creating an SVI.
            "IPv6 enabled" {
                Some("fd00:76b9::255/127".parse().expect("FMDS peer")) => Yields(()),
            }
        );
    }

    /// Routed FNN on DPU OS still uses the ARM attachment for FMDS. Checking
    /// exact interface ownership prevents a peer on the host port from passing.
    #[test]
    fn test_fmds_gateway_fnn_l3_dpu_os_mode_uses_arm_attachment() {
        let mut conf = minimal_nvue_config();
        conf.is_fnn = true;
        conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
        conf.is_dpu_os = true;
        conf.fmds_gateway_vlan = Some(274);
        conf.fmds_ipv6_gateway = Some("fd00:76b9::255/127".parse().expect("FMDS peer"));
        conf.ct_routing_profile = Some(minimal_fnn_routing_profile());
        conf.ct_port_configs = vec![l3_phy_port_config(274)];
        let gateway = conf.fmds_ipv6_gateway;
        let output = build(conf).expect("build should succeed");
        assert_fmds_gateway_interface(&output, "pf0dpu1_if", gateway);
    }

    // FNN with an L3 Physical port and a mismatched fmds_gateway_vlan should not
    // emit the FMDS address (and should not panic).
    #[test]
    fn test_fmds_gateway_fnn_l3_vlan_mismatch_emits_nothing() {
        let mut conf = minimal_nvue_config();
        conf.is_fnn = true;
        conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
        conf.is_dpu_os = false;
        conf.fmds_gateway_vlan = Some(999); // no port has vlan 999
        conf.ct_routing_profile = Some(minimal_fnn_routing_profile());
        conf.ct_port_configs = vec![l3_phy_port_config(274)];
        let output = build(conf).expect("build should succeed even with mismatched vlan");
        assert!(
            !output.contains("169.254.169.253/30"),
            "mismatched vlan should not produce FMDS address on FNN L3 interface:\n{output}"
        );
    }

    /// FMDS's connected IPv6 prefix must stay local even when the tenant's
    /// routing profile permits all IPv6 prefixes. Without the opt-in, IPv4-only
    /// deployments must not receive an IPv6 FMDS filter.
    #[test]
    fn fmds_ipv6_prefix_is_excluded_before_export_permits() {
        value_scenarios!(run = |gateway: Option<Ipv6Network>| {
            let mut conf = minimal_nvue_config();
            conf.is_fnn = true;
            conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
            conf.fmds_ipv6_gateway = gateway;
            conf.ct_port_configs = vec![l3_phy_port_config(274)];
            // A broad operator prefix must not make the local FMDS link exportable.
            conf.ct_routing_profile = Some(RoutingProfile {
                allowed_anycast_prefixes: vec!["::/0".into()],
                ..minimal_fnn_routing_profile()
            });
            let output = build(conf).expect("render FNN policies");
            let docs: serde_yaml::Value = serde_yaml::from_str(&output).expect("NVUE YAML");
            let policy = &docs.as_sequence().expect("NVUE document sequence")[1]["set"]
                ["router"]["policy"];
            // The permits remain, but the FMDS denies have lower rule numbers.
            assert_eq!(
                policy["route-map"]["leak_to_underlay_ipv6"]["rule"]["65533"]["match"]
                    ["ip-prefix-list"].as_str(),
                Some("ALLOW_TO_UNDERLAY_PREFIX_LIST_IPV6")
            );
            assert!(
                policy["route-map"]["dpu_to_evpn"]["rule"]["11"]["action"]
                    ["permit"].is_mapping()
            );
            serde_json::json!({
                "prefix": policy["prefix-list"]["FMDS_LOCAL_PREFIX_LIST_IPV6"],
                "evpn": policy["route-map"]["dpu_to_evpn"]["rule"]["8"],
                "underlay": policy["route-map"]["leak_to_underlay_ipv6"]["rule"]["65532"],
            })
        };
            // No opt-in means no policy or connected metadata route changes.
            "IPv6 omitted" {
                None => serde_json::json!({"prefix": null, "evpn": null, "underlay": null}),
            }
            // Match the whole /127 and either /128 before broad prefix/tag permits.
            "IPv6 enabled" {
                Some("fd00:76b9::255/127".parse().expect("FMDS peer")) => serde_json::json!({
                    "prefix": {"type": "ipv6", "rule": {
                        "10": {"action": "permit", "match": {
                            "fd00:76b9::254/127": {"max-prefix-len": 128}
                        }},
                        "65535": {"action": "deny", "match": {"any": {}}}
                    }},
                    "evpn": {
                        "action": {"deny": {}},
                        "match": {"type": "ipv6", "evpn-route-type": "ip-prefix",
                            "ip-prefix-list": "FMDS_LOCAL_PREFIX_LIST_IPV6"}
                    },
                    "underlay": {
                        "action": {"deny": {}},
                        "match": {"type": "ipv6",
                            "ip-prefix-list": "FMDS_LOCAL_PREFIX_LIST_IPV6"}
                    }
                }),
            }
        );
    }

    #[test]
    fn test_fnn_no_interface_routing_profile_uses_vpc_allowed_anycast_prefixes() {
        // Build an FNN config with a VPC routing profile and no interface override.
        let mut conf = minimal_nvue_config();
        conf.is_fnn = true;
        conf.vpc_virtualization_type = VpcVirtualizationType::Fnn;
        conf.ct_routing_profile = Some(RoutingProfile {
            allowed_anycast_prefixes: vec!["192.0.2.0/24".into(), "2001:db8::/32".into()],
            ..minimal_fnn_routing_profile()
        });
        conf.ct_port_configs = vec![phy_port_config(274)];

        // Render through the template to exercise the VPC-level fallback path.
        let output = build(conf).expect("build should succeed");

        // Verify the VPC allow-list is emitted for both IPv4 and IPv6.
        assert!(
            output.contains("DPU_FROM_INSTANCE_PREFIX_LIST_vpc_100_if_10:"),
            "expected IPv4 VPC prefix-list in output:\n{output}"
        );
        assert!(output.contains("192.0.2.0/24:"));
        assert!(
            output.contains("DPU_FROM_INSTANCE_PREFIX_LIST_IPV6_vpc_100_if_10:"),
            "expected IPv6 VPC prefix-list in output:\n{output}"
        );
        assert!(output.contains("2001:db8::/32:"));
    }

    fn tray_link(
        vni: u32,
        vlan_id: u16,
        address: &str,
        public_ips: &[(&str, &str)],
    ) -> TrayInternetLink {
        let address: Ipv4Network = address.parse().unwrap();
        TrayInternetLink {
            vni,
            uplink: "p0_if".into(),
            vlan_id,
            address,
            gateway: address.network(),
            peer_asn: 65100,
            public_ips: public_ips
                .iter()
                .map(|(public, private)| PublicIpNat {
                    public_address: public.parse().unwrap(),
                    private_address: private.parse().unwrap(),
                })
                .collect(),
        }
    }

    /// The dual-stack FNN fixture with a second VPC, and a tray internet link with a public IP in
    /// each VPC.
    fn tray_internet_config() -> NvueConfig {
        let mut conf = dual_stack_fnn_config();
        conf.ct_port_configs.push(PortConfig {
            interface_name: "pf0vf1_if".into(),
            vlan: 101,
            host_ip: "10.0.2.1".into(),
            host_route: "10.0.2.0/31".into(),
            host_ipv6: None,
            host_ipv6_route: None,
            vni: Some(2000),
            l3_vni: Some(200),
            gateway_cidrs: vec!["10.0.2.0/31".into()],
            ipv6_port_config: None,
            vpc_prefixes: vec!["10.0.2.0/24".into()],
            vpc_peer_prefixes: vec![],
            vpc_peer_vnis: vec![],
            svi_ip: Some("10.0.2.254".into()),
            tenant_vrf_loopback_ip: Some("10.0.0.3".into()),
            is_l2_segment: false,
            is_phy: false,
            is_service: false,
            network_security_group_id: None,
            routing_profile: None,
            interface_routing_profile: None,
        });
        conf.tray_internet_links = vec![
            tray_link(100, 2994, "100.127.0.1/31", &[("203.0.113.25", "10.0.1.1")]),
            tray_link(200, 2995, "100.127.0.3/31", &[("203.0.113.26", "10.0.2.1")]),
        ];
        conf
    }

    #[test]
    fn test_build_fnn_tray_internet_links() {
        assert_build_matches_golden(
            tray_internet_config(),
            include_str!("../templates/tests/nvue_build_fnn_tray_internet.yaml.expected"),
        );
    }

    /// Each link translates in its own VRF, talks to the leaf there, and nothing on it reaches
    /// EVPN.
    #[test]
    fn test_build_fnn_tray_internet_links_stay_in_their_vrf() {
        let output = build(tray_internet_config()).expect("build should succeed");
        let documents: serde_yaml::Value =
            serde_yaml::from_str(&output).expect("output should have unique YAML keys");
        assert!(!has_null_leaf(&documents), "{output}");
        let set = &documents.as_sequence().expect("YAML documents")[1]["set"];

        for (vni, interface, leaf, public) in [
            (100, "p0_if.2994", "100.127.0.0", "203.0.113.25/32"),
            (200, "p0_if.2995", "100.127.0.2", "203.0.113.26/32"),
        ] {
            let vrf = format!("vpc_{vni}");
            assert_eq!(
                set["interface"][interface]["ip"]["vrf"].as_str(),
                Some(vrf.as_str())
            );
            let router = &set["vrf"][vrf.as_str()]["router"];
            let neighbor = &router["bgp"]["neighbor"][leaf];
            assert_eq!(neighbor["remote-as"].as_u64(), Some(65100));
            assert_eq!(
                neighbor["address-family"]["ipv4-unicast"]["policy"]["outbound"]["route-map"]
                    .as_str(),
                Some(format!("tray_internet_public_{vni}").as_str())
            );
            assert!(router["static"][public]["via"]["blackhole"].is_mapping());
        }

        let drop_list = &set["router"]["policy"]["prefix-list"]["DPU_TO_EVPN_DROP_PREFIX_LIST"];
        let dropped: Vec<&str> = drop_list["rule"]
            .as_mapping()
            .expect("drop list rules")
            .values()
            .filter(|rule| rule["action"].as_str() == Some("permit"))
            .flat_map(|rule| rule["match"].as_mapping().expect("match").keys())
            .filter_map(|prefix| prefix.as_str())
            .collect();
        assert_eq!(
            dropped,
            [
                "100.127.0.0/31",
                "203.0.113.25/32",
                "100.127.0.2/31",
                "203.0.113.26/32"
            ]
        );
    }

    /// A link renders only in a tenant VRF this DPU has, off the admin network, with a public IP
    /// to translate. Otherwise the render is the same as without it.
    #[test]
    fn test_build_fnn_tray_internet_link_that_cannot_render_changes_nothing() {
        type Change = fn(&mut NvueConfig);
        let cases: [(&str, Change); 3] = [
            ("VNI without a tenant VRF", |conf| {
                conf.tray_internet_links[0].vni = 300
            }),
            ("no public IP", |conf| {
                conf.tray_internet_links[0].public_ips.clear()
            }),
            ("admin network", |conf| conf.use_admin_network = true),
        ];
        for (name, change) in cases {
            let mut with_link = dual_stack_fnn_config();
            with_link.tray_internet_links = vec![tray_link(
                100,
                2994,
                "100.127.0.1/31",
                &[("203.0.113.25", "10.0.1.1")],
            )];
            change(&mut with_link);
            let mut without_link = dual_stack_fnn_config();
            without_link.tray_internet_links = with_link.tray_internet_links.clone();
            change(&mut without_link);
            without_link.tray_internet_links.clear();
            assert_eq!(
                build(with_link).expect("build with the link"),
                build(without_link).expect("build without the link"),
                "{name}"
            );
        }
    }

    fn gw_vpc(
        vni: u32,
        l3vni_vlan: u16,
        vlan_id: u16,
        address: &str,
        public_ips: &[(&str, &str)],
        standby_prepend: u32,
    ) -> GwVpc {
        let address: Ipv4Network = address.parse().unwrap();
        GwVpc {
            vni,
            l3vni_vlan,
            gw_route_target: RouteTargetConfig { asn: 65010, vni },
            internet_slot: GwInternetSlot {
                uplink: "p0_if".into(),
                vlan_id,
                address,
                gateway: address.network(),
                border_asn: 65001,
                routes: vec!["0.0.0.0/0".parse().unwrap()],
            },
            public_ips: public_ips
                .iter()
                .map(|(public, private)| PublicIpNat {
                    public_address: public.parse().unwrap(),
                    private_address: private.parse().unwrap(),
                })
                .collect(),
            standby_prepend,
            nat_anchor: Some(Ipv4Addr::new(192, 0, 0, 8)),
        }
    }

    /// A GW DPU on the admin network with two GW VPCs: the preferred GW DPU of VNI 300, with two
    /// public IPs, and a standby of VNI 400 that prepends twice.
    fn gw_config() -> NvueConfig {
        let mut conf = dual_stack_fnn_config();
        conf.use_admin_network = true;
        conf.gw_vpcs = vec![
            gw_vpc(
                300,
                1000,
                3001,
                "198.51.100.1/31",
                &[("203.0.113.25", "10.0.3.5"), ("203.0.113.26", "10.0.3.6")],
                0,
            ),
            gw_vpc(
                400,
                1001,
                3002,
                "198.51.100.3/31",
                &[("203.0.113.27", "10.0.4.5")],
                2,
            ),
        ];
        conf
    }

    fn set_of(output: &str) -> serde_yaml::Value {
        let documents: serde_yaml::Value =
            serde_yaml::from_str(output).expect("output should have unique YAML keys");
        assert!(!has_null_leaf(&documents), "{output}");
        documents.as_sequence().expect("YAML documents")[1]["set"].clone()
    }

    fn keys(value: &serde_yaml::Value) -> Vec<&str> {
        value
            .as_mapping()
            .expect("mapping")
            .keys()
            .map(|key| key.as_str().expect("string key"))
            .collect()
    }

    /// A GW VPC is a VRF of its own with a fixed L3 VNI VLAN: its slot and the border session are
    /// in it, each public /32 resolves through the anchor, and it exports under the GW route
    /// target only and never into the underlay.
    #[test]
    fn test_build_fnn_gw_vpc_renders_a_vrf_of_its_own() {
        let set = set_of(&build(gw_config()).expect("build should succeed"));

        let vrf = &set["vrf"]["vpc_300"];
        assert_eq!(vrf["evpn"]["vlan"].as_u64(), Some(1000));
        assert_eq!(set["vrf"]["vpc_400"]["evpn"]["vlan"].as_u64(), Some(1001));
        let slot = &set["interface"]["p0_if.3001"];
        assert_eq!(slot["ip"]["vrf"].as_str(), Some("vpc_300"));
        assert_eq!(keys(&slot["acl"]), ["pubip_dnat_300", "pubip_snat_300"]);

        let bgp = &vrf["router"]["bgp"];
        assert_eq!(
            keys(&bgp["route-export"]["to-evpn"]["route-target"]),
            ["65010:300"]
        );
        assert_eq!(
            keys(&bgp["route-import"]["from-evpn"]["route-target"]),
            ["11414:300", "65010:300"]
        );
        assert_eq!(keys(&bgp["address-family"]), ["ipv4-unicast"]);
        assert!(bgp["peer-group"].is_null());
        let ipv4 = &bgp["address-family"]["ipv4-unicast"];
        assert_eq!(keys(&ipv4["redistribute"]), ["static"]);
        assert_eq!(
            ipv4["redistribute"]["static"]["route-map"].as_str(),
            Some("gw_slot_static_300")
        );
        assert_eq!(
            ipv4["route-export"]["to-evpn"]["route-map"].as_str(),
            Some("EXPORT_RT_vpc_300_V4")
        );
        let border = &bgp["neighbor"]["198.51.100.0"];
        assert_eq!(border["remote-as"].as_u64(), Some(65001));
        let policy = &border["address-family"]["ipv4-unicast"]["policy"];
        assert_eq!(
            policy["inbound"]["route-map"].as_str(),
            Some("gw_from_border_300")
        );
        assert_eq!(
            policy["outbound"]["route-map"].as_str(),
            Some("gw_to_border_300")
        );
        for public in ["203.0.113.25/32", "203.0.113.26/32"] {
            assert_eq!(
                vrf["router"]["static"][public]["via"]["192.0.0.8"]["type"].as_str(),
                Some("ipv4-address")
            );
        }

        let route_maps = &set["router"]["policy"]["route-map"];
        assert_eq!(
            route_maps["dpu_to_evpn"]["rule"]["7"]["match"]["tag"].as_u64(),
            Some(65104)
        );
        assert_eq!(
            route_maps["EXPORT_RT_vpc_300_V4"]["rule"]["65534"]["match"]["ip-prefix-list"].as_str(),
            Some("GW_BORDER_PREFIX_LIST_300")
        );
        assert_eq!(
            keys(
                &set["router"]["policy"]["prefix-list"]["GW_BORDER_PREFIX_LIST_300"]["rule"]["20"]
                    ["match"]
            ),
            ["203.0.113.26/32"]
        );

        let families = &set["vrf"]["default"]["router"]["bgp"]["address-family"];
        for family in ["ipv4-unicast", "ipv6-unicast"] {
            assert_eq!(
                keys(&families[family]["route-import"]["from-vrf"]["list"]),
                ["vpc_100"],
                "{family}"
            );
        }
    }

    /// The preferred GW DPU passes the slot routes and the public /32s with one rule. A standby
    /// prepends its own ASN once per rule, each rule going on to the next.
    #[test]
    fn test_build_fnn_gw_vpc_standby_prepends_its_asn() {
        let set = set_of(&build(gw_config()).expect("build should succeed"));
        let route_maps = &set["router"]["policy"]["route-map"];
        for (vni, prepends) in [(300, 0), (400, 2)] {
            for name in [
                format!("gw_from_border_{vni}"),
                format!("gw_to_border_{vni}"),
            ] {
                let rules = route_maps[name.as_str()]["rule"]
                    .as_mapping()
                    .expect("rules");
                let prepended = rules
                    .values()
                    .filter(|rule| rule["set"]["as-path-prepend"]["as"].as_u64() == Some(65000))
                    .count();
                assert_eq!(prepended, prepends, "{name}");
                assert_eq!(rules.len(), prepends.max(1) + 1, "{name}");
            }
        }
        let standby = &route_maps["gw_to_border_400"]["rule"];
        assert_eq!(
            standby["10"]["action"]["permit"]["exit-policy"]["rule"].as_u64(),
            Some(11)
        );
        assert!(standby["11"]["action"]["permit"].is_mapping());
        let from_border = &route_maps["gw_from_border_300"]["rule"]["10"];
        assert_eq!(from_border["set"]["tag"].as_u64(), Some(65104));
        assert_eq!(from_border["set"]["local-preference"].as_u64(), Some(200));
        assert_eq!(
            route_maps["gw_from_border_300"]["rule"]["65535"]["action"]["deny"],
            serde_yaml::Value::Mapping(Default::default())
        );
    }

    /// Without the anchor nothing would withdraw a public /32 once no tray DPU of the VPC is left,
    /// so the border hears none. The slot still translates and takes the border's routes.
    #[test]
    fn test_build_fnn_gw_vpc_without_anchor_announces_nothing() {
        let mut conf = gw_config();
        conf.gw_vpcs.truncate(1);
        conf.gw_vpcs[0].nat_anchor = None;
        let set = set_of(&build(conf).expect("build should succeed"));

        let vrf = &set["vrf"]["vpc_300"];
        assert!(vrf["router"]["static"]["203.0.113.25/32"].is_null());
        assert!(vrf["router"]["bgp"]["address-family"]["ipv4-unicast"]["redistribute"].is_null());
        let route_maps = &set["router"]["policy"]["route-map"];
        assert_eq!(keys(&route_maps["gw_to_border_300"]["rule"]), ["65535"]);
        assert!(route_maps["gw_slot_static_300"].is_null());
        assert_eq!(keys(&route_maps["EXPORT_RT_vpc_300_V4"]["rule"]), ["65535"]);
        assert!(route_maps["gw_from_border_300"]["rule"]["10"].is_mapping());
        assert!(set["acl"]["pubip_dnat_300"].is_mapping());
        assert_eq!(set["system"]["nat"]["mode"].as_str(), Some("dynamic"));
    }

    /// A GW VPC renders only in a VRF of its own, on a slot nothing else uses. Otherwise the render
    /// is the same as without it.
    #[test]
    fn test_build_fnn_gw_vpc_that_collides_changes_nothing() {
        let slot = |vni, vlan_id| gw_vpc(vni, 1002, vlan_id, "198.51.100.5/31", &[], 0);
        let cases = [
            ("VNI of a tenant VRF", vec![slot(100, 3003)], vec![]),
            (
                "slot of another GW VPC",
                vec![gw_config().gw_vpcs[0].clone(), slot(500, 3001)],
                vec![gw_config().gw_vpcs[0].clone()],
            ),
        ];
        for (name, with, without) in cases {
            let mut with_vpc = dual_stack_fnn_config();
            with_vpc.gw_vpcs = with;
            let mut without_vpc = dual_stack_fnn_config();
            without_vpc.gw_vpcs = without;
            assert_eq!(
                build(with_vpc).expect("build with the GW VPC"),
                build(without_vpc).expect("build without the GW VPC"),
                "{name}"
            );
        }
    }

    fn nat_anchor(vni: u32, gw_addresses: &[&str]) -> VpcNatAnchor {
        VpcNatAnchor {
            vni,
            anchor: Ipv4Addr::new(192, 0, 0, 8),
            gw_addresses: gw_addresses
                .iter()
                .map(|address| address.parse().unwrap())
                .collect(),
        }
    }

    /// The tray internet fixture at a site with GW DPUs: VNI 100 has a tray internet link and a GW
    /// address, VNI 200 neither.
    fn nat_anchor_config() -> NvueConfig {
        let mut conf = tray_internet_config();
        conf.tray_internet_links.truncate(1);
        conf.nat_anchors = vec![nat_anchor(100, &["203.0.113.50"]), nat_anchor(200, &[])];
        conf
    }

    #[test]
    fn test_build_fnn_nat_anchor() {
        assert_build_matches_golden(
            nat_anchor_config(),
            include_str!("../templates/tests/nvue_build_fnn_nat_anchor.yaml.expected"),
        );
    }

    /// Each VRF drops the anchor and its GW addresses. Only the anchor leaves the VRF, into EVPN,
    /// and only in a VPC with a GW address; the leaf still hears the public /32s only.
    #[test]
    fn test_build_fnn_nat_anchor_leaves_only_with_gw_addresses() {
        let set = set_of(&build(nat_anchor_config()).expect("build should succeed"));

        let vrf = &set["vrf"]["vpc_100"]["router"];
        for dropped in ["192.0.0.8/32", "203.0.113.50/32"] {
            assert!(
                vrf["static"][dropped]["via"]["blackhole"].is_mapping(),
                "{dropped}"
            );
        }
        assert_eq!(
            vrf["bgp"]["address-family"]["ipv4-unicast"]["redistribute"]["static"]["route-map"]
                .as_str(),
            Some("tray_static_100")
        );
        assert_eq!(
            vrf["bgp"]["neighbor"]["100.127.0.0"]["address-family"]["ipv4-unicast"]["policy"]
                ["outbound"]["route-map"]
                .as_str(),
            Some("tray_internet_public_100")
        );
        let tray_static = &set["router"]["policy"]["route-map"]["tray_static_100"]["rule"];
        assert_eq!(
            tray_static["10"]["match"]["ip-prefix-list"].as_str(),
            Some("TRAY_NAT_ANCHOR_PREFIX_LIST_100")
        );
        assert_eq!(
            tray_static["20"]["match"]["ip-prefix-list"].as_str(),
            Some("TRAY_INTERNET_PUBLIC_PREFIX_LIST_100")
        );
        let prefix_lists = &set["router"]["policy"]["prefix-list"];
        assert_eq!(
            keys(&prefix_lists["TRAY_NAT_ANCHOR_PREFIX_LIST_100"]["rule"]["10"]["match"]),
            ["192.0.0.8/32"]
        );
        let drop_list = &prefix_lists["DPU_TO_EVPN_DROP_PREFIX_LIST"]["rule"];
        assert!(
            drop_list
                .as_mapping()
                .expect("drop list rules")
                .values()
                .all(|rule| rule["match"]["192.0.0.8/32"].is_null())
        );

        let quiet = &set["vrf"]["vpc_200"]["router"];
        assert!(quiet["static"]["192.0.0.8/32"]["via"]["blackhole"].is_mapping());
        assert!(quiet["bgp"]["address-family"]["ipv4-unicast"]["redistribute"]["static"].is_null());
        assert!(prefix_lists["TRAY_NAT_ANCHOR_PREFIX_LIST_200"].is_null());
    }

    /// An anchor renders only in a tenant VRF this DPU has, off the admin network. Otherwise the
    /// render is the same as without it.
    #[test]
    fn test_build_fnn_nat_anchor_that_cannot_render_changes_nothing() {
        type Change = fn(&mut NvueConfig);
        let cases: [(&str, Change); 2] = [
            ("VNI without a tenant VRF", |conf| {
                conf.nat_anchors[0].vni = 300
            }),
            ("admin network", |conf| conf.use_admin_network = true),
        ];
        for (name, change) in cases {
            let mut with_anchor = dual_stack_fnn_config();
            with_anchor.nat_anchors = vec![nat_anchor(100, &["203.0.113.50"])];
            change(&mut with_anchor);
            let mut without_anchor = dual_stack_fnn_config();
            without_anchor.nat_anchors = with_anchor.nat_anchors.clone();
            change(&mut without_anchor);
            without_anchor.nat_anchors.clear();
            assert_eq!(
                build(with_anchor).expect("build with the anchor"),
                build(without_anchor).expect("build without the anchor"),
                "{name}"
            );
        }
    }
}
