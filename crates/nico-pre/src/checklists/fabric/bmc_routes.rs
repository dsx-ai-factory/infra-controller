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

//! `fabric.bmc-segments.routes`: each control-plane DPU has a route to every managed-host BMC
//! segment.
//!
//! The BMC and DPU OOB ports of the managed hosts sit in the `managedHostBmc` segments. NICo's
//! services answer them through the control plane, and the replies need a route there: with the
//! SMN on the control-plane DPU the datacenter exports the BMC networks with the managed-node BMC
//! route target and the DPU imports them into its control-plane VRF; otherwise the DPU learns
//! them from the ToR. Nothing has to be in the segment to read this: the check reads the DPU's
//! routing table over `dpuSsh` (`show ip route [vrf <vrf>] json`, in the `doca-hbn` container) and
//! works out, from the routes FRR has installed, which route the kernel would use for every part
//! of each segment: the longest installed match, as for a packet. A route in the RIB that FRR did
//! not install carries nothing and does not count.
//!
//! A segment every part of which is forwarded by an installed route, an aggregate included,
//! passes. A part whose longest installed match is a blackhole, reject or prohibit route fails,
//! whether the discard covers the segment or only a piece of it. A route that covers part of the
//! segment, or only the default route, is a warning: the traffic may still arrive, but not by the
//! route the datacenter was to advertise. No installed route at all is a failure.

use eyre::eyre;
use ipnet::IpNet;
use serde_json::Value;

use super::frr;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner};
use crate::sitedef::SiteDef;

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    // With the SMN on the DPU the managed hosts' BMC routes are imported into the control-plane
    // VRF, where the controller's traffic is routed; otherwise they are in the default VRF.
    let vrf = if control_plane_dpu && frr::decided(ctx, "smn", "SMN on the control-plane DPU")? {
        // The control-plane VRF is named by the VNI of `network.fnn`: without it the routes
        // cannot be looked for where they are, and the default VRF would answer for them.
        let fnn = ctx.sd.network.fnn.as_ref().ok_or_else(|| {
            eyre!(
                "the decision `smn` is SMN on the control-plane DPU, but `network.fnn` is not \
                 stated, so the control-plane VRF is not known"
            )
        })?;
        Some(format!("vpc_{}", fnn.control_plane_vni))
    } else {
        None
    };
    check(ctx.sd, control_plane_dpu, vrf.as_deref(), &probe::shared())
}

/// A managed-host BMC segment: what the row calls it and its prefix.
#[derive(Debug, Clone, PartialEq)]
struct Segment {
    name: String,
    prefix: IpNet,
}

fn segments(sd: &SiteDef) -> Vec<Segment> {
    sd.network
        .segments
        .managed_host_bmc
        .iter()
        .map(|s| Segment {
            name: format!("managedHostBmc {}", s.switch_name),
            prefix: s.prefix,
        })
        .collect()
}

/// One route of FRR's table: the entry that is selected for its prefix, or the first.
#[derive(Debug, Clone, PartialEq)]
struct Route {
    prefix: IpNet,
    protocol: String,
    via: String,
    /// Whether the route is in the forwarding table. FRR 9.1 leaves `installed` out of an entry
    /// that is not installed, and a route can be selected and still fail to install, so only
    /// `installed: true` counts: an entry without it is in the RIB and carries no traffic.
    installed: bool,
    /// Whether every next hop discards the traffic: a blackhole, reject or prohibit hop, or one
    /// FRR marks `unreachable` (a Linux blackhole next hop has no subtype flag).
    discards: bool,
}

fn flag(value: &Value, key: &str) -> Option<bool> {
    value.get(key).and_then(Value::as_bool)
}

fn route_discards(route: &Value) -> bool {
    let hops: Vec<&Value> = route
        .get("nexthops")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    !hops.is_empty()
        && hops.iter().all(|n| {
            ["blackhole", "reject", "adminProhibited", "unreachable"]
                .iter()
                .any(|k| flag(n, k) == Some(true))
        })
}

