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

//! `fabric.vip.return-path`: on each site controller, the reply of every boot-path VIP to every
//! prefix it must answer leaves through the path the plan states.
//!
//! The check has two parts. Gathering runs one `sh` script per controller over SSH: for each
//! (VIP, prefix) pair `ip -j route get <address> from <VIP> iif lo`, then the policy rules and the
//! `rp_filter` settings. Judging is a pure function of the plan and what was read.
//!
//! `iif lo` makes the kernel route the lookup as a packet arriving on the host that is not local
//! to it, so it answers for a VIP the host does not hold (MetalLB advertises its VIPs without
//! putting them on an interface) and it honours `ip rule from <VIP>`. Without it the lookup fails
//! with "Network unreachable" for such a VIP.
//!
//! The expected path is derived from the site definition: with a control-plane DPU the reply must
//! go via the DPU end of the controller's control-plane /31, without one via the admin segment's
//! gateway.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::net::IpAddr;

use eyre::eyre;
use ipnet::IpNet;
use serde::Deserialize;

use super::vantage::expected_next_hop;
use crate::derived_values;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::setup_cmd::{Resolved, SetupCommand};
use crate::sitedef::SiteDef;

/// The VIPs the boot path depends on, by the names the site definition gives them.
const BOOT_PATH_VIPS: [&str; 5] = ["api", "dhcp", "dns", "ntp", "pxe"];

/// The most findings the observed text names before it counts the rest.
const NAMED: usize = 4;

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    check(
        ctx.sd,
        control_plane_dpu,
        dpu_cluster_vip(ctx),
        &probe::shared(),
    )
}

/// The name of the admin segment among the prefixes the VIPs must answer.
const ADMIN: &str = "admin";

/// The name the DPU cluster VIP goes by in the findings.
const DPU_CLUSTER_VIP: &str = "DPU cluster VIP";

/// The DPU cluster VIP (the Kamaji endpoint the DPUs join), when DPF is installed and the setup
/// names it as an address. It is not in `serviceVips`: setup.sh takes it from
/// `NICO_DPF_DPU_CLUSTER_VIP`. A value that is missing or not an address is the config
/// checklist's finding, so there is nothing to look up here.
fn dpu_cluster_vip(ctx: &Ctx) -> Option<IpAddr> {
    if !ctx.decided("dpf", "Install") {
        return None;
    }
    let cmd = SetupCommand::parse(&ctx.sd.setup);
    match cmd.variable("NICO_DPF_DPU_CLUSTER_VIP", &ctx.sd.setup) {
        Resolved::Plain(v) => v.trim().parse().ok(),
        _ => None,
    }
}

/// One reply the check looks up: from a VIP, to an address in a prefix it must answer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pair {
    vip_name: String,
    vip: IpAddr,
    dest_name: String,
    probe: IpAddr,
}

fn boot_path_vips(sd: &SiteDef) -> Vec<(String, IpAddr)> {
    sd.network
        .service_vips
        .all()
        .into_iter()
        .filter(|(name, _)| BOOT_PATH_VIPS.iter().any(|p| name.starts_with(p)))
        .collect()
}

/// The prefixes the VIPs must answer, each with its gateway when it has one.
fn destinations(sd: &SiteDef) -> Vec<(String, IpNet, Option<IpAddr>)> {
    let n = &sd.network;
    let mut out = vec![(
        ADMIN.to_string(),
        n.segments.admin.prefix,
        Some(n.segments.admin.gateway),
    )];
    out.extend(
        n.segments
            .host_inband
            .iter()
            .map(|s| (format!("hostInband {}", s.name), s.prefix, Some(s.gateway))),
    );
    // A BMC or DPU OOB address asks nico-dhcp, nico-dns and nico-ntp through the segment's relay,
    // and the replies go back to that segment's gateway.
    out.extend(n.segments.managed_host_bmc.iter().map(|s| {
        (
            format!("managedHostBmc {}", s.switch_name),
            s.prefix,
            Some(s.gateway),
        )
    }));
    out.extend(
        n.forge_overlay_prefixes
            .iter()
            .map(|p| (format!("overlay {p}"), *p, None)),
    );
    out
}

/// The DPUs reach the DPU cluster VIP across the admin segment, so its replies are checked
/// toward that prefix only.
fn dpu_cluster_pairs(sd: &SiteDef, vip: IpAddr) -> Vec<Pair> {
    let admin = &sd.network.segments.admin;
    let dest = (ADMIN.to_string(), admin.prefix, Some(admin.gateway));
    pairs(&[(DPU_CLUSTER_VIP.to_string(), vip)], &[dest])
}

/// An address of the prefix other than its gateway, to ask the kernel about.
pub(super) fn probe_address(prefix: &IpNet, gateway: Option<IpAddr>) -> Option<IpAddr> {
    prefix.hosts().find(|a| Some(*a) != gateway)
}

