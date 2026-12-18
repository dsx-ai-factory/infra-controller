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

//! `nico-pre config --show-derived`: what the config checks compute from the site
//! definition alone, printed so a provider writing the CP-DPU site yaml, the MetalLB
//! manifest or the TOML by hand can read the values instead of the check texts.
//!
//! The values are derived here, in code of their own; the checks keep their own derivation.
//! A test ties the two: a change to the site definition moves a printed value and the
//! check that compares it names the same value.

use std::fmt::Write as _;
use std::net::IpAddr;

use ipnet::IpNet;
use serde::Serialize;

use crate::sitedef::{AddressPool, SiteDef};

/// Everything printed, as one map.
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Derived {
    pub(crate) site: String,
    /// Whether the site controllers have a control-plane DPU; without one the DPU values
    /// below are absent and MetalLB peers with the ToRs the controllers state.
    pub(crate) control_plane_dpu: bool,
    pub(crate) site_controllers: Vec<Controller>,
    pub(crate) asns: Asns,
    pub(crate) loopbacks: Loopbacks,
    pub(crate) segments: Vec<SegmentValues>,
    pub(crate) service_vips: Vec<Vip>,
}

/// One site controller, in the order the ISO builder numbers them: by `nodeId`.
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Controller {
    pub(crate) node_id: u32,
    pub(crate) host_name: String,
    /// The DPU's ASN as the site definition states it: `asnLayout.siteControllers`, else
    /// `bgpAsnStart` + `nodeId`.
    pub(crate) asn: Option<u32>,
    /// The ASN the ISO builder renders: the MetalLB ASN (`asnLayout.siteControllerRoutes`, else
    /// `bgpAsnStart`, the value the CP-DPU yaml's `bgpAsnStart` must equal) + the node's position
    /// from 1.
    pub(crate) builder_asn: Option<u64>,
    /// The DPU's loopback: `forgeDpuLoopbackPrefix` network + the node's position from 1.
    pub(crate) dpu_loopback: Option<IpAddr>,
    /// The DPU's end of the node's control-plane /31, the address MetalLB peers with.
    pub(crate) dpu_address: Option<IpAddr>,
    /// The host's end of the same /31.
    pub(crate) host_address: Option<IpAddr>,
    /// Without a DPU: the ToR peers the controller states, `address ASN`.
    pub(crate) tor_peers: Vec<String>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Asns {
    /// The ASN MetalLB and the site controllers advertise routes from.
    pub(crate) metallb: u32,
    pub(crate) range_start: u32,
    pub(crate) range_end: u32,
    /// The distinct reserved ASNs that lie inside the range: the MetalLB ASN and each
    /// site controller's.
    pub(crate) reserved_in_range: Vec<u32>,
    /// What is left of the range for the managed DPUs.
    pub(crate) per_dpu_pool: u64,
    pub(crate) dpus: u32,
    /// `per_dpu_pool` less `dpus`; negative is a shortfall.
    pub(crate) spare: i64,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Loopbacks {
    pub(crate) control_plane_prefix: String,
    /// The first and last address the control-plane DPUs take, when the site has them.
    pub(crate) control_plane_used: Option<String>,
    pub(crate) control_plane_capacity: u64,
    /// One per control-plane DPU, plus the network address.
    pub(crate) control_plane_demand: u64,
    /// `network.pools.dpuLoopback`, absent when the site definition does not state it.
    pub(crate) managed_pool: Option<ManagedPool>,
    pub(crate) dpus: u32,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManagedPool {
    /// `prefix 10.10.62.0/24`, or `ranges`.
    pub(crate) stated_as: String,
    /// Distinct IPv4 addresses the pool hands out.
    pub(crate) capacity: u64,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SegmentValues {
    pub(crate) name: String,
    pub(crate) prefix: String,
    pub(crate) gateway: IpAddr,
    pub(crate) mtu: u32,
    /// Addresses in the prefix, the network and broadcast included.
    pub(crate) addresses: u64,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Vip {
    /// Where the site definition states it: `network.serviceVips.dns[0]`.
    pub(crate) source: String,
    pub(crate) address: IpAddr,
    /// The pool it is drawn from and whether it lies inside it; `None` for an IPv6 VIP
    /// while `forgeServiceVipPrefixV6` is absent.
    pub(crate) pool: Option<String>,
    pub(crate) in_pool: bool,
}

/// The values for `sd`. `control_plane_dpu` is false for the decision `no DPU`.
pub(crate) fn derive(sd: &SiteDef, control_plane_dpu: bool) -> Derived {
    let n = &sd.network;
    let mut nodes: Vec<_> = sd.hosts.site_controllers.iter().collect();
    nodes.sort_by_key(|c| c.node_id);
    let site_controllers = nodes
        .iter()
        .enumerate()
        .map(|(p, c)| {
            let p = p as u64;
            Controller {
                node_id: c.node_id,
                host_name: c.host_name.clone(),
                asn: control_plane_dpu.then(|| n.site_controller_asn(c.node_id)),
                builder_asn: control_plane_dpu
                    .then(|| u64::from(n.site_controller_routes_asn()) + p + 1),
                dpu_loopback: control_plane_dpu
                    .then(|| nth(&n.forge_dpu_loopback_prefix, p + 1))
                    .flatten(),
                dpu_address: control_plane_dpu
                    .then(|| nth(&n.forge_control_plane_prefix, p * 2))
                    .flatten(),
                host_address: control_plane_dpu
                    .then(|| nth(&n.forge_control_plane_prefix, p * 2 + 1))
                    .flatten(),
                tor_peers: if control_plane_dpu {
                    Vec::new()
                } else {
                    c.tor_peers
                        .iter()
                        .flatten()
                        .map(|t| format!("{} {}", t.address, t.asn))
                        .collect()
                },
            }
        })
        .collect::<Vec<_>>();

    let metallb = n.site_controller_routes_asn();
    let mut reserved = vec![metallb];
    reserved.extend(nodes.iter().map(|c| n.site_controller_asn(c.node_id)));
    reserved.sort_unstable();
    reserved.dedup();
    reserved.retain(|a| (n.bgp_asn_start..=n.bgp_asn_end).contains(a));
    let length = if n.bgp_asn_end >= n.bgp_asn_start {
        u64::from(n.bgp_asn_end - n.bgp_asn_start) + 1
    } else {
        0
    };
    let per_dpu_pool = length.saturating_sub(reserved.len() as u64);
    let asns = Asns {
        metallb,
        range_start: n.bgp_asn_start,
        range_end: n.bgp_asn_end,
        reserved_in_range: reserved,
        per_dpu_pool,
        dpus: sd.counts.dpus,
        spare: i64::try_from(per_dpu_pool)
            .unwrap_or(i64::MAX)
            .saturating_sub(i64::from(sd.counts.dpus)),
    };

    let controllers = nodes.len() as u64;
    let loopbacks = Loopbacks {
        control_plane_prefix: n.forge_dpu_loopback_prefix.to_string(),
        control_plane_used: (control_plane_dpu && controllers > 0)
            .then(|| {
                Some(format!(
                    "{}-{}",
                    nth(&n.forge_dpu_loopback_prefix, 1)?,
                    nth(&n.forge_dpu_loopback_prefix, controllers)?
                ))
            })
            .flatten(),
        control_plane_capacity: addresses(&n.forge_dpu_loopback_prefix),
        control_plane_demand: if control_plane_dpu {
            controllers + 1
        } else {
            0
        },
        managed_pool: n.pools.dpu_loopback.as_ref().map(managed_pool),
        dpus: sd.counts.dpus,
    };

    let seg = |name: String, prefix: &IpNet, gateway: IpAddr, mtu: u32| SegmentValues {
        name,
        prefix: prefix.to_string(),
        gateway,
        mtu,
        addresses: addresses(prefix),
    };
    let s = &n.segments;
    let mut segments = vec![seg(
        "admin".into(),
        &s.admin.prefix,
        s.admin.gateway,
        s.admin.mtu,
    )];
    segments.extend(
        s.control_plane_oob_labelled()
            .into_iter()
            .map(|(suffix, o)| {
                seg(
                    format!("controlPlaneOob{suffix}"),
                    &o.prefix,
                    o.gateway,
                    o.mtu,
                )
            }),
    );
    segments.extend(s.managed_host_bmc.iter().map(|b| {
        seg(
            format!("managedHostBmc {}", b.switch_name),
            &b.prefix,
            b.gateway,
            b.mtu,
        )
    }));
    segments.extend(s.host_inband.iter().map(|h| {
        seg(
            format!("hostInband {}", h.name),
            &h.prefix,
            h.gateway,
            h.mtu,
        )
    }));

    let vip = |source: String, address: IpAddr| {
        let pool = n.service_vip_prefix(&address);
        Vip {
            source,
            address,
            pool: pool.map(|(key, prefix)| format!("{key} {prefix}")),
            in_pool: pool.is_some_and(|(_, prefix)| prefix.contains(&address)),
        }
    };
    let mut service_vips: Vec<Vip> = n
        .service_vips
        .all()
        .into_iter()
        .map(|(key, ip)| vip(format!("network.serviceVips.{key}"), ip))
        .collect();
    service_vips.push(vip(
        "network.kubernetes.apiVip".to_string(),
        n.kubernetes.api_vip,
    ));

    Derived {
        site: sd.site.name.clone(),
        control_plane_dpu,
        site_controllers,
        asns,
        loopbacks,
        segments,
        service_vips,
    }
}

/// The `n`th address of a prefix, the network address being 0; `None` past its end.
fn nth(p: &IpNet, n: u64) -> Option<IpAddr> {
    let ip = match p {
        IpNet::V4(p) => IpAddr::V4(
            u32::from(p.network())
                .checked_add(u32::try_from(n).ok()?)?
                .into(),
        ),
        IpNet::V6(p) => IpAddr::V6(u128::from(p.network()).checked_add(u128::from(n))?.into()),
    };
    p.contains(&ip).then_some(ip)
}

/// Addresses in a prefix, saturating for an IPv6 prefix wider than 64 host bits.
fn addresses(p: &IpNet) -> u64 {
    let host_bits = u32::from(p.max_prefix_len() - p.prefix_len());
    if host_bits >= 64 {
        u64::MAX
    } else {
        1u64 << host_bits
    }
}

fn managed_pool(p: &AddressPool) -> ManagedPool {
    ManagedPool {
        stated_as: match &p.prefix {
            Some(prefix) => format!("prefix {prefix}"),
            None => "ranges".to_string(),
        },
        // The count the gate uses: a prefix less its broadcast address, ranges merged.
        capacity: p.capacity(),
    }
}

pub(crate) fn json(d: &Derived) -> eyre::Result<String> {
    Ok(serde_json::to_string_pretty(d)?)
}

/// The text form: one section per kind of value.
pub(crate) fn text(d: &Derived) -> String {
    let mut out = String::new();
    writeln!(out, "derived values for {}", d.site).ok();
    writeln!(out, "\nsite controllers").ok();
    for c in &d.site_controllers {
        write!(out, "  nodeId {} {}:", c.node_id, c.host_name).ok();
        if d.control_plane_dpu {
            let show =
                |v: Option<IpAddr>| v.map_or("outside the prefix".to_string(), |v| v.to_string());
            writeln!(
                out,
                " ASN {} (the builder renders {}), DPU loopback {}, control-plane /31 DPU {} host {}",
                c.asn.map_or("?".to_string(), |a| a.to_string()),
                c.builder_asn.map_or("?".to_string(), |a| a.to_string()),
                show(c.dpu_loopback),
                show(c.dpu_address),
                show(c.host_address)
            )
            .ok();
        } else if c.tor_peers.is_empty() {
            writeln!(out, " no control-plane DPU, no ToR peers stated").ok();
        } else {
            writeln!(
                out,
                " no control-plane DPU, ToR peers {}",
                c.tor_peers.join(", ")
            )
            .ok();
        }
    }
    let a = &d.asns;
    writeln!(out, "\nASNs").ok();
    writeln!(
        out,
        "  MetalLB {}; range {}-{}; reserved in range {}",
        a.metallb,
        a.range_start,
        a.range_end,
        a.reserved_in_range
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    )
    .ok();
    writeln!(
        out,
        "  per-DPU pool {} for {} DPUs ({:+} spare)",
        a.per_dpu_pool, a.dpus, a.spare
    )
    .ok();
    let l = &d.loopbacks;
    writeln!(out, "\nloopbacks").ok();
    if d.control_plane_dpu {
        writeln!(
            out,
            "  control-plane DPUs: {} holds {} addresses for {} needed{}",
            l.control_plane_prefix,
            l.control_plane_capacity,
            l.control_plane_demand,
            l.control_plane_used
                .as_ref()
                .map_or(String::new(), |u| format!("; taken {u}"))
        )
        .ok();
    } else {
        writeln!(out, "  control-plane DPUs: none").ok();
    }
    match &l.managed_pool {
        Some(m) => {
            writeln!(
                out,
                "  managed DPUs: {} holds {} addresses for {} DPUs",
                m.stated_as, m.capacity, l.dpus
            )
            .ok();
        }
        None => {
            writeln!(
                out,
                "  managed DPUs: network.pools.dpuLoopback not stated (the TOML's [pools.lo-ip] is read by the check)"
            )
            .ok();
        }
    }
    writeln!(
        out,
        "\nsegments (the reserved block is the TOML table's `reserve_first`, not read here)"
    )
    .ok();
    for s in &d.segments {
        writeln!(
            out,
            "  {}: {} gateway {} mtu {} ({} addresses)",
            s.name, s.prefix, s.gateway, s.mtu, s.addresses
        )
        .ok();
    }
    writeln!(out, "\nservice VIPs").ok();
    for v in &d.service_vips {
        writeln!(
            out,
            "  {} {} {}",
            v.source,
            v.address,
            match (&v.pool, v.in_pool) {
                (Some(p), true) => format!("in {p}"),
                (Some(p), false) => format!("OUTSIDE {p}"),
                (None, _) => "no pool stated for its family".to_string(),
            }
        )
        .ok();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::Checklist;
    use crate::fixture::Example;
    use crate::harness::Ctx;
    use crate::register::Register;

    /// A site with several control-plane OOB segments lists each, named by its prefix; one
    /// segment keeps the name `controlPlaneOob`.
    #[test]
    fn control_plane_oob_segments_are_named_by_prefix_when_there_are_several() {
        let names = |ex: &Example| {
            let sd = crate::sitedef::load(&ex.path("site-def.yaml")).expect("loads");
            derive(&sd, true)
                .segments
                .into_iter()
                .filter(|s| s.name.starts_with("controlPlaneOob"))
                .map(|s| (s.name, s.prefix))
                .collect::<Vec<_>>()
        };
        let one = Example::new();
        assert_eq!(
            names(&one),
            [("controlPlaneOob".to_string(), "10.10.248.48/28".to_string())]
        );
        let two = Example::new();
        two.splice("site-def.yaml", "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }]", "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }, { prefix: 10.10.249.48/28, gateway: 10.10.249.62, mtu: 1500 }]");
        assert_eq!(
            names(&two),
            [
                (
                    "controlPlaneOob[10.10.248.48/28]".to_string(),
                    "10.10.248.48/28".to_string()
                ),
                (
                    "controlPlaneOob[10.10.249.48/28]".to_string(),
                    "10.10.249.48/28".to_string()
                ),
            ]
        );
    }

    /// The values for the example copy `ex`, and what `check` observes on the same copy.
    fn derive_and_observe(ex: &Example, check: &str) -> (Derived, String) {
        let path = ex.path("site-def.yaml");
        let sd = crate::sitedef::load(&path).expect("the example loads");
        let decisions = crate::gate::effective_decisions(&sd, Register::builtin());
        let d = derive(&sd, true);
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &path,
            decisions: &decisions,
            evidence: None,
        };
        let rows = Checklist::Config.run(&ctx, &[check.to_string()], &[]);
        assert_eq!(rows.len(), 1, "{check}");
        (d, rows[0].observed.clone())
    }

    fn ip(s: &str) -> Option<IpAddr> {
        Some(s.parse().unwrap())
    }

    /// The example site, worked out by hand: three controllers at nodeIds 1 to 3 on
    /// `bgpAsnStart` 4244766860, the control-plane /29 10.10.248.88 (a /31 each, the DPU
    /// first) and the loopback /26 10.10.63.128 (one each from .129).
    #[test]
    fn the_example_site_prints_the_hand_written_values() {
        let ex = Example::new();
        let sd = crate::sitedef::load(&ex.path("site-def.yaml")).unwrap();
        let d = derive(&sd, true);
        let node = |id: u32, name: &str, asn: u32, lo: &str, dpu: &str, host: &str| Controller {
            node_id: id,
            host_name: name.to_string(),
            asn: Some(asn),
            builder_asn: Some(u64::from(asn)),
            dpu_loopback: ip(lo),
            dpu_address: ip(dpu),
            host_address: ip(host),
            tor_peers: Vec::new(),
        };
        assert_eq!(
            d.site_controllers,
            vec![
                node(
                    1,
                    "sc1",
                    4244766861,
                    "10.10.63.129",
                    "10.10.248.88",
                    "10.10.248.89"
                ),
                node(
                    2,
                    "sc2",
                    4244766862,
                    "10.10.63.130",
                    "10.10.248.90",
                    "10.10.248.91"
                ),
                node(
                    3,
                    "sc3",
                    4244766863,
                    "10.10.63.131",
                    "10.10.248.92",
                    "10.10.248.93"
                ),
            ]
        );
        // 4244766860 to 4244767060 is 201 ASNs; MetalLB and the three controllers hold 4.
        assert_eq!(
            d.asns,
            Asns {
                metallb: 4244766860,
                range_start: 4244766860,
                range_end: 4244767060,
                reserved_in_range: vec![4244766860, 4244766861, 4244766862, 4244766863],
                per_dpu_pool: 197,
                dpus: 128,
                spare: 69,
            }
        );
        assert_eq!(
            d.loopbacks,
            Loopbacks {
                control_plane_prefix: "10.10.63.128/26".to_string(),
                control_plane_used: Some("10.10.63.129-10.10.63.131".to_string()),
                control_plane_capacity: 64,
                control_plane_demand: 4,
                managed_pool: Some(ManagedPool {
                    stated_as: "prefix 10.10.62.0/24".to_string(),
                    capacity: 255,
                }),
                dpus: 128,
            }
        );
        let segments: Vec<(&str, &str, u64)> = d
            .segments
            .iter()
            .map(|s| (s.name.as_str(), s.prefix.as_str(), s.addresses))
            .collect();
        assert_eq!(
            segments,
            vec![
                ("admin", "10.10.60.0/24", 256),
                ("controlPlaneOob", "10.10.248.48/28", 16),
                ("managedHostBmc dc1-m01-ipmitor-01", "10.10.250.0/25", 128),
                ("managedHostBmc dc1-m02-ipmitor-01", "10.10.250.128/25", 128),
                ("hostInband rack1", "10.10.72.0/23", 512),
            ]
        );
        let vips: Vec<(&str, String, bool)> = d
            .service_vips
            .iter()
            .map(|v| (v.source.as_str(), v.address.to_string(), v.in_pool))
            .collect();
        assert_eq!(
            vips.len(),
            11,
            "api, dhcp, 2 dns, 3 ntp, pxe, ssh, unbound, k8s api"
        );
        assert_eq!(
            vips[0],
            ("network.serviceVips.api", "10.10.126.208".to_string(), true)
        );
        assert_eq!(
            vips[3],
            (
                "network.serviceVips.dns[1]",
                "10.10.126.196".to_string(),
                true
            )
        );
        assert_eq!(
            vips[10],
            (
                "network.kubernetes.apiVip",
                "10.10.126.193".to_string(),
                true
            )
        );
        assert!(d.service_vips.iter().all(|v| v.in_pool));
    }

    /// The values move with the site definition as the checks do: each case changes the
    /// example, and the check that compares the value names the value printed.
    #[test]
    fn a_changed_site_definition_moves_the_value_the_check_names() {
        struct Case {
            name: &'static str,
            splice: (&'static str, &'static str),
            check: &'static str,
            /// The printed value the check must also name.
            printed: fn(&Derived) -> String,
            /// The value expected, so a wrong derivation fails here and not only by mismatch.
            expect: &'static str,
        }
        let cases = [
            Case {
                name: "another bgpAsnStart moves every node's ASN",
                splice: ("bgpAsnStart: 4244766860 ", "bgpAsnStart: 4244766870 "),
                check: "config.sitedef.agreement",
                printed: |d| d.site_controllers[0].asn.unwrap().to_string(),
                expect: "4244766871",
            },
            Case {
                name: "an asnLayout override moves one node's ASN, not the builder's",
                splice: (
                    "  siteControllerMtuSize: 9000\n",
                    "  asnLayout: { siteControllers: { 1: 4244766999 } }\n  siteControllerMtuSize: 9000\n",
                ),
                check: "config.sitedef.agreement",
                printed: |d| d.site_controllers[0].asn.unwrap().to_string(),
                expect: "4244766999",
            },
            Case {
                name: "a loopback prefix inside the managed pool moves the controllers' loopbacks",
                splice: (
                    "forgeDpuLoopbackPrefix: 10.10.63.128/26",
                    "forgeDpuLoopbackPrefix: 10.10.62.0/26",
                ),
                check: "config.consistency.pools",
                printed: |d| d.site_controllers[0].dpu_loopback.unwrap().to_string(),
                expect: "10.10.62.1",
            },
        ];
        for c in cases {
            let ex = Example::new();
            ex.splice("site-def.yaml", c.splice.0, c.splice.1);
            let (d, observed) = derive_and_observe(&ex, c.check);
            let printed = (c.printed)(&d);
            assert_eq!(printed, c.expect, "{}", c.name);
            assert!(
                observed.contains(&printed),
                "{}: {} does not name {printed}: {observed}",
                c.name,
                c.check
            );
        }
    }

    /// The builder numbers the nodes from the MetalLB ASN, `asnLayout.siteControllerRoutes` where
    /// the site overrides `bgpAsnStart`, so with the routes ASN and the controllers' ASNs laid
    /// out together the builder's ASN equals the stated one; on the convention it is
    /// `bgpAsnStart` + position.
    #[test]
    fn the_builder_asn_starts_from_the_routes_asn() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "  siteControllerMtuSize: 9000\n",
            "  asnLayout: { siteControllerRoutes: 4244766900, siteControllers: { 1: 4244766901, 2: 4244766902, 3: 4244766903 } }\n  siteControllerMtuSize: 9000\n",
        );
        let sd = crate::sitedef::load(&ex.path("site-def.yaml")).unwrap();
        let d = derive(&sd, true);
        for c in &d.site_controllers {
            assert_eq!(c.builder_asn, c.asn.map(u64::from), "{c:?}");
        }
        assert_eq!(d.site_controllers[0].builder_asn, Some(4244766901));
    }

    /// Managed pool ranges count each address once, a prefix of another size its own.
    #[test]
    fn a_ranges_pool_counts_distinct_addresses() {
        let pool = |text: &str| managed_pool(&serde_yaml::from_str::<AddressPool>(text).unwrap());
        assert_eq!(
            pool(
                "ranges: [{start: 10.0.0.1, end: 10.0.0.10}, {start: 10.0.0.5, end: 10.0.0.20}, {start: 10.0.1.0, end: 10.0.1.3}]"
            ),
            ManagedPool {
                stated_as: "ranges".into(),
                capacity: 24
            }
        );
        assert_eq!(
            pool("prefix: 10.0.0.0/28"),
            ManagedPool {
                stated_as: "prefix 10.0.0.0/28".into(),
                capacity: 15
            }
        );
    }

    /// Without a control-plane DPU the DPU values are absent and the ToR peers are listed.
    #[test]
    fn a_site_without_a_control_plane_dpu_lists_tor_peers_instead() {
        let sd = crate::sitedef::load(&Example::new().path("site-def.yaml")).unwrap();
        let d = derive(&sd, false);
        assert!(!d.control_plane_dpu);
        for c in &d.site_controllers {
            assert!(c.asn.is_none() && c.dpu_loopback.is_none() && c.dpu_address.is_none());
        }
        assert!(text(&d).contains("no control-plane DPU"));
        assert_eq!(
            d.loopbacks.control_plane_demand, 0,
            "no DPU takes no controller loopback"
        );
        assert!(text(&d).contains("control-plane DPUs: none"));
        assert!(!json(&d).unwrap().contains("dpuLoopback\": \"10"));
    }
}