/// `show ip route [vrf <vrf>] json`: every prefix of the table with its route. A reason FRR gave
/// instead of JSON (no such VRF) is the error, as its first line. An empty table is no routes.
fn parse_table(text: &str) -> Result<Vec<Route>, String> {
    let first_line = || {
        text.lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no output")
            .trim()
            .to_string()
    };
    let value: Value = serde_json::from_str(text.trim()).map_err(|_| first_line())?;
    let Some(entries) = value.as_object() else {
        return Err(first_line());
    };
    let mut routes = Vec::new();
    for (key, list) in entries {
        let Ok(prefix) = key.parse::<IpNet>() else {
            continue;
        };
        let Some(list) = list.as_array().filter(|l| !l.is_empty()) else {
            continue;
        };
        // The entry that carries traffic: FRR can mark one entry selected for redistribution and
        // another installed in the forwarding table, so the installed one comes first.
        let route = list
            .iter()
            .find(|r| flag(r, "installed") == Some(true))
            .or_else(|| list.iter().find(|r| flag(r, "selected") == Some(true)))
            .unwrap_or(&list[0]);
        let via = route
            .get("nexthops")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|n| {
                let ip = n.get("ip").and_then(Value::as_str)?;
                let dev = n.get("interfaceName").and_then(Value::as_str);
                Some(dev.map_or(ip.to_string(), |d| format!("{ip} on {d}")))
            })
            .collect::<Vec<_>>()
            .join(", ");
        routes.push(Route {
            prefix,
            protocol: route
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            via,
            installed: flag(route, "installed") == Some(true),
            discards: route_discards(route),
        });
    }
    routes.sort_by_key(|r| (r.prefix.prefix_len(), r.prefix));
    Ok(routes)
}

/// What the installed routes do to the addresses of a prefix, part by part.
#[derive(Debug, Default)]
struct Coverage<'a> {
    /// The installed routes that discard, each the longest match of some part.
    discards: Vec<&'a Route>,
    /// The installed routes that forward, each the longest match of some part.
    forwards: Vec<&'a Route>,
    /// Some part has no installed route, not even a default.
    uncovered: bool,
}

/// Splits `prefix` until no installed route is more specific than a part, then takes for each
/// part the longest installed route that contains it: the route a packet to it would use.
fn cover<'a>(prefix: &IpNet, installed: &[&'a Route], out: &mut Coverage<'a>) {
    let more_specific = installed
        .iter()
        .any(|r| r.prefix.prefix_len() > prefix.prefix_len() && prefix.contains(&r.prefix));
    if more_specific && let Ok(halves) = prefix.subnets(prefix.prefix_len() + 1) {
        for half in halves {
            cover(&half, installed, out);
        }
        return;
    }
    let best = installed
        .iter()
        .filter(|r| r.prefix.contains(prefix))
        .max_by_key(|r| r.prefix.prefix_len())
        .copied();
    let list = match best {
        None => {
            out.uncovered = true;
            return;
        }
        Some(r) if r.discards => &mut out.discards,
        Some(_) => &mut out.forwards,
    };
    if let Some(r) = best
        && !list.iter().any(|seen| seen.prefix == r.prefix)
    {
        list.push(r);
    }
}

/// What one DPU's table says about one segment.
#[derive(Debug, PartialEq)]
enum Finding {
    /// Installed routes forward every part of the segment: the text, and the protocols.
    Routed(String, Vec<String>),
    /// Only a route that covers part of the segment, or the default route.
    Weak(String),
    /// No route at all.
    None(String),
    /// A route covers the segment but carries nothing: it discards the traffic, or is in the RIB
    /// and not installed.
    Dead(String),
}

fn named(routes: &[&Route]) -> String {
    routes
        .iter()
        .map(|r| format!("{} ({})", r.prefix, r.protocol))
        .collect::<Vec<_>>()
        .join(", ")
}

