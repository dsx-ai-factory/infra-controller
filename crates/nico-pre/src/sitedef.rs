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

//! `site-def.yaml`: the one file a provider writes for the checks. It states
//! intent; the collaterals NICo's tooling reads are checked against it.
//! Key names follow the provider guide's Appendix A; where a quantity also
//! exists in the CP-DPU site yaml the key name is the same.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use eyre::{Context, Result};
use indexmap::IndexMap;
use ipnet::IpNet;
use serde::Deserialize;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct SiteDef {
    pub(crate) schema_version: u32,
    pub(crate) site: Site,
    pub(crate) collaterals: Collaterals,
    /// Output directory, relative to this file; the only path the tool writes to.
    pub(crate) results: PathBuf,
    /// One key per register entry; the value is the option's short name, or
    /// a list of them for an "Any of" entry (an empty list means nothing ticked).
    #[serde(default)]
    pub(crate) decisions: IndexMap<String, DecisionValue>,
    pub(crate) hosts: Hosts,
    pub(crate) network: Network,
    pub(crate) counts: Counts,
    #[serde(default)]
    pub(crate) fleet: Option<Fleet>,
    pub(crate) versions: Versions,
    #[serde(default)]
    pub(crate) credentials: Option<Credentials>,
    pub(crate) setup: Setup,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Site {
    pub(crate) name: String,
    pub(crate) datacenter: String,
    pub(crate) dns_zone: String,
    /// The external name of the Core API; must resolve to the API VIP.
    pub(crate) api_hostname: String,
    pub(crate) uuid_source: UuidSource,
    /// The Kubernetes namespace NICo is deployed in; `nico-system` when omitted.
    #[serde(default)]
    pub(crate) namespace: Namespace,
    #[serde(default)]
    pub(crate) description: Option<String>,
}

/// The Kubernetes namespace NICo is deployed in. The checks write it unquoted into the `kubectl`
/// commands they run and print, so only a namespace name is accepted: an RFC 1123 label, 1 to 63
/// lowercase letters, digits and `-`, starting and ending with a letter or digit.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct Namespace(String);

impl Default for Namespace {
    fn default() -> Self {
        Namespace("nico-system".to_string())
    }
}

impl TryFrom<String> for Namespace {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        let label = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
        let valid = (1..=63).contains(&value.len())
            && value.chars().all(|c| label(c) || c == '-')
            && value.starts_with(label)
            && value.ends_with(label);
        if valid {
            Ok(Namespace(value))
        } else {
            Err(format!(
                "namespace must be a Kubernetes namespace name (1 to 63 lowercase letters, digits \
                 and `-`, starting and ending with a letter or digit), got `{value}`"
            ))
        }
    }
}

impl std::fmt::Display for Namespace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A decision's stated value: one option name, or a list for a multi-select.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum DecisionValue {
    One(String),
    Many(Vec<String>),
}

impl DecisionValue {
    pub(crate) fn values(&self) -> Vec<String> {
        match self {
            DecisionValue::One(s) => vec![s.clone()],
            DecisionValue::Many(v) => v.clone(),
        }
    }