/// Every IPv4 VIP with every IPv4 prefix. The next hop of the plan is one IPv4 address, the DPU end
/// of the control-plane /31, and the control plane has no IPv6: an IPv6 reply cannot be judged
/// against it, so those pairs are counted by [`unchecked_ipv6`] and named, not looked up.
fn pairs(vips: &[(String, IpAddr)], dests: &[(String, IpNet, Option<IpAddr>)]) -> Vec<Pair> {
    let mut out = Vec::new();
    for (vip_name, vip) in vips {
        for (dest_name, prefix, gateway) in dests {
            if !(vip.is_ipv4() && prefix.addr().is_ipv4()) {
                continue;
            }
            if let Some(probe) = probe_address(prefix, *gateway) {
                out.push(Pair {
                    vip_name: vip_name.clone(),
                    vip: *vip,
                    dest_name: dest_name.clone(),
                    probe,
                });
            }
        }
    }
    out
}

/// The IPv6 replies the check does not look up: every IPv6 VIP with every IPv6 prefix.
fn unchecked_ipv6(vips: &[(String, IpAddr)], dests: &[(String, IpNet, Option<IpAddr>)]) -> usize {
    vips.iter()
        .filter(|(_, vip)| vip.is_ipv6())
        .map(|_| {
            dests
                .iter()
                .filter(|(_, prefix, gateway)| {
                    prefix.addr().is_ipv6() && probe_address(prefix, *gateway).is_some()
                })
                .count()
        })
        .sum()
}

/// The script one controller runs. It holds only addresses from the site definition. Each section
/// starts with a `@@` line; errors go into the section, where they are read as the answer.
fn script(pairs: &[Pair]) -> String {
    let mut s = String::new();
    for (i, p) in pairs.iter().enumerate() {
        writeln!(
            s,
            "echo '@@get {i}'; ip -j route get {} from {} iif lo 2>&1",
            p.probe, p.vip
        )
        .ok();
    }
    s.push_str("echo '@@rules'; ip -j rule show 2>&1\n");
    s.push_str(
        "echo '@@rpfilter'; for f in /proc/sys/net/ipv4/conf/*/rp_filter; do echo \"$f $(cat \"$f\" 2>&1)\"; done\n",
    );
    s
}

/// One route as `ip -j route get` prints it; the fields the check uses.
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Route {
    dev: String,
    #[serde(default)]
    gateway: Option<IpAddr>,
    #[serde(default)]
    table: Option<serde_json::Value>,
}

/// One policy rule as `ip -j rule show` prints it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Rule {
    #[serde(default)]
    priority: Option<u32>,
    #[serde(default)]
    src: Option<String>,
    #[serde(default)]
    srclen: Option<u8>,
    #[serde(default)]
    table: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq)]
enum Got {
    Route(Route),
    /// What the command printed instead of a route, for the message.
    Failed(String),
}

/// What one controller answered.
#[derive(Debug, Default, PartialEq)]
struct Facts {
    gets: BTreeMap<usize, Got>,
    rules: Vec<Rule>,
    /// `rp_filter` by interface name; `all` is the setting for every interface.
    rp_filter: BTreeMap<String, u8>,
}

fn parse(text: &str) -> Facts {
    let mut sections: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if let Some(head) = line.strip_prefix("@@") {
            sections.push((head.trim().to_string(), String::new()));
        } else if let Some((_, body)) = sections.last_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    let mut facts = Facts::default();
    for (head, body) in sections {
        if let Some(i) = head
            .strip_prefix("get ")
            .and_then(|n| n.parse::<usize>().ok())
        {
            let got = match serde_json::from_str::<Vec<Route>>(body.trim()) {
                Ok(mut routes) if !routes.is_empty() => Got::Route(routes.remove(0)),
                _ => Got::Failed(body.trim().to_string()),
            };
            facts.gets.insert(i, got);
        } else if head == "rules" {
            facts.rules = serde_json::from_str(body.trim()).unwrap_or_default();
        } else if head == "rpfilter" {
            for line in body.lines() {
                let mut words = line.split_whitespace();
                let (Some(path), Some(value)) = (words.next(), words.next()) else {
                    continue;
                };
                let mut parts = path.rsplit('/');
                let (Some("rp_filter"), Some(dev)) = (parts.next(), parts.next()) else {
                    continue;
                };
                if let Ok(value) = value.parse() {
                    facts.rp_filter.insert(dev.to_string(), value);
                }
            }
        }
    }
    facts
}

fn value_text(v: &serde_json::Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_string)
}

/// A rule that sends the VIP's own traffic to a table other than the main one.
fn diverting_rule(rules: &[Rule], vip: IpAddr) -> Option<String> {
    rules.iter().find_map(|r| {
        let src = r.src.as_deref().filter(|s| *s != "all")?;
        let table = r.table.as_ref().map(value_text)?;
        if matches!(table.as_str(), "main" | "local" | "default") {
            return None;
        }
        let net: IpNet = match r.srclen {
            Some(len) => format!("{src}/{len}").parse().ok()?,
            None => src.parse::<IpAddr>().ok().map(IpNet::from)?,
        };
        net.contains(&vip).then(|| {
            let priority = r
                .priority
                .map_or(String::new(), |p| format!(", priority {p}"));
            format!("rule from {net} lookup {table}{priority}")
        })
    })
}