fn judge(segment: &Segment, routes: &[Route]) -> Finding {
    let name = format!("{} {}", segment.name, segment.prefix);
    let installed: Vec<&Route> = routes.iter().filter(|r| r.installed).collect();
    let mut cov = Coverage::default();
    cover(&segment.prefix, &installed, &mut cov);

    if !cov.discards.is_empty() {
        let whole = cov.forwards.is_empty() && !cov.uncovered;
        return Finding::Dead(if whole {
            format!(
                "{name} is matched by {}, which discards the traffic: a blackhole, reject or prohibit route",
                named(&cov.discards)
            )
        } else {
            format!(
                "{name}: {} discards the traffic of part of it: a blackhole, reject or prohibit route",
                named(&cov.discards)
            )
        });
    }
    let specific: Vec<&Route> = cov
        .forwards
        .iter()
        .filter(|r| r.prefix.prefix_len() > 0)
        .copied()
        .collect();
    let default = cov.forwards.iter().find(|r| r.prefix.prefix_len() == 0);
    if !cov.uncovered && default.is_none() {
        let mut protocols: Vec<String> = Vec::new();
        for r in &cov.forwards {
            if !protocols.contains(&r.protocol) {
                protocols.push(r.protocol.clone());
            }
        }
        let routes: Vec<String> = cov
            .forwards
            .iter()
            .map(|r| format!("{} {}", r.protocol, r.prefix))
            .collect();
        return Finding::Routed(
            format!("{}: {}", routes.join(", "), segment.name),
            protocols,
        );
    }
    // A route in the RIB that covers or lies in the segment and was not installed carries nothing.
    let not_installed = routes
        .iter()
        .filter(|r| {
            !r.installed
                && (r.prefix.contains(&segment.prefix) || segment.prefix.contains(&r.prefix))
        })
        .max_by_key(|r| r.prefix.prefix_len());
    if specific.is_empty()
        && default.is_none()
        && let Some(r) = not_installed
    {
        return Finding::Dead(format!(
            "{name} is matched by {} ({}), which is not installed: its next hop is not resolved",
            r.prefix, r.protocol
        ));
    }
    if specific.is_empty() {
        // The default route forwards it: a warning, with the route that is not installed named.
        return match default {
            Some(d) => Finding::Weak(format!(
                "{name} is reached only through the default route ({} via {}){}",
                d.protocol,
                d.via,
                not_installed.map_or(String::new(), |r| format!(
                    "; {} ({}) covers it and is not installed: its next hop is not resolved",
                    r.prefix, r.protocol
                ))
            )),
            None => Finding::None(format!("no route to {name} (not even a default route)")),
        };
    }
    Finding::Weak(format!(
        "{name} is covered only in part, by {}",
        named(&specific)
    ))
}

/// The tables a DPU reads: one per address family the segments use, in `vrf` when there is one.
fn commands(segments: &[Segment], vrf: Option<&str>) -> Vec<(String, String)> {
    let vrf = vrf.map_or(String::new(), |v| format!("vrf {v} "));
    let mut out = Vec::new();
    for (family, wanted) in [("ip", true), ("ipv6", false)] {
        if segments.iter().any(|s| s.prefix.addr().is_ipv4() == wanted) {
            out.push((
                format!("table:{family}"),
                format!("vtysh -c 'show {family} route {vrf}json'"),
            ));
        }
    }
    out
}