    /// `a` for one value, `[a, b]` for a list, as a site definition writes it. A value YAML
    /// would not read back as the same plain scalar is double-quoted.
    pub(crate) fn render(&self) -> String {
        match self {
            DecisionValue::One(s) => yaml_scalar(s),
            DecisionValue::Many(v) => format!(
                "[{}]",
                v.iter()
                    .map(|s| yaml_scalar(s))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// A string as a YAML plain scalar when YAML reads it back unchanged, else double-quoted
/// with `"` and `\` escaped. Option names are plain words; this guards the odd one.
pub(crate) fn yaml_scalar(s: &str) -> String {
    let plain = !s.is_empty()
        && !s.starts_with([
            ' ', '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"',
            '%', '@', '`',
        ])
        && !s.ends_with(' ')
        && !s.contains(": ")
        && !s.contains(" #")
        && !s.contains(['\n', ',', '[', ']', '{', '}'])
        && s.parse::<f64>().is_err()
        && !matches!(
            s.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "~"
        );
    if plain {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// `setup` (setup.sh mints and seeds the UUID) or the site's own UUID.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) enum UuidSource {
    Setup,
    Fixed(Uuid),
}

impl TryFrom<String> for UuidSource {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        let value = value.trim();
        if value == "setup" {
            return Ok(UuidSource::Setup);
        }
        // A UUID on its own is the fixed value; `fixed: <uuid>` (quoted, or YAML reads a
        // nested key) is accepted as the older spelling.
        let uuid = value.strip_prefix("fixed:").map_or(value, str::trim);
        uuid.parse::<Uuid>()
            .map(UuidSource::Fixed)
            .map_err(|e| format!("uuidSource must be `setup` or a UUID, got `{value}`: {e}"))
    }
}

/// Paths of the configuration files NICo's own tooling reads, relative to
/// the site definition. `nico-pre-config` validates them; nothing generates them.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Collaterals {
    /// Absent when the site controllers carry no DPU: no ISO is built.
    #[serde(default)]
    pub(crate) cp_dpu_site_yaml: Option<PathBuf>,
    pub(crate) helm_prereqs_values: PathBuf,
    /// Carries the NICo TOML.
    pub(crate) core_values: PathBuf,
    pub(crate) rest_values: PathBuf,
    pub(crate) site_agent_values: PathBuf,
    /// Absent when another tool renders MetalLB: the rows that read it skip.
    #[serde(default)]
    pub(crate) metallb_config: Option<PathBuf>,
    /// Needed from step 7.
    #[serde(default)]
    pub(crate) expected_machines: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Hosts {
    #[serde(default)]
    pub(crate) jumphost: Option<NamedHost>,
    pub(crate) staging_host: StagingHost,
    #[serde(default)]
    pub(crate) build_host: Option<Host>,
    #[serde(default)]
    pub(crate) registry_host: Option<RegistryHost>,
    pub(crate) site_controllers: Vec<SiteController>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct NamedHost {
    #[serde(default)]
    pub(crate) name: Option<String>,
    pub(crate) address: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Host {
    pub(crate) address: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct StagingHost {
    pub(crate) address: String,
    #[serde(default)]
    pub(crate) ssh_user: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct RegistryHost {
    pub(crate) url: String,
    /// The CA that signed the registry certificate, by source; not a secret.
    #[serde(default)]
    pub(crate) ca_source: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct SiteController {
    pub(crate) host_name: String,
    pub(crate) host_serial: String,
    /// Selects the HCL firmware pins in step 3.
    pub(crate) model: String,
    pub(crate) node_id: u32,
    pub(crate) bmc: IpAddr,
    #[serde(default)]
    pub(crate) dpu_bmc: Option<IpAddr>,
    #[serde(default)]
    pub(crate) p0_mac: Option<String>,
    /// Plain-NIC site controllers only: MetalLB peers with the ToRs directly.
    #[serde(default)]
    pub(crate) tor_peers: Option<Vec<BgpPeer>>,
    /// SSH to the control-plane DPU's OS, for the fabric checks that read FRR and
    /// LLDP on it. Without it those checks report that DPU as deferred.
    #[serde(default)]
    pub(crate) dpu_ssh: Option<SshTarget>,
    /// The ToR each uplink is cabled to, as LLDP should report it.
    #[serde(default)]
    pub(crate) uplinks: Option<Vec<Uplink>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct SshTarget {
    pub(crate) address: IpAddr,
    #[serde(default)]
    pub(crate) user: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Uplink {
    /// The local port (`p0`, `p1`).
    pub(crate) port: String,
    /// The switch's LLDP system name.
    pub(crate) tor: String,
    /// The switch port's LLDP port id, when known.
    #[serde(default)]
    pub(crate) tor_port: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct BgpPeer {
    pub(crate) address: IpAddr,
    pub(crate) asn: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Network {
    pub(crate) datacenter_asn: u32,
    /// The site's BGP ASN range, one block: by convention MetalLB advertises from
    /// `bgpAsnStart`, site controller `nodeId` i peers as `bgpAsnStart + i`, and the rest is
    /// the per-DPU pool (`[pools.fnn-asn]`). `asnLayout` overrides the convention.
    pub(crate) bgp_asn_start: u32,
    pub(crate) bgp_asn_end: u32,
    #[serde(default)]
    pub(crate) asn_layout: Option<AsnLayout>,
    pub(crate) site_controller_mtu_size: u32,
    pub(crate) forge_control_plane_prefix: IpNet,
    /// The IPv4 service VIP pool, the one the ISO builder takes (`validate_cidr` admits
    /// IPv4 only) and advertises.
    pub(crate) forge_service_vip_prefix: IpNet,
    /// The IPv6 service VIP pool, stated only when a Service takes an IPv6 VIP
    /// (`serviceVips.dhcpV6`, an IPv6 MetalLB pool); the CP-DPU yaml has no counterpart.
    #[serde(default)]
    pub(crate) forge_service_vip_prefix_v6: Option<IpNet>,
    pub(crate) forge_dpu_loopback_prefix: IpNet,
    pub(crate) forge_overlay_prefixes: Vec<IpNet>,
    pub(crate) segments: Segments,
    pub(crate) kubernetes: Kubernetes,
    pub(crate) name_server: IpAddr,
    #[serde(default)]
    pub(crate) unbound_forward_addresses: Vec<IpAddr>,
    pub(crate) ntp_servers: Vec<IpAddr>,
    pub(crate) path_mtu: u32,
    /// How the site controllers and DPUs get their default route.
    #[serde(default)]
    pub(crate) default_route: Option<DefaultRoute>,
    pub(crate) pools: Pools,
    #[serde(default)]
    pub(crate) fnn: Option<Fnn>,
    /// Optional pin of a derived value; a pinned value the collateral contradicts is a ✗.
    #[serde(default)]
    pub(crate) deny_prefixes: Option<Vec<IpNet>>,
    pub(crate) service_vips: ServiceVips,
}

impl Network {
    /// The service VIP pool an address of `ip`'s family is drawn from, with the key that
    /// states it; `None` for an IPv6 address while `forgeServiceVipPrefixV6` is absent.
    pub(crate) fn service_vip_prefix(&self, ip: &IpAddr) -> Option<(&'static str, IpNet)> {
        match ip {
            IpAddr::V4(_) => Some(("forgeServiceVipPrefix", self.forge_service_vip_prefix)),
            IpAddr::V6(_) => self
                .forge_service_vip_prefix_v6
                .map(|p| ("forgeServiceVipPrefixV6", p)),
        }
    }

    /// ASN MetalLB and the site controllers advertise routes from.
    pub(crate) fn site_controller_routes_asn(&self) -> u32 {
        self.asn_layout
            .as_ref()
            .and_then(|l| l.site_controller_routes)
            .unwrap_or(self.bgp_asn_start)
    }

    /// ASN of the site controller with `node_id`.
    pub(crate) fn site_controller_asn(&self, node_id: u32) -> u32 {
        self.asn_layout
            .as_ref()
            .and_then(|l| l.site_controllers.as_ref())
            .and_then(|m| m.get(&node_id).copied())
            .unwrap_or_else(|| self.bgp_asn_start.saturating_add(node_id))
    }
}

/// How the site controllers and the DPUs get their default route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DefaultRoute {
    /// Learnt from the ToRs over BGP.
    Bgp,
    /// Configured statically on each host.
    Static,
}

/// Overrides for a site that did not lay its ASNs out by the convention; each key is
/// optional and the convention stands for whatever is absent.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct AsnLayout {
    #[serde(default)]
    pub(crate) site_controller_routes: Option<u32>,
    /// Site controller `nodeId` to its ASN.
    #[serde(default)]
    pub(crate) site_controllers: Option<IndexMap<u32, u32>>,
}

/// Every segment other than the CP-DPU prefixes, with its gateway and MTU.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Segments {
    pub(crate) admin: Segment,
    pub(crate) control_plane_oob: Vec<Segment>,
    #[serde(default)]
    pub(crate) managed_host_bmc: Vec<SwitchSegment>,
    #[serde(default)]
    pub(crate) host_inband: Vec<NamedSegment>,
}

impl Segments {
    /// Each control-plane OOB segment with the suffix that names it in a row: empty for the
    /// only one, `[<prefix>]` when there are several, so a site with one keeps its names.
    pub(crate) fn control_plane_oob_labelled(&self) -> Vec<(String, &Segment)> {
        let several = self.control_plane_oob.len() > 1;
        self.control_plane_oob
            .iter()
            .map(|s| {
                let suffix = if several {
                    format!("[{}]", s.prefix)
                } else {
                    String::new()
                };
                (suffix, s)
            })
            .collect()
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Segment {
    pub(crate) prefix: IpNet,
    pub(crate) gateway: IpAddr,
    pub(crate) mtu: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct SwitchSegment {
    pub(crate) switch_name: String,
    pub(crate) prefix: IpNet,
    pub(crate) gateway: IpAddr,
    pub(crate) mtu: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct NamedSegment {
    pub(crate) name: String,
    pub(crate) prefix: IpNet,
    pub(crate) gateway: IpAddr,
    pub(crate) mtu: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Kubernetes {
    pub(crate) pod_cidr: IpNet,
    pub(crate) service_cidr: IpNet,
    pub(crate) api_vip: IpAddr,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Pools {
    pub(crate) vlan: Range,
    pub(crate) vni: Range,
    #[serde(default)]
    pub(crate) external_vpc_vni: Option<Range>,
    /// The managed DPUs' loopback pool, the TOML's `[pools.lo-ip]`: a prefix or inclusive
    /// ranges, never both; clear of the control-plane DPUs' loopbacks.
    #[serde(default)]
    pub(crate) dpu_loopback: Option<AddressPool>,
}

/// An IPv4 pool as the TOML spells it: every address of `prefix`, or the inclusive `ranges`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct AddressPool {
    #[serde(default)]
    pub(crate) prefix: Option<IpNet>,
    #[serde(default)]
    pub(crate) ranges: Option<Vec<AddressRange>>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AddressRange {
    pub(crate) start: IpAddr,
    pub(crate) end: IpAddr,
}

impl AddressPool {
    /// The pool as the TOML comparison prints it: the prefix, or `start..end` per range.
    pub(crate) fn text(&self) -> String {
        match (&self.prefix, &self.ranges) {
            (Some(p), _) => p.to_string(),
            (None, Some(rs)) => rs
                .iter()
                .map(|r| format!("{}..{}", r.start, r.end))
                .collect::<Vec<_>>()
                .join(", "),
            (None, None) => String::new(),
        }
    }

    /// Addresses the pool hands out: every address of the prefix but, for IPv4, its
    /// broadcast address (Core expands a pool prefix from its network address to the one
    /// before the broadcast); or the distinct addresses of the ranges (an overlap counts
    /// once; a reversed range counts none).
    pub(crate) fn capacity(&self) -> u64 {
        if let Some(p) = &self.prefix {
            return match p {
                IpNet::V4(n) => (1u64 << (32 - n.prefix_len())) - 1,
                IpNet::V6(n) => 1u64 << (128u32.saturating_sub(u32::from(n.prefix_len()))).min(63),
            };
        }
        // Ranges as numeric spans, merged where they touch or overlap, so an address two
        // ranges hand out is counted once.
        let mut spans: Vec<(u128, u128)> = self
            .ranges
            .iter()
            .flatten()
            .filter_map(|r| match (r.start, r.end) {
                (IpAddr::V4(s), IpAddr::V4(e)) if s <= e => {
                    Some((u128::from(u32::from(s)), u128::from(u32::from(e))))
                }
                (IpAddr::V6(s), IpAddr::V6(e)) if s <= e => Some((u128::from(s), u128::from(e))),
                _ => None,
            })
            .collect();
        spans.sort_unstable();
        // Operator-written ranges: a total past u64 is as good as unlimited.
        let count = |s: u128, e: u128| u64::try_from((e - s).saturating_add(1)).unwrap_or(u64::MAX);
        let mut total = 0u64;
        let mut open: Option<(u128, u128)> = None;
        for (start, end) in spans {
            match open {
                Some((s, e)) if start <= e.saturating_add(1) => open = Some((s, e.max(end))),
                Some((s, e)) => {
                    total = total.saturating_add(count(s, e));
                    open = Some((start, end));
                }
                None => open = Some((start, end)),
            }
        }
        if let Some((s, e)) = open {
            total = total.saturating_add(count(s, e));
        }
        total
    }

    /// Whether the pool hands out `ip`: an IPv4 prefix's broadcast address it does not, as
    /// `capacity` counts it; a range's endpoints it does.
    pub(crate) fn contains(&self, ip: IpAddr) -> bool {
        if let Some(p) = &self.prefix {
            return p.contains(&ip)
                && !matches!((p, ip), (IpNet::V4(n), IpAddr::V4(v4)) if v4 == n.broadcast());
        }
        // A range is read within one address family; one mixing them (which the gate
        // refuses) hands out nothing.
        self.ranges
            .iter()
            .flatten()
            .any(|r| match (r.start, r.end, ip) {
                (IpAddr::V4(s), IpAddr::V4(e), IpAddr::V4(i)) => s <= i && i <= e,
                (IpAddr::V6(s), IpAddr::V6(e), IpAddr::V6(i)) => s <= i && i <= e,
                _ => false,
            })
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Range {
    pub(crate) start: u64,
    pub(crate) end: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Fnn {
    pub(crate) control_plane_vni: u32,
    #[serde(default)]
    pub(crate) admin_vpc_vni: Option<u32>,
    pub(crate) vpc_vrf_loopback_prefix: IpNet,
    #[serde(default)]
    pub(crate) pools_vpc_vni: Vec<Range>,
    pub(crate) route_targets: IndexMap<String, u32>,
}

/// The VIP of every LoadBalancer Service setup.sh deploys, as the Core values pin them
/// and `helm-prereqs/check-external-service-vips.py` requires them: one each for nico-api,
/// nico-dhcp, nico-pxe, nico-ssh-console-rs and unbound, one per pod for nico-dns and
/// nico-ntp.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct ServiceVips {
    pub(crate) api: IpAddr,
    pub(crate) dhcp: IpAddr,
    /// nico-dhcp's DHCPv6 relay Service, only when `v6ExternalService` is enabled.
    #[serde(default)]
    pub(crate) dhcp_v6: Option<IpAddr>,
    /// One per nico-dns pod, in pod order.
    pub(crate) dns: Vec<IpAddr>,
    /// One per nico-ntp pod, in pod order.
    pub(crate) ntp: Vec<IpAddr>,
    pub(crate) pxe: IpAddr,
    pub(crate) ssh_console: IpAddr,
    /// Absent only with `External DNS`, when unbound is not deployed.
    #[serde(default)]
    pub(crate) unbound: Option<IpAddr>,
}

impl ServiceVips {
    /// Every stated VIP with its key as the site definition spells it (`dns[0]`).
    pub(crate) fn all(&self) -> Vec<(String, IpAddr)> {
        let mut out = vec![
            ("api".to_string(), self.api),
            ("dhcp".to_string(), self.dhcp),
        ];
        if let Some(ip) = self.dhcp_v6 {
            out.push(("dhcpV6".to_string(), ip));
        }
        out.extend(
            self.dns
                .iter()
                .enumerate()
                .map(|(i, ip)| (format!("dns[{i}]"), *ip)),
        );
        out.extend(
            self.ntp
                .iter()
                .enumerate()
                .map(|(i, ip)| (format!("ntp[{i}]"), *ip)),
        );
        out.push(("pxe".to_string(), self.pxe));
        out.push(("sshConsole".to_string(), self.ssh_console));
        if let Some(ip) = self.unbound {
            out.push(("unbound".to_string(), ip));
        }
        out
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Counts {
    pub(crate) hosts: u32,
    pub(crate) dpus: u32,
    pub(crate) tenants: u32,
    pub(crate) racks: u32,
}

/// What NICo will manage; selects BIOS profiles, firmware thresholds, and seed entries.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Fleet {
    pub(crate) hosts: Vec<FleetHost>,
    #[serde(default)]
    pub(crate) dpu: Option<FleetDpu>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct FleetHost {
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) gpu: Option<String>,
    pub(crate) count: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct FleetDpu {
    pub(crate) model: String,
    pub(crate) generation: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Versions {
    /// Release tag of the checkout and the Core image.
    pub(crate) infra_controller: String,
    pub(crate) nico_rest: String,
    #[serde(default)]
    pub(crate) nv_rms: Option<String>,
    #[serde(default)]
    pub(crate) doca_platform: Option<String>,
    #[serde(default)]
    pub(crate) bfb: Option<String>,
    #[serde(default)]
    pub(crate) doca: Option<String>,
    #[serde(default)]
    pub(crate) hbn: Option<String>,
    /// Tag of the boot-artifact images nico-pxe copies in (`bootArtifactContainers`).
    #[serde(default)]
    pub(crate) boot_artifacts: Option<String>,
    pub(crate) kubernetes_baseline: String,
}

/// Site-wide credentials by source only; read from step 7.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Credentials {
    pub(crate) bmc_root: SecretSource,
    #[serde(default)]
    pub(crate) uefi: Option<SecretSource>,
}

/// Where a secret lives. Never the value.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct SecretSource {
    /// `env`, `file`, or `vault`.
    pub(crate) from: String,
    #[serde(default)]
    pub(crate) path: Option<PathBuf>,
    #[serde(default)]
    pub(crate) name: Option<String>,
}

/// What the provider will run; `nico-pre-platform` prints it as the command line.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Setup {
    pub(crate) command: String,
    #[serde(default)]
    pub(crate) env: IndexMap<String, EnvValue>,
}

/// A `setup.sh` variable: a plain value, or a secret named by its source.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum EnvValue {
    Secret(SecretSource),
    Plain(String),
}

/// Reads and parses a site definition. Unknown keys are errors.
pub(crate) fn load(path: &Path) -> Result<SiteDef> {
    let text = std::fs::read_to_string(path)
        .wrap_err_with(|| format!("reading site definition {}", path.display()))?;
    parse(&text).wrap_err_with(|| format!("parsing site definition {}", path.display()))
}

/// The one schema this build reads; `SITE-DEF.md` documents it.
const SCHEMA_VERSION: u32 = 1;

/// The `decisions` section alone, read from a file that may not parse as a whole yet: a
/// template still carrying `REQUIRED` elsewhere keeps the decisions it states.
pub(crate) fn decisions_of(value: &serde_yaml::Value) -> Result<IndexMap<String, DecisionValue>> {
    match value.get("decisions") {
        None | Some(serde_yaml::Value::Null) => Ok(IndexMap::new()),
        Some(d) => serde_yaml::from_value(d.clone()).wrap_err("reading the decisions section"),
    }
}

pub(crate) fn parse(text: &str) -> Result<SiteDef> {
    // A template's placeholders are named before the parser trips over their type.
    let unfilled = crate::sitedef_template::unfilled(text);
    // A placeholder under a key this version no longer has is a migration, not a value to fill.
    if let Some((line, key)) = unfilled.iter().find(|(_, key)| {
        key.starts_with("hosts.probeHosts") || key.starts_with("hosts.bmcProbeHost")
    }) {
        eyre::bail!("{key} (line {line}): {REMOVED_PROBE_KEYS}");
    }
    if let [(line, key), rest @ ..] = unfilled.as_slice() {
        eyre::bail!(
            "{key} still {} (line {line}){}",
            crate::sitedef_template::REQUIRED,
            match rest.len() {
                0 => String::new(),
                1 => ", and one more".to_string(),
                n => format!(", and {n} more"),
            }
        );
    }
    // Read as a tree first: the typed read keeps the last of two equal keys in a map (the
    // decisions, `setup.env`, the route targets), where the tree refuses them naming the key
    // and the place. A key written twice is a file its author did not mean.
    serde_yaml::from_str::<serde_yaml::Value>(text)?;
    let sd: SiteDef = serde_yaml::from_str(text).map_err(removed_keys_hint)?;
    eyre::ensure!(
        sd.schema_version == SCHEMA_VERSION,
        "schemaVersion {} is not supported; this nico-pre reads schemaVersion {SCHEMA_VERSION}",
        sd.schema_version
    );
    Ok(sd)
}

/// What to tell the operator whose site definition still has the removed probe-host keys.
const REMOVED_PROBE_KEYS: &str = "`hosts.probeHosts` and `hosts.bmcProbeHost` were removed from the site definition; delete them. The checks that needed a host inside a managed segment are `nico-pre ingest` checks, which take the host to test with `--host` (planned)";

/// The error of reading a site definition, with what to do when it names a key this version no
/// longer has: `hosts.probeHosts` and `hosts.bmcProbeHost` were vantage points for checks that
/// now run from a site controller or are `ingest` checks.
fn removed_keys_hint(error: serde_yaml::Error) -> eyre::Report {
    let message = error.to_string();
    if message.contains("unknown field `probeHosts`")
        || message.contains("unknown field `bmcProbeHost`")
    {
        return eyre::eyre!("{message}: {REMOVED_PROBE_KEYS}");
    }
    error.into()
}

impl SiteDef {
    /// The results directory, resolved against the site definition's location.
    pub(crate) fn results_dir(&self, site_def_path: &Path) -> PathBuf {
        let base = site_def_path.parent().unwrap_or_else(|| Path::new("."));
        base.join(&self.results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const SAMPLE: &str = include_str!("../examples/site-def.yaml");

    /// `site.namespace` is `nico-system` when omitted, and otherwise a Kubernetes namespace
    /// name: it reaches the `kubectl -n` commands unquoted, so nothing else is read.
    #[test]
    fn the_namespace_is_a_kubernetes_namespace_name() {
        let line = "  uuidSource: setup";
        let namespace = |value: &str| -> Result<String> {
            let text = SAMPLE.replacen(line, &format!("{line}\n  namespace: {value}"), 1);
            Ok(parse(&text)?.site.namespace.to_string())
        };
        assert_eq!(
            parse(SAMPLE).unwrap().site.namespace.to_string(),
            "nico-system"
        );
        for good in ["tenant-nico", "nico2", "a", &"n".repeat(63)] {
            assert_eq!(namespace(good).unwrap(), good);
        }
        for bad in [
            "\"\"",
            "Nico",
            "nico_system",
            "-nico",
            "nico-",
            "nico.system",
            "\"nico system\"",
            "\"nico;id\"",
            "\"$(id)\"",
            &"n".repeat(64),
        ] {
            let err = format!("{:#}", namespace(bad).unwrap_err());
            assert!(err.contains("Kubernetes namespace name"), "{bad}: {err}");
        }
    }

    /// `controlPlaneOob` is a list of segments, one or several; the single mapping it used to
    /// be, a scalar and a misspelt key in an entry are refused.
    #[test]
    fn control_plane_oob_is_a_list_of_segments() {
        let single =
            "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }]";
        let two = "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }, { prefix: 10.10.249.48/28, gateway: 10.10.249.62, mtu: 1500 }]";
        let prefixes = |text: &str| -> Result<Vec<String>> {
            Ok(parse(text)?
                .network
                .segments
                .control_plane_oob
                .iter()
                .map(|s| s.prefix.to_string())
                .collect())
        };
        let with = |to: &str| SAMPLE.replacen(single, to, 1);
        assert_eq!(prefixes(SAMPLE).unwrap(), ["10.10.248.48/28"]);
        assert_eq!(
            prefixes(&with(two)).unwrap(),
            ["10.10.248.48/28", "10.10.249.48/28"]
        );
        for (name, to, said) in [
            (
                "a scalar",
                "controlPlaneOob: 10.10.248.48/28",
                "expected a sequence",
            ),
            (
                "the single mapping of earlier versions",
                "controlPlaneOob: { prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }",
                "controlPlaneOob: invalid type: map, expected a sequence",
            ),
            (
                "a misspelt key in an entry",
                "controlPlaneOob: [{ prefix: 10.10.248.48/28, gatway: 10.10.248.62, mtu: 1500 }]",
                "gatway",
            ),
        ] {
            let err = format!("{:#}", prefixes(&with(to)).unwrap_err());
            assert!(err.contains(said), "{name}: {err}");
        }
    }

    /// A YAML tag on the list or on an entry is ignored, as a tag on any other mapping of the
    /// site definition is.
    #[test]
    fn a_tag_on_control_plane_oob_is_ignored() {
        let single =
            "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }]";
        for to in [
            "controlPlaneOob: !oob [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }]",
            "controlPlaneOob: [!oob { prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }]",
        ] {
            let sd =
                parse(&SAMPLE.replacen(single, to, 1)).unwrap_or_else(|e| panic!("{to}: {e:#}"));
            assert_eq!(sd.network.segments.control_plane_oob.len(), 1, "{to}");
        }
    }

    /// `uuidSource` takes `setup`, a bare UUID, or the older quoted `fixed: <uuid>`; anything
    /// else is refused naming the key.
    #[test]
    fn uuid_source_forms() {
        let uuid: Uuid = "8b3a9c0e-2d4f-4b6a-9e1c-5f7d3a2b1c0d".parse().unwrap();
        for (text, want) in [
            ("setup", Ok(UuidSource::Setup)),
            (
                "8b3a9c0e-2d4f-4b6a-9e1c-5f7d3a2b1c0d",
                Ok(UuidSource::Fixed(uuid)),
            ),
            (
                "fixed: 8b3a9c0e-2d4f-4b6a-9e1c-5f7d3a2b1c0d",
                Ok(UuidSource::Fixed(uuid)),
            ),
            ("later", Err(())),
        ] {
            let got = UuidSource::try_from(text.to_string());
            match want {
                Ok(w) => assert_eq!(got.as_ref().ok(), Some(&w), "{text}: {got:?}"),
                Err(()) => assert!(
                    got.as_ref()
                        .is_err_and(|e| e.contains("uuidSource must be")),
                    "{text}: {got:?}"
                ),
            }
        }
    }

    /// A key written twice is refused, naming the key: in the decisions, `setup.env` and the
    /// route targets, the maps the typed read would have settled by keeping the last one.
    /// The same text with the repeat removed still parses.
    #[test]
    fn a_repeated_key_is_refused_naming_it() {
        for (original, repeated, key) in [
            (
                "  staging-host: Air-gapped with a transfer path\n",
                "  staging-host: Air-gapped with a transfer path\n  staging-host: Connected\n",
                "staging-host",
            ),
            (
                "    NICO_CORE_IMAGE_TAG: v2026.10.15\n",
                "    NICO_CORE_IMAGE_TAG: v2026.10.15\n    NICO_CORE_IMAGE_TAG: v1\n",
                "NICO_CORE_IMAGE_TAG",
            ),
            (
                "routeTargets: { managedNodeBmc: 900,",
                "routeTargets: { managedNodeBmc: 900, managedNodeBmc: 901,",
                "managedNodeBmc",
            ),
        ] {
            assert!(SAMPLE.contains(original), "{original}");
            let text = SAMPLE.replacen(original, repeated, 1);
            let err = format!("{:#}", parse(&text).unwrap_err());
            assert!(
                err.contains(&format!("duplicate entry with key \"{key}\"")),
                "{key}: {err}"
            );
            assert!(parse(SAMPLE).is_ok());
        }
    }

    #[test]
    fn sample_parses() {
        let sd = parse(SAMPLE).expect("the sample site definition parses");
        assert_eq!(sd.site.name, "site1");
        assert_eq!(sd.hosts.site_controllers.len(), 3);
        assert_eq!(sd.decisions.len(), 7);
        assert_eq!(sd.decisions["managed-host-boot-paths"].values().len(), 1);
        assert!(matches!(sd.site.uuid_source, UuidSource::Setup));
        assert_eq!(sd.network.default_route, Some(DefaultRoute::Bgp));
        assert_eq!(
            sd.hosts.site_controllers[0].uplinks.as_ref().map(Vec::len),
            Some(2)
        );
        assert!(matches!(
            sd.setup.env.get("REGISTRY_PULL_SECRET"),
            Some(EnvValue::Secret(SecretSource { from, .. })) if from == "env"
        ));
    }

    #[test]
    fn rendered_values_read_back_as_the_same_yaml() {
        for v in [
            "REST group",
            "foo: bar",
            "a # b",
            "no",
            "[x]",
            "ToR peering",
        ] {
            let text = format!("k: {}", DecisionValue::One(v.to_string()).render());
            let back: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
            assert_eq!(back["k"].as_str(), Some(v), "{text}");
        }
    }

    /// The decisions of a file that does not parse yet (a template still carrying
    /// `REQUIRED`) are read on their own, so re-templating keeps them.
    #[test]
    fn decisions_are_read_from_a_file_that_does_not_parse_yet() {
        let text = "schemaVersion: 1\nsite: { name: REQUIRED }\ndecisions:\n  build-host: Yes\n  optional-components: [REST group]\n";
        assert!(parse(text).is_err());
        let value: serde_yaml::Value = serde_yaml::from_str(text).unwrap();
        let d = decisions_of(&value).unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!(
            d.get("build-host").map(DecisionValue::values),
            Some(vec!["Yes".to_string()])
        );
        let none: serde_yaml::Value = serde_yaml::from_str("site: {}\n").unwrap();
        assert!(decisions_of(&none).unwrap().is_empty());
        let bad: serde_yaml::Value = serde_yaml::from_str("decisions: 3\n").unwrap();
        assert!(decisions_of(&bad).is_err());
    }

    #[test]
    fn another_schema_version_is_rejected() {
        for v in ["0", "2"] {
            let text = SAMPLE.replacen("schemaVersion: 1", &format!("schemaVersion: {v}"), 1);
            let err = parse(&text).expect_err("rejected");
            assert!(format!("{err:#}").contains("schemaVersion"), "{err:#}");
        }
    }

    #[test]
    fn unknown_keys_and_bad_values_are_rejected() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "unknown key",
                "  datacenter: dc1\n",
                "  datacenter: dc1\n  colour: red\n",
            ),
            ("uuid source", "uuidSource: setup", "uuidSource: random"),
            (
                "bad prefix",
                "forgeOverlayPrefixes: [10.10.64.0/22]",
                "forgeOverlayPrefixes: [10.10.64.0/33]",
            ),
        ];
        for (name, from, to) in cases {
            assert!(SAMPLE.contains(from), "{name}: fixture anchor missing");
            let text = SAMPLE.replacen(from, to, 1);
            assert!(parse(&text).is_err(), "{name}: should not parse");
        }
    }

    /// Loopback ranges are operator input: the count saturates instead of wrapping, and a
    /// range mixing address families counts and contains nothing (the gate refuses it).
    #[test]
    fn loopback_ranges_count_saturating_within_one_family() {
        let all = "{ start: '::', end: 'ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff' }";
        let twice: AddressPool = serde_yaml::from_str(&format!("ranges: [{all}, {all}]")).unwrap();
        assert_eq!(twice.capacity(), u64::MAX);
        let mixed: AddressPool =
            serde_yaml::from_str("ranges: [{ start: 10.10.64.1, end: 'fd00::1' }]").unwrap();
        assert_eq!(mixed.capacity(), 0);
        assert!(!mixed.contains("10.10.64.5".parse().unwrap()));
        let plain: AddressPool =
            serde_yaml::from_str("ranges: [{ start: 10.10.64.1, end: 10.10.64.4 }]").unwrap();
        assert_eq!(plain.capacity(), 4);
        assert!(plain.contains("10.10.64.4".parse().unwrap()));
        let overlapping: AddressPool = serde_yaml::from_str(
            "ranges: [{ start: 10.10.62.1, end: 10.10.62.80 }, { start: 10.10.62.41, end: 10.10.62.120 }]",
        )
        .unwrap();
        assert_eq!(overlapping.capacity(), 120, "an overlap is counted once");
        // A prefix hands out every address but the broadcast (IPv4), every address (IPv6).
        let v4: AddressPool = serde_yaml::from_str("prefix: 10.10.63.0/25").unwrap();
        assert_eq!(v4.capacity(), 127);
        assert!(v4.contains("10.10.63.0".parse().unwrap()));
        assert!(
            !v4.contains("10.10.63.127".parse().unwrap()),
            "the broadcast"
        );
        let v6: AddressPool = serde_yaml::from_str("prefix: 'fd00:10::/120'").unwrap();
        assert_eq!(v6.capacity(), 256);
    }

    /// The keys that were removed are refused with what to do, not with a bare unknown field.
    #[test]
    fn a_removed_key_says_it_was_removed() {
        for key in [
            "bmcProbeHost: 10.10.250.20",
            "probeHosts: { admin: 10.10.60.250 }",
        ] {
            let text = SAMPLE.replacen(
                "  stagingHost: { address: 10.10.0.5, sshUser: nico }\n",
                &format!("  stagingHost: {{ address: 10.10.0.5, sshUser: nico }}\n  {key}\n"),
                1,
            );
            let err = parse(&text).unwrap_err().to_string();
            assert!(
                err.contains("were removed from the site definition"),
                "{key}: {err}"
            );
            assert!(err.contains("`--host` (planned)"), "{err}");
        }
        // Another unknown key keeps its plain message.
        let text = SAMPLE.replacen(
            "  stagingHost: { address: 10.10.0.5, sshUser: nico }\n",
            "  stagingHost: { address: 10.10.0.5, sshUser: nico }\n  nonsense: 1\n",
            1,
        );
        let err = parse(&text).unwrap_err().to_string();
        assert!(
            err.contains("unknown field `nonsense`") && !err.contains("removed"),
            "{err}"
        );
    }
}