#[derive(Debug, PartialEq)]
enum Finding {
    /// The reply leaves by another route than the plan states.
    Misrouted {
        pair: usize,
        dev: String,
        via: Option<IpAddr>,
        table: Option<String>,
        rule: Option<String>,
    },
    /// The kernel had no route for the reply, or the command printed an error.
    NoRoute { pair: usize, why: String },
    /// The lookup is missing from the output.
    Unanswered { pair: usize },
    /// Strict reverse-path filtering on an interface a reply leaves by.
    Strict { dev: String },
}

impl Finding {
    fn blocks(&self) -> bool {
        !matches!(self, Finding::Strict { .. })
    }
}

/// Judges what a controller answered. With no DPU the controller has an address on the admin
/// segment (`on_admin`), so a reply to an address of that prefix leaves directly, with no
/// gateway; every other destination, and every destination with a DPU, goes via the next hop.
fn judge(pairs: &[Pair], next_hop: IpAddr, on_admin: bool, facts: &Facts) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut devs = BTreeSet::new();
    for (i, p) in pairs.iter().enumerate() {
        match facts.gets.get(&i) {
            None => findings.push(Finding::Unanswered { pair: i }),
            Some(Got::Failed(why)) => findings.push(Finding::NoRoute {
                pair: i,
                why: why.lines().next().unwrap_or("no answer").to_string(),
            }),
            Some(Got::Route(r))
                if r.gateway == Some(next_hop)
                    || (on_admin && r.gateway.is_none() && p.dest_name == ADMIN) =>
            {
                devs.insert(r.dev.clone());
            }
            Some(Got::Route(r)) => findings.push(Finding::Misrouted {
                pair: i,
                dev: r.dev.clone(),
                via: r.gateway,
                table: r.table.as_ref().map(value_text),
                rule: diverting_rule(&facts.rules, p.vip),
            }),
        }
    }
    // The kernel applies the larger of the setting for all interfaces and the interface's own.
    let all = facts.rp_filter.get("all").copied().unwrap_or(0);
    for dev in devs {
        let own = facts.rp_filter.get(&dev).copied().unwrap_or(0);
        if all.max(own) == 1 {
            findings.push(Finding::Strict { dev });
        }
    }
    findings
}

/// What one controller gave, with what the plan expects of it.
struct HostReport {
    host: String,
    next_hop: IpAddr,
    via: &'static str,
    result: Result<Vec<Finding>, String>,
}

fn describe(host: &str, pairs: &[Pair], next_hop: IpAddr, via: &str, f: &Finding) -> String {
    let what = |i: usize| {
        let p = &pairs[i];
        format!(
            "the reply from {} {} to {} ({})",
            p.vip_name, p.vip, p.dest_name, p.probe
        )
    };
    match f {
        Finding::Misrouted {
            pair,
            dev,
            via: found,
            table,
            rule,
        } => {
            let path = match found {
                Some(g) => format!("leaves via {g} on {dev}"),
                None => format!("leaves directly on {dev}"),
            };
            let table = table
                .as_deref()
                .filter(|t| *t != "main")
                .map_or(String::new(), |t| format!(" (table {t})"));
            let rule = rule.as_deref().map_or(String::new(), |r| format!(" [{r}]"));
            format!(
                "{host}: {} {path}{table}, not via {next_hop} ({via}){rule}",
                what(*pair)
            )
        }
        Finding::NoRoute { pair, why } => format!("{host}: {} has no route: {why}", what(*pair)),
        Finding::Unanswered { pair } => {
            format!("{host}: the lookup for {} gave no answer", what(*pair))
        }
        Finding::Strict { dev } => format!("{host}: rp_filter is strict (1) on {dev}"),
    }
}

/// `; IPv6 reply paths not checked (n): ...` for a result, or nothing when there are none. Every
/// result that leaves a run unfinished carries it, so the coverage is said whatever the verdict.
fn ipv6_note(ipv6: usize) -> String {
    if ipv6 == 0 {
        String::new()
    } else {
        format!("; IPv6 reply paths not checked ({ipv6}): the control plane has no IPv6")
    }
}