fn check(
    sd: &SiteDef,
    control_plane_dpu: bool,
    vrf: Option<&str>,
    runner: &Runner,
) -> eyre::Result<Outcome> {
    if !control_plane_dpu {
        return Ok(Outcome::Skip(
            "no DPU: the control-plane DPUs are what this check reads".to_string(),
        ));
    }
    if let Some(v) = vrf
        && !v
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
    {
        return Err(eyre!("the VRF name `{v}` is not a name FRR takes"));
    }
    let segs = segments(sd);
    if segs.is_empty() {
        return Ok(Outcome::Skip(
            "no managedHostBmc segment is stated".to_string(),
        ));
    }
    let dpus = frr::dpus(sd);
    if dpus.read.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no site controller states dpuSsh{}",
            frr::deferred_note(&dpus.deferred)
        )));
    }
    // The whole routing table is read: more than the default limit of the runner.
    let runner = &runner.clone().with_max_output(frr::LARGE_TABLE_LIMIT);
    let owned = commands(&segs, vrf);
    let cmds: Vec<(&str, &str)> = owned
        .iter()
        .map(|(l, c)| (l.as_str(), c.as_str()))
        .collect();
    let (mut fails, mut warns, mut unreached, mut held) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for dpu in &dpus.read {
        let sc = dpu.controller;
        let sections = match frr::read_hbn(runner, &dpu.target, &cmds) {
            Ok(s) => s,
            Err(e) => {
                unreached.push(format!("the DPU of {}: {e}", sc.host_name));
                continue;
            }
        };
        // A command that failed never gets here: `read_hbn` told it as a read error, whatever it
        // printed (FRR prints `{}` for a VRF it does not have and exits with a status).
        let table = |family: &str| {
            parse_table(sections.get(&format!("table:{family}")).unwrap_or_default())
        };
        let (v4, v6) = (table("ip"), table("ipv6"));
        let (mut routed, mut protocols) = (0, Vec::<String>::new());
        let mut said: Vec<String> = Vec::new();
        for seg in &segs {
            let routes = match if seg.prefix.addr().is_ipv4() {
                &v4
            } else {
                &v6
            } {
                Ok(routes) => routes,
                Err(e) => {
                    // The table of a family is read once: its error is said once.
                    if !said.contains(e) {
                        said.push(e.clone());
                        unreached.push(format!("the DPU of {}: {e}", sc.host_name));
                    }
                    continue;
                }
            };
            match judge(seg, routes) {
                Finding::Routed(_, used) => {
                    routed += 1;
                    for p in used {
                        if !protocols.contains(&p) {
                            protocols.push(p);
                        }
                    }
                }
                Finding::Weak(w) => warns.push(format!("the DPU of {}: {w}", sc.host_name)),
                Finding::None(w) | Finding::Dead(w) => {
                    fails.push(format!("the DPU of {}: {w}", sc.host_name));
                }
            }
        }
        if routed > 0 {
            held.push(format!(
                "{}: {routed} BMC segment prefixes routed ({})",
                sc.host_name,
                protocols.join(", ")
            ));
        }
    }
    let note = frr::deferred_note(&dpus.deferred);
    // The route target the site states for the managed-node BMC networks, not a fixed number.
    let bmc_target = super::bmc_gateway::managed_node_bmc_target(sd);
    let where_ = vrf.map_or(String::new(), |v| format!(" in VRF {v}"));
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{}{where_}{note}", fails.join("; ")),
            fix: format!(
                "the datacenter's export of the managed-node BMC networks ({bmc_target} with the \
                 SMN on the DPU) and the DPU's import of it, or the ToR's advertisement of the \
                 prefix"
            ),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!(
            "could not read the BMC segment routes of {}",
            unreached.join("; ")
        ));
    }
    if !warns.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{}{where_}{note}", warns.join("; ")),
            fix: format!(
                "advertise the BMC segment prefixes to the DPU ({bmc_target} with the SMN on the \
                 DPU), so the replies do not depend on a default route or an aggregate that does \
                 not cover the segment"
            ),
        });
    }
    Ok(Outcome::Pass(format!("{}{where_}{note}", held.join("; "))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::fabric::frr::fixture_section;
    use crate::fixture::Example;

    /// What FRR 9.1 printed for an address under a /24 static route, for one only the default
    /// route covers, for one nothing covers, and for a VRF it does not have (captured in a
    /// container): each is a table of the routes that matched.
    const REAL: &str = include_str!("fixtures/frr-prefix-route-linux.txt");

    fn real(heading: &str) -> String {
        fixture_section(REAL, heading)
    }

    fn segment(prefix: &str) -> Segment {
        Segment {
            name: "managedHostBmc dc1-m01-ipmitor-01".to_string(),
            prefix: prefix.parse().unwrap(),
        }
    }

    /// A route of a table: installed and forwarding unless the flags say otherwise.
    fn route(prefix: &str, protocol: &str) -> Route {
        Route {
            prefix: prefix.parse().unwrap(),
            protocol: protocol.to_string(),
            via: "169.254.0.1".to_string(),
            installed: true,
            discards: false,
        }
    }

    fn hole(prefix: &str) -> Route {
        Route {
            discards: true,
            ..route(prefix, "static")
        }
    }

    fn down(prefix: &str) -> Route {
        Route {
            installed: false,
            ..route(prefix, "bgp")
        }
    }

    /// Real FRR output read: the routes of the table with their protocol and next hop, the default
    /// route as it is, nothing when the table is empty, and the reason when FRR gave no JSON.
    #[test]
    fn real_frr_output_is_read_as_a_table() {
        let agg = parse_table(&real("show ip route 10.10.250.2 json")).unwrap();
        assert_eq!(
            agg,
            [Route {
                prefix: "10.10.250.0/24".parse().unwrap(),
                protocol: "static".to_string(),
                via: "172.17.0.1 on eth0".to_string(),
                installed: true,
                discards: false,
            }]
        );
        let default = parse_table(&real(
            "show ip route 10.10.251.2 json: an address only the default",
        ))
        .unwrap();
        assert_eq!(
            default
                .iter()
                .map(|r| (r.prefix.to_string(), r.protocol.as_str()))
                .collect::<Vec<_>>(),
            [("0.0.0.0/0".to_string(), "kernel")]
        );
        assert!(
            parse_table(&real("show ip route 10.10.251.2 json: an address nothing"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            parse_table(&real("show ip route vrf vpc_60020")).unwrap_err(),
            "% VRF vpc_60020 not found"
        );
        assert!(parse_table("{}").unwrap().is_empty());
    }

    /// A segment is judged by the routes that carry its traffic: a route that covers it, an
    /// aggregate included, passes; the default route alone, or a route that covers part of it, is
    /// weak and named; no route fails.
    #[test]
    fn a_segment_is_judged_by_the_route_that_covers_it() {
        let seg = segment("10.10.250.0/25");
        assert!(matches!(
            judge(&seg, &[route("10.10.250.0/25", "bgp")]),
            Finding::Routed(..)
        ));
        let Finding::Routed(text, protocols) = judge(&seg, &[route("10.10.250.0/24", "bgp")])
        else {
            panic!("aggregate")
        };
        assert_eq!(
            text,
            "bgp 10.10.250.0/24: managedHostBmc dc1-m01-ipmitor-01"
        );
        assert_eq!(protocols, ["bgp"]);
        let Finding::Weak(w) = judge(&seg, &[route("0.0.0.0/0", "bgp")]) else {
            panic!("default")
        };
        assert!(w.contains("only through the default route"), "{w}");
        let Finding::Weak(w) = judge(&seg, &[route("10.10.250.0/26", "bgp")]) else {
            panic!("part")
        };
        assert!(w.contains("covered only in part, by 10.10.250.0/26"), "{w}");
        let Finding::None(w) = judge(&seg, &[]) else {
            panic!("none")
        };
        assert!(
            w.contains("no route to managedHostBmc dc1-m01-ipmitor-01 10.10.250.0/25"),
            "{w}"
        );
        // A route elsewhere is no route for the segment.
        assert!(matches!(
            judge(&seg, &[route("10.10.251.0/24", "bgp")]),
            Finding::None(_)
        ));
    }

    /// One table per address family the segments use, in the control-plane VRF when the SMN is on
    /// the DPU.
    #[test]
    fn the_tables_are_read_in_the_vrf() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let segs = segments(ctx.sd);
            assert_eq!(segs.len(), 2);
            let cmds = commands(&segs, Some("vpc_60020"));
            assert_eq!(
                cmds,
                [(
                    "table:ip".to_string(),
                    "vtysh -c 'show ip route vrf vpc_60020 json'".to_string()
                )]
            );
            assert_eq!(commands(&segs, None)[0].1, "vtysh -c 'show ip route json'");
            let both = [segment("10.10.250.0/25"), segment("2001:db8::/64")];
            assert_eq!(
                commands(&both, None)
                    .iter()
                    .map(|c| c.0.as_str())
                    .collect::<Vec<_>>(),
                ["table:ip", "table:ipv6"]
            );
        });
    }

    /// A stand-in `ssh`: each DPU prints the table given.
    fn site(dir: &std::path::Path, table: &str) -> Runner {
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!(
                "echo '@@nico-pre:table:ip@@'\ncat <<'NICO_EOF'\n{table}\nNICO_EOF\nprintf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example: a table that covers both segments passes in the
    /// control-plane VRF; the default route alone is a warning naming the segments; no route at all
    /// fails; a VRF the DPU does not have is an error carrying FRR's words.
    #[test]
    fn the_check_reads_every_dpu_for_every_segment() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let agg = real("show ip route 10.10.250.2 json");
            let default = real("show ip route 10.10.251.2 json: an address only the default");
            let none = real("show ip route 10.10.251.2 json: an address nothing");
            let vrf = Some("vpc_60020");

            let outcome = check(ctx.sd, true, vrf, &site(dir.path(), &agg)).unwrap();
            assert_eq!(
                outcome,
                Outcome::Pass(
                    "sc1: 2 BMC segment prefixes routed (static); \
                     sc2: 2 BMC segment prefixes routed (static); \
                     sc3: 2 BMC segment prefixes routed (static) in VRF vpc_60020"
                        .to_string()
                )
            );

            let outcome = check(ctx.sd, true, vrf, &site(dir.path(), &default)).unwrap();
            let Outcome::Warn { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("the DPU of sc1: managedHostBmc dc1-m02-ipmitor-01 10.10.250.128/25 is reached only through the default route"),
                "{observed}"
            );

            let outcome = check(ctx.sd, true, vrf, &site(dir.path(), &none)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("no route to managedHostBmc dc1-m01-ipmitor-01 10.10.250.0/25")
                    && observed.ends_with("in VRF vpc_60020"),
                "{observed}"
            );

            let missing = real("show ip route vrf vpc_60020");
            let err = check(ctx.sd, true, vrf, &site(dir.path(), &missing))
                .unwrap_err()
                .to_string();
            assert!(err.contains("the DPU of sc1: % VRF vpc_60020 not found"), "{err}");

            let outcome = probe::with_test_runner(site(dir.path(), &agg), || run(ctx).unwrap());
            assert!(matches!(outcome, Outcome::Pass(_)), "{outcome:?}");
        });
    }

    /// FRR prints `{}` for a VRF it does not have and exits with a status: that is a read that
    /// failed, not a table with no routes, and the segments are not reported as having no route.
    #[test]
    fn a_missing_vrf_is_not_an_empty_table() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ssh");
            probe::write_script(
                &path,
                "echo '@@nico-pre:table:ip@@'; echo '{}'\n\
                 echo '@@nico-pre-status@@ 1 % VRF vpc_60020 not found'\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2",
            );
            let runner = Runner::default().with_ssh_program(path);
            let err = check(ctx.sd, true, Some("vpc_60020"), &runner)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("the command `table:ip` failed: % VRF vpc_60020 not found (exit 1)"),
                "{err}"
            );
        });
    }

    /// With no DPU, no segment, or no `dpuSsh` the check skips; a VRF name FRR would not take is
    /// refused before anything is sent.
    #[test]
    fn nothing_to_read_is_a_skip() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            assert!(matches!(
                check(ctx.sd, false, None, &Runner::default()).unwrap(),
                Outcome::Skip(w) if w.contains("no DPU")
            ));
            let err = check(ctx.sd, true, Some("vpc; reboot"), &Runner::default())
                .unwrap_err()
                .to_string();
            assert!(err.contains("not a name FRR takes"), "{err}");
        });
        let example = Example::new();
        for ip in [55, 56, 57] {
            example.splice(
                "site-def.yaml",
                &format!("dpuSsh: {{ address: 10.10.248.{ip}, user: ubuntu }},"),
                "",
            );
        }
        example.with_ctx(|ctx| {
            assert!(matches!(
                check(ctx.sd, true, None, &Runner::default()).unwrap(),
                Outcome::Skip(w) if w.contains("no site controller states dpuSsh")
            ));
        });
    }

    /// The JSON FRR 9.1 prints for a covering static route: `nexthop` is the next hop's JSON,
    /// `flags` the route's own `selected` and `installed`.
    fn covering(prefix: &str, flags: &str, nexthop: &str) -> String {
        format!(
            r#"{{"{prefix}":[{{"prefix":"{prefix}","protocol":"static",{flags}"nexthops":[{nexthop}]}}]}}"#
        )
    }

    /// A route that discards the traffic, or that is in the RIB and not installed, is not a route
    /// for the segment; a selected and installed one still is.
    #[test]
    fn a_route_that_discards_or_is_not_installed_is_not_a_route() {
        let segment = segment("10.10.250.0/25");
        let judged = |text: &str| judge(&segment, &parse_table(text).unwrap());
        let up = r#""selected":true,"installed":true,"#;
        let hop = r#"{"ip":"10.10.248.1","interfaceName":"vlan1","active":true}"#;
        assert!(matches!(
            judged(&covering("10.10.250.0/24", up, hop)),
            Finding::Routed(..)
        ));
        for (name, text, why) in [
            (
                "a blackhole",
                covering(
                    "10.10.250.0/24",
                    up,
                    r#"{"blackhole":true,"unreachable":true}"#,
                ),
                "discards the traffic",
            ),
            (
                "a reject route",
                covering(
                    "10.10.250.0/24",
                    up,
                    r#"{"reject":true,"unreachable":true}"#,
                ),
                "discards the traffic",
            ),
            (
                "an administratively prohibited route",
                covering(
                    "10.10.250.0/24",
                    up,
                    r#"{"adminProhibited":true,"unreachable":true}"#,
                ),
                "discards the traffic",
            ),
            (
                "a next hop marked only unreachable",
                covering("10.10.250.0/24", up, r#"{"unreachable":true}"#),
                "discards the traffic",
            ),
            (
                "a selected route that is not installed",
                covering(
                    "10.10.250.0/24",
                    r#""selected":true,"installed":false,"#,
                    hop,
                ),
                "not installed",
            ),
            (
                "a selected route with no installed member",
                covering("10.10.250.0/24", r#""selected":true,"#, hop),
                "not installed",
            ),
            (
                "a route that is neither selected nor installed",
                covering("10.10.250.0/24", "", hop),
                "not installed",
            ),
        ] {
            let Finding::Dead(text) = judged(&text) else {
                panic!("{name} is not dead")
            };
            assert!(text.contains(why), "{name}: {text}");
        }
        // One forwarding next hop beside a discard one is still a route.
        let mixed = format!(r#"{hop},{{"blackhole":true}}"#);
        assert!(matches!(
            judged(&covering("10.10.250.0/24", up, &mixed)),
            Finding::Routed(..)
        ));
    }

    /// The routes that carry the traffic are the longest installed matches, part by part: an
    /// uninstalled route does not shadow an installed aggregate; a discard that is the longest
    /// match of any part fails, whether beside a forwarding route or under an aggregate, and not
    /// when forwarding routes cover everything it would have taken.
    #[test]
    fn the_longest_installed_match_decides_each_part() {
        let seg = segment("10.10.250.0/25");
        let fails = |routes: &[Route]| matches!(judge(&seg, routes), Finding::Dead(_));
        let routed = |routes: &[Route]| matches!(judge(&seg, routes), Finding::Routed(..));

        // An uninstalled /28 in the RIB does not hide the installed /24 that forwards.
        assert!(routed(&[
            down("10.10.250.0/28"),
            route("10.10.250.0/24", "bgp")
        ]));
        // A discard beside a forwarding route, both inside the segment: part of it is dropped.
        let Finding::Dead(why) = judge(
            &seg,
            &[route("10.10.250.0/26", "bgp"), hole("10.10.250.64/26")],
        ) else {
            panic!("not dead")
        };
        assert!(
            why.contains("10.10.250.64/26 (static) discards the traffic of part of it"),
            "{why}"
        );
        // A discard under an aggregate, with forwarding exceptions that cover all of it: no
        // destination uses the discard. With one exception missing, the other half is dropped.
        let exceptions = [
            route("10.10.250.0/24", "bgp"),
            hole("10.10.250.64/26"),
            route("10.10.250.64/27", "bgp"),
            route("10.10.250.96/27", "bgp"),
        ];
        assert!(routed(&exceptions));
        assert!(fails(&exceptions[..3]));
        // A discard of the segment's own prefix with a forwarding route for one half of it.
        assert!(fails(&[
            hole("10.10.250.0/25"),
            route("10.10.250.0/26", "bgp")
        ]));
        // A discard that a more specific forwarding route covers entirely.
        assert!(routed(&[
            hole("10.10.250.0/24"),
            route("10.10.250.0/25", "bgp")
        ]));
        // A discard outside the segment is not its business.
        assert!(routed(&[
            route("10.10.250.0/25", "bgp"),
            hole("10.10.251.0/24")
        ]));
        // The default route does not hide a blackhole inside the segment.
        assert!(fails(&[
            route("0.0.0.0/0", "kernel"),
            hole("10.10.250.0/26")
        ]));
        // An installed default forwards a segment an uninstalled BGP route covers: a warning that
        // names the route, not a failure; with no default it is a failure.
        let Finding::Weak(why) = judge(
            &seg,
            &[route("0.0.0.0/0", "kernel"), down("10.10.250.0/24")],
        ) else {
            panic!("not a warning")
        };
        assert!(
            why.contains("10.10.250.0/24 (bgp) covers it and is not installed"),
            "{why}"
        );
        assert!(fails(&[down("10.10.250.0/24")]));
    }

    /// FRR can mark one entry of a prefix selected and install another: the installed one is the
    /// route that carries traffic.
    #[test]
    fn the_installed_entry_of_a_prefix_is_the_route() {
        let table = r#"{"10.10.250.0/24":[
            {"prefix":"10.10.250.0/24","protocol":"bgp","selected":true,"nexthops":[{"ip":"10.0.0.1"}]},
            {"prefix":"10.10.250.0/24","protocol":"static","installed":true,"nexthops":[{"ip":"10.0.0.2"}]}
        ]}"#;
        let routes = parse_table(table).unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(
            (routes[0].protocol.as_str(), routes[0].installed),
            ("static", true)
        );
        assert!(matches!(
            judge(&segment("10.10.250.0/25"), &routes),
            Finding::Routed(..)
        ));
    }
}