fn summarize(
    pairs: &[Pair],
    vips: usize,
    prefixes: usize,
    ipv6: usize,
    hosts: &[HostReport],
) -> eyre::Result<Outcome> {
    // Said whatever the verdict: the replies the check did not look up.
    let note = ipv6_note(ipv6);
    let mut fails = Vec::new();
    let mut warns = Vec::new();
    let mut unreached = Vec::new();
    for h in hosts {
        match &h.result {
            Err(why) => unreached.push(format!("{}: {why}", h.host)),
            Ok(findings) => {
                // Replies that go wrong the same way are one line: a wrong default route
                // misroutes every one of them.
                type Way = (String, Option<IpAddr>, Option<String>, Option<String>);
                let mut same: BTreeMap<Way, Vec<usize>> = BTreeMap::new();
                for f in findings {
                    match f {
                        Finding::Misrouted {
                            pair,
                            dev,
                            via,
                            table,
                            rule,
                        } => same
                            .entry((dev.clone(), *via, table.clone(), rule.clone()))
                            .or_default()
                            .push(*pair),
                        f if f.blocks() => {
                            fails.push(describe(&h.host, pairs, h.next_hop, h.via, f));
                        }
                        f => warns.push(describe(&h.host, pairs, h.next_hop, h.via, f)),
                    }
                }
                for ((dev, via, table, rule), at) in same {
                    let first = Finding::Misrouted {
                        pair: at[0],
                        dev,
                        via,
                        table,
                        rule,
                    };
                    let mut line = describe(&h.host, pairs, h.next_hop, h.via, &first);
                    if at.len() > 1 {
                        write!(line, "; and {} more replies the same way", at.len() - 1).ok();
                    }
                    fails.push(line);
                }
            }
        }
    }
    let named = |lines: &[String]| {
        let mut shown = lines
            .iter()
            .take(NAMED)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        if lines.len() > NAMED {
            write!(shown, "; and {} more", lines.len() - NAMED).ok();
        }
        shown
    };
    if !fails.is_empty() {
        let mut observed = named(&fails);
        if !unreached.is_empty() {
            write!(observed, "; not reached: {}", unreached.join("; ")).ok();
        }
        observed.push_str(&note);
        return Ok(Outcome::Fail {
            observed,
            fix: "the host's default route, or its static route toward the prefix (netplan), or \
                  the `ip rule` named above that diverts the reply"
                .to_string(),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!(
            "could not read the routes of {}{note}",
            unreached.join("; ")
        ));
    }
    if !warns.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{}{note}", named(&warns)),
            fix: "set `net.ipv4.conf.<interface>.rp_filter` (and `all`) to 2 (loose) or 0 on the \
                  interface the replies leave by, so a reply from a VIP the host does not hold \
                  is not dropped"
                .to_string(),
        });
    }
    let via = hosts.first().map_or("", |h| h.via);
    Ok(Outcome::Pass(format!(
        "{} site controllers, {vips} VIPs, {prefixes} prefixes ({} replies): every one leaves via {via}{note}",
        hosts.len(),
        pairs.len()
    )))
}

fn check(
    sd: &SiteDef,
    control_plane_dpu: bool,
    dpu_cluster_vip: Option<IpAddr>,
    runner: &Runner,
) -> eyre::Result<Outcome> {
    let mut vips = boot_path_vips(sd);
    let dests = destinations(sd);
    let mut pairs = pairs(&vips, &dests);
    let mut ipv6 = unchecked_ipv6(&vips, &dests);
    if let Some(vip) = dpu_cluster_vip {
        pairs.extend(dpu_cluster_pairs(sd, vip));
        let admin = &sd.network.segments.admin;
        ipv6 += unchecked_ipv6(
            &[(DPU_CLUSTER_VIP.to_string(), vip)],
            &[(ADMIN.to_string(), admin.prefix, Some(admin.gateway))],
        );
        vips.push((DPU_CLUSTER_VIP.to_string(), vip));
    }
    if pairs.is_empty() {
        let note = ipv6_note(ipv6);
        return Ok(Outcome::Skip(format!(
            "no IPv4 boot-path VIP shares an address family with a prefix it must answer{note}"
        )));
    }
    if sd.hosts.site_controllers.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no site controller is stated, so no reply was looked up{}",
            ipv6_note(ipv6)
        )));
    }
    let derived = derived_values::derive(sd, control_plane_dpu);
    let script = script(&pairs);
    let mut hosts = Vec::new();
    for sc in &sd.hosts.site_controllers {
        let (next_hop, via) = expected_next_hop(sd, &derived, &sc.host_name, control_plane_dpu)?;
        let result = match runner.run(
            &Target::Ssh(sc.host_name.clone()),
            &["sh", "-c", &script],
            None,
        ) {
            Err(e) => Err(e.to_string()),
            Ok(out) => {
                let facts = parse(&out.stdout_text());
                if facts.gets.is_empty() {
                    Err(format!(
                        "the route lookups gave no answer ({})",
                        out.stderr_text().lines().next().unwrap_or("no output")
                    ))
                } else {
                    Ok(judge(&pairs, next_hop, !control_plane_dpu, &facts))
                }
            }
        };
        hosts.push(HostReport {
            host: sc.host_name.clone(),
            next_hop,
            via,
            result,
        });
    }
    summarize(&pairs, vips.len(), dests.len(), ipv6, &hosts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{Example, observed};

    /// What `ip -j route get` prints for a reply that leaves `dev`, via `gateway`.
    fn route(dev: &str, gateway: &str) -> String {
        format!(
            r#"[{{"dst":"10.0.0.1","gateway":"{gateway}","dev":"{dev}","flags":[],"uid":0,"cache":[]}}]"#
        )
    }

    fn pair(vip: &str, probe: &str) -> Pair {
        Pair {
            vip_name: "pxe".to_string(),
            vip: vip.parse().unwrap(),
            dest_name: "admin".to_string(),
            probe: probe.parse().unwrap(),
        }
    }

    const DPU_END: &str = "10.10.248.88";

    /// The text one controller prints for `pairs`: a route (or error) per pair, then rules and
    /// `rp_filter` settings.
    fn answer(gets: &[&str], rules: &str, rp: &[(&str, u8)]) -> String {
        let mut s = String::new();
        for (i, g) in gets.iter().enumerate() {
            writeln!(s, "@@get {i}\n{g}").ok();
        }
        writeln!(s, "@@rules\n{rules}\n@@rpfilter").ok();
        for (dev, v) in rp {
            writeln!(s, "/proc/sys/net/ipv4/conf/{dev}/rp_filter {v}").ok();
        }
        s
    }

    struct Case {
        name: &'static str,
        gets: Vec<String>,
        rules: &'static str,
        rp: Vec<(&'static str, u8)>,
        /// The findings as text, in order.
        expect: Vec<&'static str>,
    }

    /// The judge over what a controller answered: the paths the plan allows and each way a reply
    /// can leave another, with what the observed text names.
    #[test]
    fn the_judge_reads_each_way_a_reply_can_leave() {
        let pairs = [
            pair("10.10.126.201", "10.10.60.2"),
            pair("10.10.126.201", "10.20.0.2"),
        ];
        let good = route("ens1f0np0", DPU_END);
        let cases = vec![
            Case {
                name: "every reply via the DPU end passes",
                gets: vec![good.clone(), good.clone()],
                rules: "[]",
                rp: vec![("all", 0), ("ens1f0np0", 0)],
                expect: vec![],
            },
            Case {
                name: "a second interface with a more specific route fails naming it",
                gets: vec![good.clone(), route("ens2f0", "10.30.0.1")],
                rules: "[]",
                rp: vec![("all", 0)],
                expect: vec![
                    "the reply from pxe 10.10.126.201 to admin (10.20.0.2) leaves via 10.30.0.1 on ens2f0, not via 10.10.248.88 (the DPU end of its control-plane /31)",
                ],
            },
            Case {
                name: "a diverting rule is named",
                gets: vec![
                    good.clone(),
                    r#"[{"dst":"10.20.0.2","gateway":"10.30.0.1","dev":"ens2f0","table":"100","flags":[],"uid":0,"cache":[]}]"#.to_string(),
                ],
                rules: r#"[{"priority":0,"src":"all","table":"local"},{"priority":100,"src":"10.10.126.201","srclen":32,"table":"100"},{"priority":32766,"src":"all","table":"main"}]"#,
                rp: vec![("all", 0)],
                expect: vec![
                    "leaves via 10.30.0.1 on ens2f0 (table 100), not via 10.10.248.88 (the DPU end of its control-plane /31) [rule from 10.10.126.201/32 lookup 100, priority 100]",
                ],
            },
            Case {
                name: "a route directly on an interface is not via the DPU",
                gets: vec![good.clone(), r#"[{"dst":"10.20.0.2","dev":"ens2f0","flags":[],"uid":0,"cache":[]}]"#.to_string()],
                rules: "[]",
                rp: vec![("all", 0)],
                expect: vec!["leaves directly on ens2f0, not via 10.10.248.88"],
            },
            Case {
                name: "a prefix with no route fails",
                gets: vec![good.clone(), "RTNETLINK answers: Network is unreachable".to_string()],
                rules: "[]",
                rp: vec![("all", 0)],
                expect: vec!["to admin (10.20.0.2) has no route: RTNETLINK answers: Network is unreachable"],
            },
            Case {
                name: "strict rp_filter on the reply interface warns",
                gets: vec![good.clone(), good.clone()],
                rules: "[]",
                rp: vec![("all", 0), ("ens1f0np0", 1)],
                expect: vec!["rp_filter is strict (1) on ens1f0np0"],
            },
            Case {
                name: "the larger of all and the interface counts: all strict",
                gets: vec![good.clone(), good.clone()],
                rules: "[]",
                rp: vec![("all", 1), ("ens1f0np0", 0)],
                expect: vec!["rp_filter is strict (1) on ens1f0np0"],
            },
            Case {
                name: "loose filtering in all overrides a strict interface",
                gets: vec![good.clone(), good.clone()],
                rules: "[]",
                rp: vec![("all", 2), ("ens1f0np0", 1)],
                expect: vec![],
            },
            Case {
                name: "a missing lookup is a finding, not a pass",
                gets: vec![good],
                rules: "[]",
                rp: vec![("all", 0)],
                expect: vec!["the lookup for the reply from pxe 10.10.126.201 to admin (10.20.0.2) gave no answer"],
            },
        ];
        let hop: IpAddr = DPU_END.parse().unwrap();
        for case in cases {
            let gets: Vec<&str> = case.gets.iter().map(String::as_str).collect();
            let facts = parse(&answer(&gets, case.rules, &case.rp));
            let lines: Vec<String> = judge(&pairs, hop, false, &facts)
                .iter()
                .map(|f| {
                    describe(
                        "sc1",
                        &pairs,
                        hop,
                        "the DPU end of its control-plane /31",
                        f,
                    )
                })
                .collect();
            assert_eq!(lines.len(), case.expect.len(), "{}: {lines:?}", case.name);
            for (line, want) in lines.iter().zip(&case.expect) {
                assert!(
                    line.contains(want),
                    "{}: `{line}` lacks `{want}`",
                    case.name
                );
            }
        }
    }

    /// With no DPU the controller is on the admin segment, so a reply to an address of the admin
    /// prefix leaves directly and is right; toward any other prefix it must still go via the
    /// gateway, and with a DPU a direct reply is wrong everywhere.
    #[test]
    fn with_no_dpu_an_admin_reply_leaves_directly() {
        let gateway = "10.10.60.1";
        let direct = r#"[{"dst":"10.10.60.2","dev":"ens1","flags":[],"uid":0,"cache":[]}]"#;
        let via = route("ens1", gateway);
        let admin = pair("10.10.126.201", "10.10.60.2");
        let inband = Pair {
            dest_name: "hostInband rack1".to_string(),
            ..pair("10.10.126.201", "10.10.72.2")
        };
        let hop: IpAddr = gateway.parse().unwrap();
        let findings = |on_admin: bool, pairs: &[Pair], gets: &[&str]| {
            judge(
                pairs,
                hop,
                on_admin,
                &parse(&answer(gets, "[]", &[("all", 0)])),
            )
        };
        // Direct to the admin prefix, via the gateway to the other: right with no DPU.
        let pairs = [admin, inband];
        assert_eq!(findings(true, &pairs, &[direct, &via]), vec![]);
        // Direct to a prefix the controller is not on, or with a DPU: wrong.
        let wrong = findings(true, &pairs, &[direct, direct]);
        assert!(
            matches!(
                wrong.as_slice(),
                [Finding::Misrouted {
                    pair: 1,
                    via: None,
                    ..
                }]
            ),
            "{wrong:?}"
        );
        let wrong = findings(false, &pairs[..1], &[direct]);
        assert!(
            matches!(
                wrong.as_slice(),
                [Finding::Misrouted {
                    pair: 0,
                    via: None,
                    ..
                }]
            ),
            "{wrong:?}"
        );
    }

    /// What a real Linux host printed (iproute2 6.9, captured in a container with a policy rule
    /// sending one VIP to another table): a lookup via the stated next hop, one the rule diverts
    /// (the JSON has no `srclen` for a host rule and a `table` only off the main table), and one
    /// the kernel refuses.
    #[test]
    fn real_iproute2_output_is_read() {
        let facts = parse(include_str!("fixtures/iproute2-6.9-alpine.txt"));
        let pairs = [
            pair("10.99.99.99", "10.20.0.5"),
            pair("10.99.99.98", "10.20.0.5"),
            pair("10.99.99.99", "10.20.0.5"),
        ];
        let hop: IpAddr = "172.17.0.1".parse().unwrap();
        let lines: Vec<String> = judge(&pairs, hop, false, &facts)
            .iter()
            .map(|f| describe("sc1", &pairs, hop, "the admin segment's gateway", f))
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("leaves via 10.244.0.2 on v0 (table 100)")
                && lines[0].contains("[rule from 10.99.99.98/32 lookup 100, priority 100]"),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].contains("has no route: Cannot find device"),
            "{}",
            lines[1]
        );
        // The kernel's setting here is loose (2) everywhere: nothing to warn about.
        assert_eq!(facts.rp_filter.get("all"), Some(&2));
    }

    /// Only IPv4 VIPs are paired with IPv4 prefixes, and the address probed is never the gateway;
    /// the IPv6 pairs are counted, not looked up.
    #[test]
    fn pairs_follow_the_address_family_and_skip_the_gateway() {
        let vips = vec![
            ("pxe".to_string(), "10.10.126.201".parse().unwrap()),
            ("dhcpV6".to_string(), "fd00::5".parse().unwrap()),
        ];
        let dests = vec![
            (
                "admin".to_string(),
                "10.10.60.0/24".parse().unwrap(),
                Some("10.10.60.1".parse().unwrap()),
            ),
            (
                "overlay 10.20.0.0/16".to_string(),
                "10.20.0.0/16".parse().unwrap(),
                None,
            ),
            (
                "hostInband v6".to_string(),
                "fd00:1::/64".parse().unwrap(),
                Some("fd00:1::1".parse().unwrap()),
            ),
        ];
        // The IPv6 VIP with the IPv6 prefix is the one reply not looked up.
        assert_eq!(unchecked_ipv6(&vips, &dests), 1);
        let got = pairs(&vips, &dests);
        let shown: Vec<String> = got
            .iter()
            .map(|p| format!("{}->{}", p.vip_name, p.probe))
            .collect();
        assert_eq!(shown, ["pxe->10.10.60.2", "pxe->10.20.0.1"]);
        // A /31 has no host other than the gateway but one.
        assert_eq!(
            probe_address(
                &"10.10.72.0/31".parse().unwrap(),
                Some("10.10.72.1".parse().unwrap())
            ),
            Some("10.10.72.0".parse().unwrap())
        );
    }

    /// The script holds one lookup per pair, in the form that works for a VIP the host does not
    /// hold, and nothing but addresses; no lookup is for IPv6.
    #[test]
    fn the_script_asks_for_each_pair_as_a_forwarded_packet() {
        let s = script(&[
            pair("10.10.126.201", "10.10.60.2"),
            pair("10.10.126.202", "10.10.72.2"),
        ]);
        assert!(
            s.contains("echo '@@get 0'; ip -j route get 10.10.60.2 from 10.10.126.201 iif lo 2>&1"),
            "{s}"
        );
        assert!(
            s.contains("echo '@@get 1'; ip -j route get 10.10.72.2 from 10.10.126.202 iif lo 2>&1"),
            "{s}"
        );
        assert!(s.contains("@@rules") && s.contains("@@rpfilter"), "{s}");
    }

    /// Fake `ssh` that is a controller: it prints `output` and reports success, for any command.
    fn controller(dir: &std::path::Path, output: &str) -> Runner {
        let path = dir.join("ssh");
        let body =
            format!("cat <<'NICO_EOF'\n{output}\nNICO_EOF\nprintf '\\n@nico-pre-exit=0@\\n' >&2");
        probe::write_script(&path, &body);
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example site: what each controller prints is read and judged, and
    /// the example's three controllers each have their own DPU end.
    #[test]
    fn the_check_reads_every_controller_and_names_the_one_that_diverts() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let sd = ctx.sd;
            let pairs = pairs(&boot_path_vips(sd), &destinations(sd));
            let derived = derived_values::derive(sd, true);
            let dpu_end = derived.site_controllers[0].dpu_address.unwrap().to_string();
            let good = route("ens1f0np0", &dpu_end);
            let gets: Vec<&str> = pairs.iter().map(|_| good.as_str()).collect();
            let dir = tempfile::tempdir().unwrap();

            // Every controller prints the first one's answer: the other two have other DPU ends,
            // so they are named; the first passes.
            let runner = controller(dir.path(), &answer(&gets, "[]", &[("all", 0)]));
            let outcome = check(sd, true, None, &runner).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}");
            };
            assert!(
                observed.contains("sc2") && observed.contains("sc3"),
                "{observed}"
            );
            assert!(!observed.contains("sc1:"), "{observed}");
            // Replies that go wrong the same way are one line per controller, not one each.
            assert!(observed.contains("more replies the same way"), "{observed}");
            assert_eq!(observed.matches("sc2:").count(), 1, "{observed}");

            // The same through the process-wide runner, as the checklist runs it.
            let outcome = probe::with_test_runner(runner, || super::run(ctx).unwrap());
            assert!(observed_text(&outcome).contains("sc2"), "{outcome:?}");
        });
    }

    /// A BMC or DPU OOB address reaches nico-dhcp, nico-dns and nico-ntp through its segment's relay,
    /// so every `managedHostBmc` segment is a destination: a reply toward it is looked up from each
    /// VIP, at an address that is not the gateway, and one that leaves another way is named.
    #[test]
    fn a_reply_toward_a_managed_host_bmc_segment_is_looked_up_and_can_divert() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let sd = ctx.sd;
            let dests = destinations(sd);
            let names: Vec<&str> = dests.iter().map(|d| d.0.as_str()).collect();
            assert!(
                names.contains(&"managedHostBmc dc1-m01-ipmitor-01")
                    && names.contains(&"managedHostBmc dc1-m02-ipmitor-01"),
                "{names:?}"
            );
            let all = pairs(&boot_path_vips(sd), &dests);
            let probes: BTreeSet<String> = all
                .iter()
                .filter(|p| p.dest_name.starts_with("managedHostBmc"))
                .map(|p| p.probe.to_string())
                .collect();
            // The first address that is not the gateway (.1 and .129 are the gateways).
            assert_eq!(
                probes,
                BTreeSet::from(["10.10.250.2".to_string(), "10.10.250.130".to_string()])
            );

            let derived = derived_values::derive(sd, true);
            let dpu_end = derived.site_controllers[0].dpu_address.unwrap().to_string();
            let good = route("ens1f0np0", &dpu_end);
            let wrong = route("eno1", "10.10.60.1");
            let gets: Vec<&str> = all
                .iter()
                .map(|p| {
                    if p.dest_name == "managedHostBmc dc1-m01-ipmitor-01" {
                        wrong.as_str()
                    } else {
                        good.as_str()
                    }
                })
                .collect();
            let dir = tempfile::tempdir().unwrap();
            let runner = controller(dir.path(), &answer(&gets, "[]", &[("all", 0)]));
            let outcome = check(sd, true, None, &runner).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}");
            };
            assert!(
                observed.contains("sc1") && observed.contains("managedHostBmc dc1-m01-ipmitor-01"),
                "{observed}"
            );
            assert!(
                !observed.contains("managedHostBmc dc1-m02-ipmitor-01"),
                "{observed}"
            );
        });
    }

    /// With DPF the DPU cluster VIP (from `NICO_DPF_DPU_CLUSTER_VIP`, not in `serviceVips`) is
    /// looked up toward the admin prefix only, and is named when its reply is diverted; without
    /// DPF, or when the setup does not give an address, there is no such lookup.
    #[test]
    fn the_dpu_cluster_vip_is_looked_up_with_dpf() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let vip: IpAddr = "10.10.126.204".parse().unwrap();
            assert_eq!(dpu_cluster_vip(ctx), Some(vip));
            let pairs = dpu_cluster_pairs(ctx.sd, vip);
            assert_eq!(pairs.len(), 1);
            assert_eq!(
                (pairs[0].vip_name.as_str(), pairs[0].dest_name.as_str()),
                ("DPU cluster VIP", "admin")
            );

            let boot = super::pairs(&boot_path_vips(ctx.sd), &destinations(ctx.sd));
            let derived = derived_values::derive(ctx.sd, true);
            let dpu_end = derived.site_controllers[0].dpu_address.unwrap().to_string();
            let good = route("ens1f0np0", &dpu_end);
            // The boot-path replies are right; the one for the DPU cluster VIP leaves by the
            // wrong interface (a rule sends it to another table).
            let mut gets: Vec<String> = boot.iter().map(|_| good.clone()).collect();
            gets.push(route("eno1", "10.10.60.1"));
            let gets: Vec<&str> = gets.iter().map(String::as_str).collect();
            let dir = tempfile::tempdir().unwrap();
            let runner = controller(dir.path(), &answer(&gets, "[]", &[("all", 0)]));
            let outcome = check(ctx.sd, true, Some(vip), &runner).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}");
            };
            assert!(
                observed.contains("sc1: the reply from DPU cluster VIP 10.10.126.204 to admin")
                    && observed.contains("leaves via 10.10.60.1 on eno1"),
                "{observed}"
            );
            // Without it the same answers pass for sc1: nothing names the VIP.
            let runner = controller(
                dir.path(),
                &answer(&gets[..boot.len()], "[]", &[("all", 0)]),
            );
            let outcome = check(ctx.sd, true, None, &runner).unwrap();
            assert!(
                !observed_text(&outcome).contains("DPU cluster VIP"),
                "{outcome:?}"
            );
        });

        // DPF skipped, or an address the setup does not give: no lookup.
        let example = Example::new();
        example.splice("site-def.yaml", "  # dpf: Install", "  dpf: Skip");
        example.with_ctx(|ctx| assert_eq!(dpu_cluster_vip(ctx), None));
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
            "NICO_DPF_DPU_CLUSTER_VIP: not-an-address",
        );
        example.with_ctx(|ctx| assert_eq!(dpu_cluster_vip(ctx), None));
    }

    fn observed_text(o: &Outcome) -> String {
        observed(o).to_string()
    }

    /// A controller that cannot be reached is an error when nothing else failed, and is named next
    /// to a finding when something did.
    #[test]
    fn an_unreachable_controller_is_not_a_pass() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ssh");
            probe::write_script(
                &path,
                "echo 'ssh: Could not resolve hostname sc1' >&2; exit 255",
            );
            let runner = Runner::default().with_ssh_program(path);
            let err = check(ctx.sd, true, None, &runner).unwrap_err().to_string();
            assert!(
                err.contains("sc1") && err.contains("Could not resolve"),
                "{err}"
            );
        });
    }
    /// With no site controller stated nothing was looked up: a skip, not a pass that names no
    /// next hop.
    #[test]
    fn no_site_controller_is_a_skip_not_a_pass() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let mut sd = crate::sitedef::load(ctx.site_def_path).unwrap();
            sd.hosts.site_controllers.clear();
            let outcome = check(&sd, true, None, &Runner::default()).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(w) if w.contains("no site controller is stated")),
                "{outcome:?}"
            );
        });
    }

    /// The replies the check did not look up are named whatever the verdict: in a pass, a failure
    /// and a skip; with none there is no note.
    #[test]
    fn the_ipv6_replies_not_looked_up_are_named() {
        let report = |result| HostReport {
            host: "sc1".to_string(),
            next_hop: DPU_END.parse().unwrap(),
            via: "the DPU end of its control-plane /31",
            result,
        };
        let p = [pair("10.10.126.201", "10.10.60.2")];
        let note = "IPv6 reply paths not checked (2): the control plane has no IPv6";

        let Outcome::Pass(text) = summarize(&p, 1, 1, 2, &[report(Ok(vec![]))]).unwrap() else {
            panic!("not a pass")
        };
        assert!(text.ends_with(note), "{text}");
        let Outcome::Pass(text) = summarize(&p, 1, 1, 0, &[report(Ok(vec![]))]).unwrap() else {
            panic!("not a pass")
        };
        assert!(!text.contains("IPv6"), "{text}");

        let misrouted = Finding::NoRoute {
            pair: 0,
            why: "unreachable".to_string(),
        };
        let Outcome::Fail { observed, .. } =
            summarize(&p, 1, 1, 2, &[report(Ok(vec![misrouted]))]).unwrap()
        else {
            panic!("not a failure")
        };
        assert!(observed.ends_with(note), "{observed}");

        // A run that could not read the routes says it too, and so does one with no controllers.
        let err = summarize(&p, 1, 1, 2, &[report(Err("no route to host".to_string()))])
            .unwrap_err()
            .to_string();
        assert!(err.ends_with(note), "{err}");
        assert_eq!(ipv6_note(0), "");
    }
}
