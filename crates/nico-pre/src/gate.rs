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

//! The site-definition gate every checklist runs first. It proves the site
//! definition is usable before any stage check reads it: the decisions are
//! known register entries with valid options, the stated ones are present,
//! the implication and conflict rules hold, and the arithmetic invariants
//! of the network and host sections are met. A failing gate stops the
//! checklist with exit code 3 and the offending rows.

use std::collections::{BTreeSet, HashSet};
use std::str::FromStr;

use indexmap::IndexMap;
use ipnet::IpNet;
use mac_address::MacAddress;

use crate::check::Row;
use crate::register::Register;
use crate::sitedef::SiteDef;

/// Runs every gate check and returns one row per invariant, or one row per
/// offending value when an invariant fails.
pub(crate) fn run(sd: &SiteDef, reg: &Register) -> Vec<Row> {
    let mut rows = Vec::new();
    site(sd, &mut rows);
    decisions(sd, reg, &mut rows);
    setup(sd, &mut rows, reg);
    network(sd, &mut rows);
    let effective = effective_decisions(sd, reg);
    service_vips(sd, &effective, &mut rows);
    dpu_loopback_pool(sd, &effective, &mut rows);
    vpc_vrf_loopback(sd, &effective, &mut rows);
    hosts(sd, &mut rows);
    rows
}

/// `site.name` becomes `siteName` in the helm-prereqs values and `NICO_SITE_NAME` in
/// setup.sh, which interpolates it into SQL and refuses anything outside
/// `[A-Za-z0-9][A-Za-z0-9._-]*`; the same rule applies here, before setup.sh does.
fn site(sd: &SiteDef, rows: &mut Vec<Row>) {
    const ROW: &str = "sitedef.site.name";
    const EXPECTED: &str = "a site name setup.sh accepts: letters, digits, `.`, `_`, `-`, starting with a letter or digit";
    let name = &sd.site.name;
    let mut chars = name.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid {
        rows.push(Row::pass(ROW, EXPECTED, format!("`{name}`")));
    } else {
        rows.push(Row::fail(ROW, EXPECTED, format!("`{name}`")).with_fix(
            "rename the site; setup.sh exits on this name when it seeds the REST site record",
        ));
    }

    // `dnsZone` names the zone the site's records go in and `apiHostname` is looked up
    // by every client, so both have to be DNS names: labels of letters, digits and
    // hyphens, 1 to 63 characters, not starting or ending with a hyphen, 253 in all.
    const DNS_ROW: &str = "sitedef.site.dns-names";
    const DNS_EXPECTED: &str = "dnsZone and apiHostname are DNS names: dot-separated labels of letters, digits and hyphens, 1 to 63 characters each, no leading or trailing hyphen";
    let problems: Vec<String> = [
        ("dnsZone", &sd.site.dns_zone),
        ("apiHostname", &sd.site.api_hostname),
    ]
    .into_iter()
    .filter_map(|(key, value)| dns_name_fault(value).map(|why| format!("{key} `{value}`: {why}")))
    .collect();
    if problems.is_empty() {
        rows.push(Row::pass(
            DNS_ROW,
            DNS_EXPECTED,
            format!("`{}`, `{}`", sd.site.dns_zone, sd.site.api_hostname),
        ));
    } else {
        rows.push(
            Row::fail(DNS_ROW, DNS_EXPECTED, problems.join("; "))
                .with_fix("write the name as DNS will carry it"),
        );
    }
}

/// Why `name` is not a DNS name, or `None` when it is one.
fn dns_name_fault(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("empty");
    }
    if name.len() > 253 {
        return Some("longer than 253 characters");
    }
    for label in name.split('.') {
        if label.is_empty() {
            return Some("an empty label (two dots, or a leading or trailing dot)");
        }
        if label.len() > 63 {
            return Some("a label longer than 63 characters");
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Some("a label starting or ending with a hyphen");
        }
        if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Some("a character other than a letter, digit or hyphen");
        }
    }
    None
}

/// `setup.command` is a command line the shell can parse; the gate reads it for the
/// decisions the command makes, so a quote the shell would refuse stops the run here.
fn setup(sd: &SiteDef, rows: &mut Vec<Row>, reg: &Register) {
    const ROW: &str = "sitedef.setup.command";
    const EXPECTED: &str =
        "a command line the shell can parse, agreeing with the pinned and implied decisions";
    let cmd = crate::setup_cmd::SetupCommand::parse(&sd.setup);
    let mut problems: Vec<(String, String)> = Vec::new();
    if let Some(e) = &cmd.parse_error {
        problems.push((
            e.clone(),
            "fix the shell syntax of setup.command".to_string(),
        ));
    }
    if let Some(e) = &cmd.env_error {
        problems.push((
            e.clone(),
            "set the variable in setup.env to true or false".to_string(),
        ));
    }
    if let Some(e) = &cmd.switch_error {
        problems.push((
            e.clone(),
            "use only the switches setup.sh's usage line lists".to_string(),
        ));
    }
    // What the command will do, against what the site definition pins or its rules imply:
    // a disagreement there is the first thing setup.sh would get wrong.
    let without_command = effective_decisions_from(&sd.decisions, reg);
    let from_command = if cmd.runs_setup_sh() {
        command_decisions(&cmd, components(&without_command)).to_vec()
    } else {
        Vec::new()
    };
    for (id, option) in from_command {
        // `--with-observability` decides only whether the local stack is installed; a site
        // on an external stack runs without the switch and is not contradicted by it.
        // `--skip-rms` decides only whether the in-cluster RMS is installed; an external RMS
        // runs with the switch and is not contradicted by it.
        let disagrees = |values: &Vec<String>| match id {
            "observability" => {
                values.iter().any(|v| v == "Full local stack") != cmd.with_observability()
            }
            "rms" => values.iter().any(|v| v == "In-cluster nv-rms") != cmd.installs_rms(),
            _ => values.iter().all(|v| v != option),
        };
        if let Some(values) = without_command.values.get(id)
            && disagrees(values)
        {
            let how = without_command
                .implied_by
                .get(id)
                .map_or("pinned".to_string(), |by| format!("implied by {by}"));
            problems.push((
                format!(
                    "setup.command makes {id} `{option}`, the site definition has `{}` ({how})",
                    values.join(" + ")
                ),
                "change the command or the decision".to_string(),
            ));
        }
    }
    // Words the gate could not read are named on every row, a failing one most of all:
    // what they add to the command is not what the row compared.
    let caveat = if cmd.unexpanded.is_empty() {
        String::new()
    } else {
        format!(
            "; not readable here, not compared: {}",
            cmd.unexpanded.join(" ")
        )
    };
    if problems.is_empty() {
        if cmd.runs_setup_sh() {
            rows.push(Row::pass(
                ROW,
                EXPECTED,
                format!("{} switches{caveat}", cmd.switches.len()),
            ));
        } else if cmd.unknown_invocation {
            // A `bash -c` string from a value this tool cannot read may run setup.sh with
            // anything: a warning, as the config checklist reads it, not a pass for
            // another deployer.
            rows.push(
                Row::new(
                    ROW,
                    crate::check::Status::Warn,
                    EXPECTED,
                    "the command runs a `bash -c` string from a value this tool cannot read, so whether it runs setup.sh, and with what, is not verified",
                )
                .with_fix(
                    "write the command out, or set the variable it refers to as a plain value in setup.env",
                ),
            );
        } else {
            rows.push(Row::pass(
                ROW,
                EXPECTED,
                "the command does not run setup.sh; no decision to compare",
            ));
        }
    }
    for (observed, fix) in problems {
        rows.push(Row::fail(ROW, EXPECTED, format!("{observed}{caveat}")).with_fix(fix));
    }
}

/// The register entries `setup.command` decides, with the option it selects.
/// `components` is the `optional-components` value in effect: `--skip-rms` with RMS among
/// them means an external RMS, without them no RMS at all.
fn command_decisions(
    cmd: &crate::setup_cmd::SetupCommand,
    components: Option<&[String]>,
) -> [(&'static str, &'static str); 3] {
    [
        (
            "dpf",
            if cmd.installs_dpf() {
                "Install"
            } else {
                "Skip"
            },
        ),
        (
            "rms",
            if cmd.installs_rms() {
                "In-cluster nv-rms"
            } else if components.is_some_and(|c| c.iter().any(|o| o == "RMS")) {
                "External RMS"
            } else {
                "Not applicable"
            },
        ),
        (
            "observability",
            if cmd.with_observability() {
                "Full local stack"
            } else {
                "No pipeline"
            },
        ),
    ]
}

/// The `optional-components` value in effect, for [`command_decisions`].
fn components(e: &EffectiveDecisions) -> Option<&[String]> {
    e.values.get("optional-components").map(Vec::as_slice)
}

/// The decisions in effect after the implication rules: stated ones first,
/// then what the rules imply from them. The second map says which decision
/// implied each implied entry.
pub(crate) struct EffectiveDecisions {
    /// Every value is a list: one entry for a single-select, any number for an "Any of".
    pub(crate) values: IndexMap<String, Vec<String>>,
    pub(crate) implied_by: IndexMap<String, String>,
}

/// True when a stated value is usable: every listed option exists, a
/// single-select carries exactly one, and `Not applicable` stands alone.
fn valid_value(d: &crate::register::Decision, vs: &[String]) -> bool {
    (d.multiple || vs.len() == 1)
        && vs.iter().all(|v| d.option(v).is_some())
        && !mixes_not_applicable(vs)
}

/// `Not applicable` says the entry does not arise for the site, so a list that also
/// names an option that applies contradicts itself; the checklists never see it.
fn mixes_not_applicable(vs: &[String]) -> bool {
    vs.len() > 1
        && vs
            .iter()
            .any(|v| v.trim().eq_ignore_ascii_case("Not applicable"))
}

/// Applies the register's implication rules to the stated decisions until
/// nothing changes. Stated entries with an unknown id or option are left
/// out; `decisions` reports those.
pub(crate) fn effective_decisions(sd: &SiteDef, reg: &Register) -> EffectiveDecisions {
    // The entries `setup.command` and its variables decide are read from them when the
    // site definition does not pin them, so the conflict rules see what setup.sh will do
    // (a BF4 fleet with `--skip-dpf`, for one) before any checklist runs.
    let cmd = crate::setup_cmd::SetupCommand::parse(&sd.setup);
    let mut stated = sd.decisions.clone();
    let mut effective = effective_decisions_from(&stated, reg);
    let from_command = if cmd.runs_setup_sh() {
        command_decisions(&cmd, components(&effective)).to_vec()
    } else {
        Vec::new()
    };
    let mut added = Vec::new();
    for (id, option) in from_command {
        if !effective.values.contains_key(id) {
            stated.insert(
                id.to_string(),
                crate::sitedef::DecisionValue::One(option.to_string()),
            );
            added.push(id.to_string());
        }
    }
    if !added.is_empty() {
        effective = effective_decisions_from(&stated, reg);
        for id in added {
            effective.implied_by.insert(id, "setup.command".to_string());
        }
    }
    effective
}

/// [`effective_decisions`] on a bare decisions map, for the template writer.
pub(crate) fn effective_decisions_from(
    stated: &IndexMap<String, crate::sitedef::DecisionValue>,
    reg: &Register,
) -> EffectiveDecisions {
    // Stored under the register's spelling of each option, so a check comparing names
    // sees what `validate` accepted, whatever case or spacing the site definition used.
    let mut values: IndexMap<String, Vec<String>> = stated
        .iter()
        .filter_map(|(id, value)| {
            let d = reg.get(id)?;
            let vs = value.values();
            valid_value(d, &vs).then(|| {
                let canonical = vs
                    .iter()
                    .map(|v| d.option(v).map_or_else(|| v.clone(), |o| o.name.clone()))
                    .collect();
                (id.clone(), canonical)
            })
        })
        .collect();
    let mut implied_by = IndexMap::new();
    loop {
        let mut changed = false;
        for rule in &reg.rules {
            let held = values.get(&rule.when.id).map(Vec::as_slice);
            if !rule.when.holds(held) {
                continue;
            }
            for implied in &rule.set {
                if !values.contains_key(&implied.id) {
                    values.insert(implied.id.clone(), vec![implied.option.clone()]);
                    implied_by.insert(implied.id.clone(), rule.when.id.clone());
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    EffectiveDecisions { values, implied_by }
}

fn decisions(sd: &SiteDef, reg: &Register, rows: &mut Vec<Row>) {
    let before = rows.len();

    for (id, value) in &sd.decisions {
        let vs = value.values();
        match reg.get(id) {
            None => rows.push(
                Row::fail(
                    format!("sitedef.decisions.{id}"),
                    "a register entry",
                    format!("`{id}` is not in the register"),
                )
                .with_fix("remove it, or run `nico-pre decisions` to list the entries"),
            ),
            Some(d) if !d.multiple && vs.len() != 1 => rows.push(
                Row::fail(
                    format!("sitedef.decisions.{id}"),
                    format!("exactly one of: {}", d.option_names()),
                    format!("{} values: {}", vs.len(), quoted(&vs)),
                )
                .with_fix("state one option; only `Any of` entries take a list"),
            ),
            Some(d) => {
                for v in vs.iter().filter(|v| d.option(v).is_none()) {
                    rows.push(
                        Row::fail(
                            format!("sitedef.decisions.{id}"),
                            format!("one of: {}", d.option_names()),
                            format!("`{v}`"),
                        )
                        .with_fix("state the option by its short name"),
                    );
                }
                if mixes_not_applicable(&vs) {
                    rows.push(
                        Row::fail(
                            format!("sitedef.decisions.{id}"),
                            "`Not applicable` alone, or only the options that apply",
                            quoted(&vs),
                        )
                        .with_fix("drop `Not applicable`, or the options beside it"),
                    );
                }
            }
        }
    }

    let effective = effective_decisions(sd, reg);

    // A stated option that contradicts what another stated option implies.
    let mut reported = BTreeSet::new();
    for rule in &reg.rules {
        let held = effective.values.get(&rule.when.id).map(Vec::as_slice);
        if !rule.when.holds(held) {
            continue;
        }
        for implied in &rule.set {
            let Some(current) = effective.values.get(&implied.id) else {
                continue;
            };
            let agrees = current
                .iter()
                .any(|c| c.eq_ignore_ascii_case(&implied.option));
            if agrees || !reported.insert(implied.id.clone()) {
                continue;
            }
            rows.push(
                Row::fail(
                    format!("sitedef.decisions.{}", implied.id),
                    format!(
                        "`{}`, implied by {} = {}",
                        implied.option,
                        rule.when.id,
                        quoted(held.unwrap_or_default())
                    ),
                    quoted(current),
                )
                .with_fix("change one of the two decisions so they agree"),
            );
        }
    }

    // Present-but-invalid entries were reported above; only truly absent ones here.
    for d in reg.stated() {
        if !effective.values.contains_key(&d.id) && !sd.decisions.contains_key(&d.id) {
            rows.push(
                Row::fail(
                    format!("sitedef.decisions.{}", d.id),
                    "stated in the site definition; no collateral records it",
                    "absent",
                )
                .with_fix(format!(
                    "add `{}: <{}>` under `decisions`",
                    d.id,
                    d.option_names()
                )),
            );
        }
    }

    for conflict in &reg.conflicts {
        let held: Vec<_> = conflict
            .between
            .iter()
            .map(|t| (t, effective.values.get(&t.id).map(Vec::as_slice)))
            .collect();
        if held.iter().all(|(t, v)| t.holds(*v)) {
            let observed = held
                .iter()
                .map(|(t, v)| {
                    let shown = quoted(v.unwrap_or_default());
                    if t.lacks {
                        format!(
                            "{} = {} (without `{}`)",
                            t.id,
                            shown,
                            t.options.join("`, `")
                        )
                    } else {
                        format!("{} = {shown}", t.id)
                    }
                })
                .collect::<Vec<_>>()
                .join(" with ");
            rows.push(
                Row::fail(
                    "sitedef.decisions.conflict",
                    "no two held options exclude each other",
                    observed,
                )
                .with_fix(conflict.reason.clone()),
            );
        }
    }

    if rows.len() == before {
        rows.push(Row::pass(
            "sitedef.decisions",
            "known entries, valid options, stated ones present, rules hold",
            format!(
                "{} stated, {} implied, {} in effect",
                sd.decisions.len(),
                effective.implied_by.len(),
                effective.values.len()
            ),
        ));
    }
}

/// `` `a` `` for one value, `` `a`, `b` `` for several, `(none)` for an empty list.
fn quoted(values: &[String]) -> String {
    if values.is_empty() {
        return "(none)".to_string();
    }
    values
        .iter()
        .map(|v| format!("`{v}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every prefix the site definition carries, with the key it came from.
fn prefixes(sd: &SiteDef) -> Vec<(String, IpNet)> {
    let n = &sd.network;
    let mut out = vec![
        (
            "network.forgeControlPlanePrefix".to_string(),
            n.forge_control_plane_prefix,
        ),
        (
            "network.forgeServiceVipPrefix".to_string(),
            n.forge_service_vip_prefix,
        ),
        (
            "network.forgeDpuLoopbackPrefix".to_string(),
            n.forge_dpu_loopback_prefix,
        ),
        (
            "network.kubernetes.podCidr".to_string(),
            n.kubernetes.pod_cidr,
        ),
        (
            "network.kubernetes.serviceCidr".to_string(),
            n.kubernetes.service_cidr,
        ),
    ];
    if let Some(p6) = n.forge_service_vip_prefix_v6 {
        out.push(("network.forgeServiceVipPrefixV6".to_string(), p6));
    }
    for (i, p) in n.forge_overlay_prefixes.iter().enumerate() {
        out.push((format!("network.forgeOverlayPrefixes[{i}]"), *p));
    }
    for (key, seg) in segments(sd) {
        out.push((format!("{key}.prefix"), seg.prefix));
    }
    if let Some(fnn) = &n.fnn {
        out.push((
            "network.fnn.vpcVrfLoopbackPrefix".to_string(),
            fnn.vpc_vrf_loopback_prefix,
        ));
    }
    out
}

/// `denyPrefixes`: aggregates that cover planned prefixes by design, so they are checked
/// for alignment and left out of the overlap matrix.
fn deny_prefixes(sd: &SiteDef) -> Vec<(String, IpNet)> {
    sd.network
        .deny_prefixes
        .iter()
        .flatten()
        .enumerate()
        .map(|(i, p)| (format!("network.denyPrefixes[{i}]"), *p))
        .collect()
}

struct SegmentRef {
    prefix: IpNet,
    gateway: std::net::IpAddr,
}

fn segments(sd: &SiteDef) -> Vec<(String, SegmentRef)> {
    let s = &sd.network.segments;
    let mut out = vec![(
        "network.segments.admin".to_string(),
        SegmentRef {
            prefix: s.admin.prefix,
            gateway: s.admin.gateway,
        },
    )];
    for (suffix, seg) in s.control_plane_oob_labelled() {
        out.push((
            format!("network.segments.controlPlaneOob{suffix}"),
            SegmentRef {
                prefix: seg.prefix,
                gateway: seg.gateway,
            },
        ));
    }
    for seg in &s.managed_host_bmc {
        out.push((
            format!("network.segments.managedHostBmc[{}]", seg.switch_name),
            SegmentRef {
                prefix: seg.prefix,
                gateway: seg.gateway,
            },
        ));
    }
    for seg in &s.host_inband {
        out.push((
            format!("network.segments.hostInband[{}]", seg.name),
            SegmentRef {
                prefix: seg.prefix,
                gateway: seg.gateway,
            },
        ));
    }
    out
}

fn network(sd: &SiteDef, rows: &mut Vec<Row>) {
    let n = &sd.network;
    let prefixes = prefixes(sd);
    let deny = deny_prefixes(sd);

    let misaligned: Vec<_> = prefixes
        .iter()
        .chain(&deny)
        .filter(|(_, p)| p.trunc() != *p)
        .collect();
    if misaligned.is_empty() {
        rows.push(Row::pass(
            "sitedef.network.prefix-aligned",
            "every prefix is aligned to its mask",
            format!("{} prefixes", prefixes.len() + deny.len()),
        ));
    }
    for (key, p) in misaligned {
        rows.push(
            Row::fail(
                "sitedef.network.prefix-aligned",
                "a prefix aligned to its mask",
                format!("{key} = {p}"),
            )
            .with_fix(format!("use {}", p.trunc())),
        );
    }

    let mut overlaps = Vec::new();
    for (i, (ka, a)) in prefixes.iter().enumerate() {
        for (kb, b) in &prefixes[i + 1..] {
            if a.contains(b) || b.contains(a) {
                overlaps.push(format!("{ka} = {a} and {kb} = {b}"));
            }
        }
    }
    if overlaps.is_empty() {
        rows.push(Row::pass(
            "sitedef.network.no-overlap",
            "no two prefixes overlap",
            "disjoint",
        ));
    }
    for observed in overlaps {
        rows.push(
            Row::fail(
                "sitedef.network.no-overlap",
                "no two prefixes overlap",
                observed,
            )
            .with_fix("move one of the two prefixes"),
        );
    }

    // Outside the prefix, or on its network or broadcast address (prefixes wide enough to
    // have them), neither of which a host can use as a gateway.
    let unusable = |seg: &SegmentRef| {
        if !seg.prefix.contains(&seg.gateway) {
            return Some("outside its prefix");
        }
        let has_ends = match seg.prefix {
            IpNet::V4(p) => p.prefix_len() < 31,
            IpNet::V6(p) => p.prefix_len() < 127,
        };
        // IPv4 only: the IPv6 all-zero host address is the subnet-router anycast, a
        // legitimate gateway.
        if has_ends && seg.prefix.addr().is_ipv4() && seg.gateway == seg.prefix.network() {
            return Some("the network address");
        }
        // IPv6 has no broadcast address; its last address is an ordinary one.
        if has_ends && seg.prefix.addr().is_ipv4() && seg.gateway == seg.prefix.broadcast() {
            return Some("the broadcast address");
        }
        None
    };
    let outside: Vec<_> = segments(sd)
        .into_iter()
        .filter_map(|(key, seg)| unusable(&seg).map(|why| (key, seg, why)))
        .collect();
    if outside.is_empty() {
        rows.push(Row::pass(
            "sitedef.network.gateway-inside",
            "every segment gateway lies inside its prefix",
            format!("{} segments", segments(sd).len()),
        ));
    }
    for (key, seg, why) in outside {
        rows.push(
            Row::fail(
                "sitedef.network.gateway-inside",
                format!("a usable gateway inside {}", seg.prefix),
                format!("{key}.gateway = {}, {why}", seg.gateway),
            )
            .with_fix("fix the gateway or the prefix"),
        );
    }

    let mut pools: Vec<(String, u64, u64)> = vec![
        (
            "network.pools.vlan".to_string(),
            n.pools.vlan.start,
            n.pools.vlan.end,
        ),
        (
            "network.pools.vni".to_string(),
            n.pools.vni.start,
            n.pools.vni.end,
        ),
        (
            "network.bgpAsnStart..bgpAsnEnd".to_string(),
            u64::from(n.bgp_asn_start),
            u64::from(n.bgp_asn_end),
        ),
    ];
    if let Some(r) = n.pools.external_vpc_vni {
        pools.push(("network.pools.externalVpcVni".to_string(), r.start, r.end));
    }
    if let Some(fnn) = &n.fnn {
        for (i, r) in fnn.pools_vpc_vni.iter().enumerate() {
            pools.push((format!("network.fnn.poolsVpcVni[{i}]"), r.start, r.end));
        }
    }
    let inverted: Vec<_> = pools.iter().filter(|(_, s, e)| s > e).collect();
    if inverted.is_empty() {
        rows.push(Row::pass(
            "sitedef.network.pool-order",
            "every pool has start at or below end",
            format!("{} pools", pools.len()),
        ));
    }
    for (key, s, e) in inverted {
        rows.push(
            Row::fail(
                "sitedef.network.pool-order",
                "start at or below end",
                format!("{key} = {s}..{e}"),
            )
            .with_fix("swap or correct the bounds"),
        );
    }

    // Identifier spaces: VLAN ids 1..=4094 (0 and 4095 are reserved), VNIs 24 bits.
    const VLAN_MAX: u64 = 4094;
    const VNI_MAX: u64 = (1 << 24) - 1;
    let out_of_space: Vec<String> = pools
        .iter()
        .filter_map(|(key, s, e)| {
            // The pools list also carries the ASN range, which has its own row.
            let (lo, hi, what) = if key == "network.pools.vlan" {
                (1, VLAN_MAX, "VLAN ids 1..4094")
            } else if key.to_ascii_lowercase().contains("vni") {
                (0, VNI_MAX, "VNIs 0..16777215")
            } else {
                return None;
            };
            (*s < lo || *e > hi).then(|| format!("{key} = {s}..{e}, outside {what}"))
        })
        .collect();
    if out_of_space.is_empty() {
        rows.push(Row::pass(
            "sitedef.network.pool-range",
            "every pool within its identifier space",
            format!("{} pools", pools.len()),
        ));
    }
    for observed in out_of_space {
        rows.push(
            Row::fail(
                "sitedef.network.pool-range",
                "VLAN ids 1..4094, VNIs 0..16777215",
                observed,
            )
            .with_fix("correct the bounds"),
        );
    }

    asn_layout(sd, rows);
}

/// The ASN range holds the site controller ASNs and leaves a per-DPU pool that the
/// datacenter ASN does not fall into. Derived by convention (routes = start, node i =
/// start + i) unless `asnLayout` overrides it.
/// The service VIPs: every one inside the service VIP prefix of its family (the IPv4
/// `forgeServiceVipPrefix`, the optional IPv6 `forgeServiceVipPrefixV6`) and distinct, a nico-dns
/// and a nico-ntp VIP for at least one pod each, and the unbound VIP present exactly
/// when the resolver decision, pinned or implied, is not `External DNS`; with the
/// decision open, `config.helm-prereqs.rules` reads the Core values and decides.
fn service_vips(sd: &SiteDef, effective: &EffectiveDecisions, rows: &mut Vec<Row>) {
    const ROW: &str = "sitedef.network.service-vips";
    const RESOLVER: &str = "recursive-resolver-for-managed-machines";
    let n = &sd.network;
    let v = &n.service_vips;
    let all = v.all();
    let mut problems: Vec<String> = Vec::new();
    // The ISO builder admits an IPv4 service pool only; IPv6 VIPs have their own key.
    if let IpNet::V6(p) = n.forge_service_vip_prefix {
        problems.push(format!(
            "forgeServiceVipPrefix {p} is IPv6: it is the IPv4 pool the ISO builder takes, IPv6 VIPs come from forgeServiceVipPrefixV6"
        ));
    }
    if let Some(IpNet::V4(p)) = n.forge_service_vip_prefix_v6 {
        problems.push(format!("forgeServiceVipPrefixV6 {p} is IPv4"));
    }
    for (key, ip) in &all {
        // The relay VIP is an IPv6 address by definition; an IPv4 one would pass the IPv4
        // pool's membership check and pin nothing the relay Service can take.
        if key == "dhcpV6" && ip.is_ipv4() {
            problems.push(format!(
                "serviceVips.dhcpV6 {ip} is IPv4; the DHCPv6 relay VIP is an IPv6 address"
            ));
            continue;
        }
        // nico-dhcp's own Service is rendered IPv4 single-stack: an IPv6 VIP cannot be pinned.
        if key == "dhcp" && ip.is_ipv6() {
            problems.push(format!(
                "serviceVips.dhcp {ip} is IPv6; the DHCP Service is rendered IPv4 only (the relay's VIP is serviceVips.dhcpV6)"
            ));
            continue;
        }
        match n.service_vip_prefix(ip) {
            Some((_, prefix)) if prefix.contains(ip) => {}
            Some((field, prefix)) => {
                problems.push(format!("serviceVips.{key} {ip} outside {field} {prefix}"));
            }
            None => problems.push(format!(
                "serviceVips.{key} {ip} is IPv6 while forgeServiceVipPrefixV6 is absent"
            )),
        }
    }
    for (i, (key, ip)) in all.iter().enumerate() {
        if let Some((other, _)) = all[..i].iter().find(|(_, o)| o == ip) {
            problems.push(format!(
                "serviceVips.{key} and serviceVips.{other} both {ip}"
            ));
        }
    }
    // The Kubernetes API VIP is another endpoint on the same pool: its own address.
    if let Some((key, _)) = all.iter().find(|(_, ip)| *ip == n.kubernetes.api_vip) {
        problems.push(format!(
            "kubernetes.apiVip {} is also serviceVips.{key}; the Kubernetes API VIP needs an address of its own",
            n.kubernetes.api_vip
        ));
    }
    for (key, ips) in [("dns", &v.dns), ("ntp", &v.ntp)] {
        if ips.is_empty() {
            problems.push(format!("serviceVips.{key} is empty: one VIP per pod"));
        }
    }
    let external_dns = effective
        .values
        .get(RESOLVER)
        .map(|vs| vs.iter().any(|s| s == "External DNS"));
    match (v.unbound, external_dns) {
        (None, Some(false)) => problems.push(format!(
            "serviceVips.unbound absent while `{RESOLVER}` is not External DNS"
        )),
        (Some(ip), Some(true)) => problems.push(format!(
            "serviceVips.unbound {ip} stated while `{RESOLVER}` is External DNS"
        )),
        _ => {}
    }
    let expected = "every service VIP inside the service VIP prefix of its family and distinct, \
                    dns and ntp one per pod, unbound exactly when the decided resolver is not \
                    External DNS";
    if problems.is_empty() {
        let inside = match n.forge_service_vip_prefix_v6 {
            Some(p6) => format!("{} and {p6}", n.forge_service_vip_prefix),
            None => n.forge_service_vip_prefix.to_string(),
        };
        rows.push(Row::pass(
            ROW,
            expected,
            format!("{} VIPs inside {inside}", all.len()),
        ));
    } else {
        rows.push(
            Row::fail(ROW, expected, problems.join("; "))
                .with_fix("state the VIP the Core values pin for the Service, inside the prefix"),
        );
    }
}

/// The managed DPUs' loopback pool, when stated: a prefix or ranges (not both), every range
/// in order, at least one address per managed DPU (`counts.dpus`), and no address of it a
/// control-plane DPU's loopback (the first N addresses of `forgeDpuLoopbackPrefix`, one per
/// site controller, as the ISO builder assigns them).
/// Whether an address pool (a prefix, or ranges) shares an address with `net`.
fn pool_overlaps(pool: &crate::sitedef::AddressPool, net: &IpNet) -> bool {
    if let Some(p) = &pool.prefix
        && (p.contains(net) || net.contains(p))
    {
        return true;
    }
    let (lo, hi) = (net.network(), net.broadcast());
    pool.ranges
        .iter()
        .flatten()
        .any(|r| r.start.is_ipv4() == lo.is_ipv4() && r.start <= hi && r.end >= lo)
}

fn dpu_loopback_pool(sd: &SiteDef, effective: &EffectiveDecisions, rows: &mut Vec<Row>) {
    const ROW: &str = "sitedef.network.dpu-loopback-pool";
    let Some(pool) = &sd.network.pools.dpu_loopback else {
        return;
    };
    let expected = "an IPv4 prefix or ranges, in order, one address per managed DPU, handing out no control-plane DPU loopback";
    let mut problems: Vec<String> = Vec::new();
    match (&pool.prefix, &pool.ranges) {
        (Some(_), Some(_)) => problems.push("both prefix and ranges stated".to_string()),
        (None, None) => problems.push("neither prefix nor ranges stated".to_string()),
        (None, Some(rs)) if rs.is_empty() => problems.push("ranges is empty".to_string()),
        _ => {}
    }
    // Out of the general alignment row (this prefix may lie inside forgeDpuLoopbackPrefix
    // for plain-NIC controllers), so aligned here.
    if let Some(p) = &pool.prefix
        && p.trunc() != *p
    {
        problems.push(format!(
            "prefix {p} is not aligned to its mask (use {})",
            p.trunc()
        ));
    }
    // `[pools.lo-ip]` is Core's IPv4 loopback pool, and the TOML sizing check reads it so;
    // IPv6 loopbacks are the separate `[pools.lo-ip-v6]`, which this key does not describe.
    let ipv6 = pool
        .prefix
        .as_ref()
        .is_some_and(|p| matches!(p, IpNet::V6(_)))
        || pool
            .ranges
            .iter()
            .flatten()
            .any(|r| r.start.is_ipv6() || r.end.is_ipv6());
    if ipv6 {
        problems.push(
            "network.pools.dpuLoopback holds an IPv6 address; [pools.lo-ip] is Core's IPv4 loopback pool (IPv6 loopbacks are [pools.lo-ip-v6])"
                .to_string(),
        );
    } else {
        for r in pool.ranges.iter().flatten() {
            if r.start > r.end {
                problems.push(format!("range {}..{} is reversed", r.start, r.end));
            }
        }
        // Two ranges handing out one address are that address once, as the capacity
        // counts it; the overlap is named so the pool is corrected, not read as larger.
        let ordered: Vec<_> = pool
            .ranges
            .iter()
            .flatten()
            .filter(|r| r.start <= r.end)
            .collect();
        for (i, a) in ordered.iter().enumerate() {
            for b in &ordered[i + 1..] {
                if a.start <= b.end && b.start <= a.end {
                    problems.push(format!(
                        "ranges {}..{} and {}..{} overlap",
                        a.start, a.end, b.start, b.end
                    ));
                }
            }
        }
    }
    let capacity = pool.capacity();
    let dpus = u64::from(sd.counts.dpus);
    if capacity < dpus {
        problems.push(format!(
            "{capacity} addresses for {dpus} managed DPUs (counts.dpus)"
        ));
    }
    let cp = &sd.network.forge_dpu_loopback_prefix;
    // Plain-NIC controllers (`dpu-in-the-site-controllers: no DPU`) take no loopback here.
    let controllers_with_dpus = !effective
        .values
        .get("dpu-in-the-site-controllers")
        .is_some_and(|vs| vs.iter().any(|s| s == "no DPU"));
    let reserved = if controllers_with_dpus {
        sd.hosts.site_controllers.len() as u32
    } else {
        0
    };
    let taken = (1..=reserved).filter_map(|i| match cp.network() {
        std::net::IpAddr::V4(a) => Some(std::net::IpAddr::V4(std::net::Ipv4Addr::from(
            u32::from(a).checked_add(i)?,
        ))),
        std::net::IpAddr::V6(_) => None,
    });
    for ip in taken {
        if pool.contains(ip) {
            problems.push(format!(
                "hands out {ip}, a control-plane DPU loopback in {cp}"
            ));
        }
    }
    // The pool may use the controllers' loopback space beyond what they take (read above),
    // but no other planned network: an address of the admin segment is no loopback.
    for (key, net) in prefixes(sd) {
        if key != "network.forgeDpuLoopbackPrefix" && pool_overlaps(pool, &net) {
            problems.push(format!("overlaps {key} {net}"));
        }
    }
    // Core reserves nothing for the Kubernetes API VIP: a pool holding it would hand the
    // address to a managed DPU.
    if pool.contains(sd.network.kubernetes.api_vip) {
        problems.push(format!(
            "hands out {}, the Kubernetes API VIP (kubernetes.apiVip)",
            sd.network.kubernetes.api_vip
        ));
    }
    if problems.is_empty() {
        rows.push(Row::pass(
            ROW,
            expected,
            format!(
                "{}: {capacity} addresses for {dpus} DPUs, clear of {cp}",
                pool.text()
            ),
        ));
    } else {
        rows.push(
            Row::fail(ROW, expected, problems.join("; "))
                .with_fix("state the pool as the TOML's [pools.lo-ip], sized for counts.dpus and starting past the control-plane DPUs' loopbacks"),
        );
    }
}

/// `fnn.vpcVrfLoopbackPrefix`, when FNN is planned: the control-plane DPUs take its first
/// addresses, one per site controller, and `[pools.vpc-dpu-lo]` the rest, where each managed
/// DPU needs one address per VPC it carries once `use_vpc_vrf_loopback` is on. The prefix is
/// overlay-private, so fewer addresses than `counts.dpus` left over is a warning to widen it.
fn vpc_vrf_loopback(sd: &SiteDef, effective: &EffectiveDecisions, rows: &mut Vec<Row>) {
    const ROW: &str = "sitedef.network.vpc-vrf-loopback";
    let Some(fnn) = &sd.network.fnn else {
        return;
    };
    let prefix = fnn.vpc_vrf_loopback_prefix;
    // Core expands an IPv4 prefix without its broadcast address.
    let total: u64 = match prefix {
        IpNet::V4(n) => (1u64 << (32 - n.prefix_len())).saturating_sub(1),
        IpNet::V6(n) => 1u64 << (128u32.saturating_sub(u32::from(n.prefix_len()))).min(63),
    };
    // Plain-NIC controllers (`dpu-in-the-site-controllers: no DPU`) have no control-plane
    // DPU to take an address here.
    let no_dpu = effective
        .values
        .get("dpu-in-the-site-controllers")
        .is_some_and(|vs| vs.iter().any(|s| s == "no DPU"));
    let controllers = if no_dpu {
        0
    } else {
        sd.hosts.site_controllers.len() as u64
    };
    let left = total.saturating_sub(controllers);
    let dpus = u64::from(sd.counts.dpus);
    let expected = "after the control-plane DPUs' addresses, at least one left per managed DPU";
    let observed = format!(
        "{prefix}: {total} addresses, {controllers} for the control-plane DPUs{}, {left} left for {dpus} managed DPUs",
        if no_dpu { " (no DPU)" } else { "" }
    );
    // The controllers' addresses and one per managed DPU, together.
    if total < controllers.saturating_add(dpus) {
        rows.push(Row::new(ROW, crate::check::Status::Warn, expected, observed).with_fix(
            "widen fnn.vpcVrfLoopbackPrefix to a larger prefix aligned to its mask and disjoint \
                 from the other planned networks: it is overlay-private and never routed outside \
                 the VPC VRFs; once fnn.use_vpc_vrf_loopback is on each DPU needs one address per \
                 VPC it carries",
        ));
    } else {
        rows.push(Row::pass(ROW, expected, observed));
    }
}

fn asn_layout(sd: &SiteDef, rows: &mut Vec<Row>) {
    const ROW: &str = "sitedef.network.asn-layout";
    let n = &sd.network;
    let range = n.bgp_asn_start..=n.bgp_asn_end;
    let mut problems: Vec<(String, String)> = Vec::new();

    // The ISO builder validates every ASN it renders as 1..=4294967295; a u32 lets 0 in.
    let mut asns: Vec<(String, u32)> = vec![
        ("network.datacenterAsn".to_string(), n.datacenter_asn),
        ("network.bgpAsnStart".to_string(), n.bgp_asn_start),
        (
            "the routes ASN (asnLayout.siteControllerRoutes or bgpAsnStart)".to_string(),
            n.site_controller_routes_asn(),
        ),
    ];
    asns.extend(sd.hosts.site_controllers.iter().map(|c| {
        (
            format!("nodeId {}'s ASN", c.node_id),
            n.site_controller_asn(c.node_id),
        )
    }));
    asns.extend(
        sd.hosts
            .site_controllers
            .iter()
            .flat_map(|c| c.tor_peers.iter().flatten())
            .map(|p| (format!("torPeers {}", p.address), p.asn)),
    );
    for (key, asn) in asns {
        if asn == 0 {
            problems.push((
                format!("{key} = 0"),
                "ASNs are 1..=4294967295, as the ISO builder requires".to_string(),
            ));
        }
    }

    if range.contains(&n.datacenter_asn) {
        problems.push((
            format!("network.datacenterAsn = {}", n.datacenter_asn),
            "move the per-DPU ASN range or the datacenter ASN".to_string(),
        ));
    }
    let ids: Vec<u32> = sd
        .hosts
        .site_controllers
        .iter()
        .map(|c| c.node_id)
        .collect();
    if let Some(m) = n
        .asn_layout
        .as_ref()
        .and_then(|l| l.site_controllers.as_ref())
    {
        for id in m.keys().filter(|id| !ids.contains(id)) {
            problems.push((
                format!("network.asnLayout.siteControllers names nodeId {id}, which no site controller has"),
                "key the overrides by the site controllers' nodeId".to_string(),
            ));
        }
    }
    let routes = n.site_controller_routes_asn();
    let overrides = n
        .asn_layout
        .as_ref()
        .and_then(|l| l.site_controllers.as_ref());
    let mut reserved: Vec<u32> = vec![routes];
    reserved.extend(ids.iter().map(|&id| n.site_controller_asn(id)));
    // A node ASN the convention derives has to lie in the range; only an explicit
    // override may sit outside it.
    for &id in &ids {
        let explicit = overrides.is_some_and(|m| m.contains_key(&id));
        let asn = n.site_controller_asn(id);
        if !explicit && !range.contains(&asn) {
            problems.push((
                format!(
                    "nodeId {id} would take {asn}, outside {}..{}",
                    n.bgp_asn_start, n.bgp_asn_end
                ),
                "widen bgpAsnEnd, or state asnLayout".to_string(),
            ));
        }
    }
    // Two controllers on one ASN, or a controller or the routes ASN on the datacenter
    // ASN, is a broken layout whatever the range says.
    for (i, &id) in ids.iter().enumerate() {
        let asn = n.site_controller_asn(id);
        if asn == n.datacenter_asn {
            problems.push((
                format!("nodeId {id} takes {asn}, the datacenter ASN"),
                "give the site controller another ASN".to_string(),
            ));
        }
        for &other in &ids[i + 1..] {
            if n.site_controller_asn(other) == asn {
                problems.push((
                    format!("nodeId {id} and nodeId {other} both take {asn}"),
                    "give each site controller its own ASN".to_string(),
                ));
            }
        }
    }
    if routes == n.datacenter_asn {
        problems.push((
            format!("the routes ASN {routes} is the datacenter ASN"),
            "MetalLB and the site controllers peer with the datacenter; they cannot share its ASN"
                .to_string(),
        ));
    }
    // Counted, not enumerated: the range may span the whole 32-bit space.
    let length = if n.bgp_asn_end >= n.bgp_asn_start {
        u64::from(n.bgp_asn_end - n.bgp_asn_start) + 1
    } else {
        0
    };
    reserved.sort_unstable();
    reserved.dedup();
    let in_range = reserved.iter().filter(|a| range.contains(a)).count() as u64;
    let dpu_pool = length.saturating_sub(in_range);
    if dpu_pool == 0 {
        problems.push((
            format!(
                "no ASN left for DPUs in {}..{}",
                n.bgp_asn_start, n.bgp_asn_end
            ),
            "widen bgpAsnEnd".to_string(),
        ));
    }

    if problems.is_empty() {
        let nodes: Vec<String> = ids
            .iter()
            .map(|&id| n.site_controller_asn(id).to_string())
            .collect();
        rows.push(Row::pass(
            ROW,
            "the ASN range holds the site controller ASNs and leaves a per-DPU pool clear of the datacenter ASN",
            format!(
                "routes {routes}, nodes {}, {dpu_pool} for DPUs in {}..{}",
                nodes.join(" "),
                n.bgp_asn_start,
                n.bgp_asn_end
            ),
        ));
    }
    for (observed, fix) in problems {
        rows.push(Row::fail(ROW, "a consistent ASN layout", observed).with_fix(fix));
    }
}

fn hosts(sd: &SiteDef, rows: &mut Vec<Row>) {
    let controllers = &sd.hosts.site_controllers;

    let mut ids: Vec<u32> = controllers.iter().map(|c| c.node_id).collect();
    ids.sort_unstable();
    let expected: Vec<u32> = (1..=u32::try_from(controllers.len()).unwrap_or(u32::MAX)).collect();
    if ids == expected {
        rows.push(Row::pass(
            "sitedef.hosts.node-ids",
            "node ids run from one without gaps",
            format!("1..{}", controllers.len()),
        ));
    } else {
        rows.push(
            Row::fail(
                "sitedef.hosts.node-ids",
                format!("1..{} without gaps or repeats", controllers.len()),
                format!("{ids:?}"),
            )
            .with_fix("renumber the site controllers"),
        );
    }

    let mut duplicates = Vec::new();
    let mut names = HashSet::new();
    let mut serials = HashSet::new();
    for c in controllers {
        if !names.insert(c.host_name.as_str()) {
            duplicates.push(format!("hostName `{}`", c.host_name));
        }
        if !serials.insert(c.host_serial.as_str()) {
            duplicates.push(format!("hostSerial `{}`", c.host_serial));
        }
    }
    if duplicates.is_empty() {
        rows.push(Row::pass(
            "sitedef.hosts.unique",
            "unique hostnames and serials",
            format!("{} site controllers", controllers.len()),
        ));
    }
    for observed in duplicates {
        rows.push(
            Row::fail(
                "sitedef.hosts.unique",
                "unique hostnames and serials",
                format!("{observed} repeats"),
            )
            .with_fix("give every site controller its own hostname and serial"),
        );
    }

    let bad_macs: Vec<_> = controllers
        .iter()
        .filter_map(|c| c.p0_mac.as_deref().map(|m| (c.host_name.as_str(), m)))
        .filter(|(_, m)| MacAddress::from_str(m).is_err())
        .collect();
    if bad_macs.is_empty() {
        rows.push(Row::pass(
            "sitedef.hosts.p0-mac",
            "every stated p0 MAC parses",
            format!(
                "{} stated",
                controllers.iter().filter(|c| c.p0_mac.is_some()).count()
            ),
        ));
    }
    for (host, mac) in bad_macs {
        rows.push(
            Row::fail(
                "sitedef.hosts.p0-mac",
                "a MAC address like aa:bb:cc:dd:ee:ff",
                format!("{host}: `{mac}`"),
            )
            .with_fix("correct the MAC or leave p0Mac out until post-power-cycle.sh fills it in"),
        );
    }

    // Optional vantage points: when stated, every hostInband probe names a segment.
    if let Some(probes) = &sd.hosts.probe_hosts {
        let segments: HashSet<&str> = sd
            .network
            .segments
            .host_inband
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        let unknown: Vec<&str> = probes
            .host_inband
            .iter()
            .map(|p| p.name.as_str())
            .filter(|n| !segments.contains(n))
            .collect();
        if unknown.is_empty() {
            rows.push(Row::pass(
                "sitedef.hosts.probe-hosts",
                "every hostInband probe names a hostInband segment",
                format!(
                    "{} hostInband probes{}",
                    probes.host_inband.len(),
                    if probes.admin.is_some() {
                        ", one admin probe"
                    } else {
                        ""
                    }
                ),
            ));
        } else {
            rows.push(
                Row::fail(
                    "sitedef.hosts.probe-hosts",
                    "every hostInband probe names a hostInband segment",
                    format!("no segment named {}", unknown.join(", ")),
                )
                .with_fix("use the segment's `name` from network.segments.hostInband"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::Status;
    use crate::sitedef::parse;

    const SAMPLE: &str = include_str!("../examples/site-def.yaml");

    /// A site another tool deploys: its command makes no decision, so no pinned or
    /// implied decision is contradicted and the gate passes.
    #[test]
    fn another_deployer_passes_the_gate() {
        let text = SAMPLE.replacen(
            "./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
            "python3 tools/deploy-site.py --site site1",
            1,
        );
        let sd = parse(&text).expect("sample with another deployer parses");
        let rows = run(&sd, Register::builtin());
        let failures: Vec<_> = rows.iter().filter(|r| r.status != Status::Pass).collect();
        assert!(failures.is_empty(), "{failures:#?}");
        let setup = rows
            .iter()
            .find(|r| r.id == "sitedef.setup.command")
            .unwrap();
        assert!(
            setup.observed.contains("does not run setup.sh"),
            "{}",
            setup.observed
        );
    }

    /// A `bash -c` string from a value the gate cannot read is not another deployer: the
    /// setup row warns that nothing is compared, instead of passing.
    #[test]
    fn an_unreadable_invocation_warns_instead_of_passing() {
        let text = SAMPLE
            .replacen(
                "./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                "bash -c \"$DEPLOY\"",
                1,
            )
            .replacen(
                "    REGISTRY_PULL_SECRET: { from: env }",
                "    DEPLOY: { from: env }\n    REGISTRY_PULL_SECRET: { from: env }",
                1,
            );
        let sd = parse(&text).expect("sample with an unreadable invocation parses");
        let rows = run(&sd, Register::builtin());
        let setup = rows
            .iter()
            .find(|r| r.id == "sitedef.setup.command")
            .unwrap();
        assert_eq!(setup.status, Status::Warn, "{}", setup.observed);
        assert!(
            setup.observed.contains("a value this tool cannot read"),
            "{}",
            setup.observed
        );
    }

    /// The unbound VIP is required only once the resolver decision is known: pinned to the
    /// built-in unbound it is a failure to omit it; left open, the Core values decide later.
    #[test]
    fn unbound_vip_presence_follows_the_decided_resolver() {
        let without = SAMPLE.replace("    unbound: 10.10.126.202", "    # unbound: 10.10.126.202");
        let open = parse(&without).unwrap();
        let rows = run(&open, Register::builtin());
        let row = rows
            .iter()
            .find(|r| r.id == "sitedef.network.service-vips")
            .unwrap();
        assert_eq!(row.status, Status::Pass, "{}", row.observed);
        let pinned = without.replace(
            "  dpu-in-the-site-controllers: BF3 DPU in DPU mode\n",
            "  dpu-in-the-site-controllers: BF3 DPU in DPU mode\n  recursive-resolver-for-managed-machines: Built-in unbound\n",
        );
        let sd = parse(&pinned).unwrap();
        let rows = run(&sd, Register::builtin());
        let row = rows
            .iter()
            .find(|r| r.id == "sitedef.network.service-vips")
            .unwrap();
        assert_eq!(row.status, Status::Fail, "{}", row.observed);
        assert!(
            row.observed.contains("serviceVips.unbound absent"),
            "{}",
            row.observed
        );
    }

    /// A prefix too small for the controllers' own addresses warns even with no managed DPU.
    #[test]
    fn a_vrf_prefix_too_small_for_the_controllers_warns() {
        let text = SAMPLE
            .replace(
                "vpcVrfLoopbackPrefix: 10.10.255.0/24",
                "vpcVrfLoopbackPrefix: 10.10.255.0/31",
            )
            .replace(
                "counts: { hosts: 128, dpus: 128,",
                "counts: { hosts: 128, dpus: 0,",
            );
        let sd = parse(&text).unwrap();
        let row = run(&sd, Register::builtin())
            .into_iter()
            .find(|r| r.id == "sitedef.network.vpc-vrf-loopback")
            .unwrap();
        assert_eq!(row.status, Status::Warn, "{}", row.observed);
        assert!(
            row.observed
                .contains("1 addresses, 3 for the control-plane DPUs"),
            "{}",
            row.observed
        );
    }

    /// Plain-NIC controllers take no VPC VRF loopback, so a prefix that holds exactly one per
    /// managed DPU passes for them and warns for controllers with DPUs.
    #[test]
    fn the_vpc_vrf_loopback_row_reserves_nothing_for_plain_nic_controllers() {
        let narrow = SAMPLE.replace(
            "vpcVrfLoopbackPrefix: 10.10.255.0/24",
            "vpcVrfLoopbackPrefix: 10.10.255.0/25",
        );
        let row_of = |text: &str| {
            let sd = parse(text).unwrap();
            run(&sd, Register::builtin())
                .into_iter()
                .find(|r| r.id == "sitedef.network.vpc-vrf-loopback")
                .unwrap()
        };
        let with_dpus = row_of(&narrow);
        assert_eq!(with_dpus.status, Status::Warn, "{}", with_dpus.observed);
        let plain_nic = narrow.replace(
            "  dpu-in-the-site-controllers: BF3 DPU in DPU mode\n",
            "  dpu-in-the-site-controllers: no DPU\n",
        );
        // Nothing reserved; the /25 still leaves one DPU short, Core handing out no
        // broadcast address.
        let row = row_of(&plain_nic);
        assert_eq!(row.status, Status::Warn, "{}", row.observed);
        assert!(
            row.observed
                .contains("127 addresses, 0 for the control-plane DPUs (no DPU), 127 left for 128 managed DPUs"),
            "{}",
            row.observed
        );
    }

    /// Each VIP is checked against the pool of its own family: the DHCPv6 relay VIP passes
    /// inside `forgeServiceVipPrefixV6` beside the IPv4 VIPs, and fails outside it.
    #[test]
    fn the_relay_vip_is_checked_against_the_ipv6_service_pool() {
        let dual = SAMPLE
            .replace(
                "  # forgeServiceVipPrefixV6: fd00:10:10:126::/64",
                "  forgeServiceVipPrefixV6: fd00:10:10:126::/64",
            )
            .replace(
                "    # dhcpV6: fd00:10:10:126::194",
                "    dhcpV6: fd00:10:10:126::194",
            );
        let sd = parse(&dual).unwrap();
        let rows = run(&sd, Register::builtin());
        let row = rows
            .iter()
            .find(|r| r.id == "sitedef.network.service-vips")
            .unwrap();
        assert_eq!(row.status, Status::Pass, "{}", row.observed);
        assert_eq!(
            row.observed,
            "11 VIPs inside 10.10.126.192/27 and fd00:10:10:126::/64"
        );
        let outside = dual.replace("dhcpV6: fd00:10:10:126::194", "dhcpV6: fd00:10:10:127::194");
        let sd = parse(&outside).unwrap();
        let rows = run(&sd, Register::builtin());
        let row = rows
            .iter()
            .find(|r| r.id == "sitedef.network.service-vips")
            .unwrap();
        assert_eq!(row.status, Status::Fail, "{}", row.observed);
        assert!(
            row.observed.contains(
                "serviceVips.dhcpV6 fd00:10:10:127::194 outside forgeServiceVipPrefixV6 fd00:10:10:126::/64"
            ),
            "{}",
            row.observed
        );
    }

    /// Plain-NIC controllers take no loopback from forgeDpuLoopbackPrefix, so a managed
    /// pool over that prefix is fine for them and a failure for controllers with DPUs.
    #[test]
    fn controller_loopbacks_are_reserved_only_with_dpus() {
        let over_cp = SAMPLE.replace(
            "dpuLoopback: { prefix: 10.10.62.0/24 }",
            "dpuLoopback: { prefix: 10.10.63.0/24 }",
        );
        let rows = run(&parse(&over_cp).unwrap(), Register::builtin());
        let row = rows
            .iter()
            .find(|r| r.id == "sitedef.network.dpu-loopback-pool")
            .unwrap();
        assert_eq!(row.status, Status::Fail, "{}", row.observed);
        let plain_nic = over_cp.replace(
            "  dpu-in-the-site-controllers: BF3 DPU in DPU mode\n",
            "  dpu-in-the-site-controllers: no DPU\n",
        );
        let rows = run(&parse(&plain_nic).unwrap(), Register::builtin());
        let row = rows
            .iter()
            .find(|r| r.id == "sitedef.network.dpu-loopback-pool")
            .unwrap();
        assert_eq!(row.status, Status::Pass, "{}", row.observed);
    }

    /// `[pools.lo-ip]` is Core's IPv4 pool: an IPv6 prefix, or a range with an IPv6 end,
    /// is refused before it is sized, naming the pool IPv6 loopbacks come from.
    #[test]
    fn an_ipv6_loopback_pool_is_refused() {
        for to in [
            "dpuLoopback: { ranges: [{ start: 10.10.62.1, end: 'fd00::1' }] }",
            "dpuLoopback: { prefix: 'fd00:62::/120' }",
        ] {
            let text = SAMPLE.replace("dpuLoopback: { prefix: 10.10.62.0/24 }", to);
            let rows = run(&parse(&text).unwrap(), Register::builtin());
            let row = rows
                .iter()
                .find(|r| r.id == "sitedef.network.dpu-loopback-pool")
                .unwrap();
            assert_eq!(row.status, Status::Fail, "{to}: {}", row.observed);
            assert!(
                row.observed.contains(
                    "holds an IPv6 address; [pools.lo-ip] is Core's IPv4 loopback pool (IPv6 loopbacks are [pools.lo-ip-v6])"
                ),
                "{to}: {}",
                row.observed
            );
        }
    }

    /// Overlapping ranges are named and counted once: two ranges of 80 covering 120
    /// addresses are short for 128 DPUs.
    #[test]
    fn overlapping_loopback_ranges_are_named_and_counted_once() {
        let text = SAMPLE.replace(
            "dpuLoopback: { prefix: 10.10.62.0/24 }",
            "dpuLoopback: { ranges: [{ start: 10.10.62.1, end: 10.10.62.80 }, { start: 10.10.62.41, end: 10.10.62.120 }] }",
        );
        let rows = run(&parse(&text).unwrap(), Register::builtin());
        let row = rows
            .iter()
            .find(|r| r.id == "sitedef.network.dpu-loopback-pool")
            .unwrap();
        assert_eq!(row.status, Status::Fail, "{}", row.observed);
        assert!(
            row.observed
                .contains("ranges 10.10.62.1..10.10.62.80 and 10.10.62.41..10.10.62.120 overlap"),
            "{}",
            row.observed
        );
        assert!(
            row.observed.contains("120 addresses for 128 managed DPUs"),
            "{}",
            row.observed
        );
    }

    /// A short VRF loopback prefix warns and does not block: the row is `Warn`, not `Fail`.
    #[test]
    fn a_short_vrf_loopback_prefix_warns_without_blocking() {
        let text = SAMPLE.replace(
            "vpcVrfLoopbackPrefix: 10.10.255.0/24",
            "vpcVrfLoopbackPrefix: 10.10.255.0/27",
        );
        let rows = run(&parse(&text).unwrap(), Register::builtin());
        let row = rows
            .iter()
            .find(|r| r.id == "sitedef.network.vpc-vrf-loopback")
            .unwrap();
        assert_eq!(row.status, Status::Warn, "{}", row.observed);
    }

    #[test]
    fn sample_passes_the_gate() {
        let sd = parse(SAMPLE).expect("sample parses");
        let rows = run(&sd, Register::builtin());
        let failures: Vec<_> = rows.iter().filter(|r| r.status != Status::Pass).collect();
        assert!(failures.is_empty(), "{failures:#?}");
        assert_eq!(rows.len(), 17, "one pass row per invariant: {rows:#?}");
    }

    /// Combinations the register supports must pass the gate: a reviewer found the
    /// generated rules firing for `Skip` where only `Install` applies, and an NGC-only
    /// site being denied its pull secret.
    #[test]
    fn supported_combinations_pass_the_gate() {
        let pins: &[(&str, &str)] = &[
            (
                "DPF skipped with the iPXE bootstrap CA pinned",
                "  dpf: Skip\n  dpu-bootstrap-ca-ipxe-provisioned: legacy_download\n",
            ),
            (
                "DPF skipped with BMC rotation",
                "  dpf: Skip\n  autonomous-bmc-and-uefi-credential-rotation: [BMC rotation]\n",
            ),
            (
                "DPF installed with a host still on the iPXE path",
                "  dpf: Install\n  dpu-bootstrap-ca-ipxe-provisioned: legacy_download\n",
            ),
            (
                "NVLink partitioning through explicit NMX-C mappings, no RMS",
                "  optional-components: [REST group, NVLink partitioning]\n",
            ),
            (
                "NGC-only site pulling with a secret",
                "  staging-host: Connected\n  external-registry-access: Direct\n  provider-run-registry-host: Not applicable\n  registry-authentication: Credentialed pulls\n",
            ),
        ];
        for (name, pin) in pins {
            let text = SAMPLE
                .replacen("  staging-host: Air-gapped with a transfer path\n", "", 1)
                .replacen(
                    "  build-host: Yes\n",
                    &format!("  build-host: Yes\n{pin}"),
                    1,
                );
            let text = if pin.contains("staging-host") {
                text
            } else {
                text.replacen(
                    "  build-host: Yes\n",
                    "  staging-host: Air-gapped with a transfer path\n  build-host: Yes\n",
                    1,
                )
            };
            // A pinned `dpf: Skip` needs the command to skip DPF too; the gate now checks that.
            let text = if pin.contains("dpf: Skip") {
                text.replacen("--skip-rms", "--skip-rms --skip-dpf", 1)
            } else {
                text
            };
            let text = if pin.contains("optional-components") {
                text.replacen(
                    "  optional-components: [REST group]",
                    "  # optional-components: [REST group]",
                    1,
                )
            } else {
                text
            };
            let sd = parse(&text).expect("parses");
            let rows = run(&sd, Register::builtin());
            let failures: Vec<_> = rows.iter().filter(|r| r.status == Status::Fail).collect();
            assert!(failures.is_empty(), "{name}: {failures:#?}");
        }
    }

    #[test]
    fn stated_options_are_stored_under_the_register_spelling() {
        let text = SAMPLE.replacen(
            "dpu-in-the-site-controllers: BF3 DPU in DPU mode",
            "dpu-in-the-site-controllers: \"no dpu \"",
            1,
        );
        let sd = parse(&text).expect("parses");
        let effective = effective_decisions(&sd, Register::builtin());
        assert_eq!(
            effective.values.get("dpu-in-the-site-controllers"),
            Some(&vec!["no DPU".to_string()])
        );
    }

    #[test]
    fn a_node_asn_by_convention_is_range_checked_even_with_an_asn_layout() {
        let text = SAMPLE.replacen(
            "bgpAsnEnd: 4244767060",
            "bgpAsnEnd: 4244766862\n  asnLayout: { siteControllerRoutes: 4244766860 }",
            1,
        );
        assert_ne!(text, SAMPLE, "splice target missing");
        let sd = parse(&text).expect("parses");
        let rows = run(&sd, Register::builtin());
        let row = rows
            .iter()
            .find(|r| r.id == "sitedef.network.asn-layout" && r.status == Status::Fail)
            .expect("a failing asn-layout row");
        assert!(
            row.observed.contains("nodeId 3 would take 4244766863"),
            "{}",
            row.observed
        );
    }

    /// An external RMS runs with `--skip-rms`.
    /// A word the gate cannot read is named on the failing row too, where it matters most.
    #[test]
    fn an_unreadable_word_is_named_on_a_failing_row() {
        let text = SAMPLE.replacen("--skip-rms", "$REGISTRY_PULL_SECRET", 1);
        let sd = parse(&text).expect("parses");
        let rows = run(&sd, Register::builtin());
        let failing: Vec<_> = rows
            .iter()
            .filter(|r| r.id == "sitedef.setup.command" && r.status == Status::Fail)
            .collect();
        assert!(
            failing.iter().any(|r| r
                .observed
                .contains("not readable here, not compared: $REGISTRY_PULL_SECRET")),
            "{failing:#?}"
        );
    }

    #[test]
    fn an_external_rms_passes_the_gate_with_skip_rms() {
        let text = SAMPLE
            .replacen(
                "  optional-components: [REST group]",
                "  optional-components: [REST group, RMS]",
                1,
            )
            .replacen(
                "  build-host: Yes\n",
                "  build-host: Yes\n  rms: External RMS\n",
                1,
            );
        let sd = parse(&text).expect("parses");
        let rows = run(&sd, Register::builtin());
        let failing: Vec<_> = rows
            .iter()
            .filter(|r| r.id == "sitedef.setup.command" && r.status == Status::Fail)
            .collect();
        assert!(failing.is_empty(), "{failing:#?}");
    }

    /// `--skip-rms` with RMS among the components is an external RMS, so a pinned rack
    /// profile is not contradicted by an implied `rms: Not applicable`.
    #[test]
    fn an_unpinned_rms_with_skip_rms_is_external_when_the_components_include_rms() {
        let text = SAMPLE
            .replacen(
                "  optional-components: [REST group]",
                "  optional-components: [REST group, RMS]",
                1,
            )
            .replacen(
                "  rack-profiles: Not applicable",
                "  rack-profiles: Built-in profiles",
                1,
            );
        let sd = parse(&text).expect("parses");
        let dec = effective_decisions(&sd, Register::builtin());
        assert_eq!(
            dec.values.get("rms").map(Vec::as_slice),
            Some(&["External RMS".to_string()][..])
        );
        let rows = run(&sd, Register::builtin());
        let failing: Vec<_> = rows.iter().filter(|r| r.status == Status::Fail).collect();
        assert!(failing.is_empty(), "{failing:#?}");
    }

    /// An external observability stack runs without `--with-observability`.
    #[test]
    fn an_external_observability_stack_passes_the_gate_without_the_switch() {
        let text = SAMPLE.replacen(
            "  observability: No pipeline",
            "  observability: External stack",
            1,
        );
        let sd = parse(&text).expect("parses");
        let rows = run(&sd, Register::builtin());
        let failing: Vec<_> = rows
            .iter()
            .filter(|r| r.id == "sitedef.setup.command" && r.status == Status::Fail)
            .collect();
        assert!(failing.is_empty(), "{failing:#?}");
    }

    /// The example implies `rms: Not applicable` from its component list; a command that
    /// would install RMS anyway is caught at the gate.
    /// A site name setup.sh would refuse fails the gate; one it accepts passes, dots and all.
    #[test]
    fn a_site_name_setup_sh_refuses_fails_the_gate() {
        for (name, ok) in [
            ("nvex lab1", false),
            ("-lab", false),
            ("nvex-lab1.v2_a", true),
        ] {
            let text = SAMPLE.replacen("  name: site1\n", &format!("  name: {name}\n"), 1);
            assert_ne!(text, SAMPLE, "splice target missing");
            let sd = parse(&text).expect("parses");
            let rows = run(&sd, Register::builtin());
            let row = rows
                .iter()
                .find(|r| r.id == "sitedef.site.name")
                .expect("the name row");
            assert_eq!(row.status == Status::Pass, ok, "{name}: {}", row.observed);
        }
    }

    /// A zone or API hostname that is not a DNS name fails the gate naming the key and why.
    #[test]
    fn dns_zone_and_api_hostname_must_be_dns_names() {
        for (zone, host, why) in [
            ("site1.dc1.example.net", "api.site1.dc1.example.net", None),
            (
                "site_1.example.net",
                "api.site1.example.net",
                Some("dnsZone `site_1.example.net`: a character other than"),
            ),
            (
                "site1.example.net",
                "api.site1..example.net",
                Some("apiHostname `api.site1..example.net`: an empty label"),
            ),
            (
                "site1.example.net",
                "-api.site1.example.net",
                Some("a label starting or ending with a hyphen"),
            ),
            (
                "site1.example.net",
                &format!("{}.example.net", "a".repeat(64)),
                Some("a label longer than 63"),
            ),
        ] {
            let text = SAMPLE
                .replacen(
                    "  dnsZone: site1.dc1.example.net\n",
                    &format!("  dnsZone: {zone}\n"),
                    1,
                )
                .replacen(
                    "  apiHostname: api.site1.dc1.example.net",
                    &format!("  apiHostname: {host}"),
                    1,
                );
            let sd = parse(&text).expect("parses");
            let rows = run(&sd, Register::builtin());
            let row = rows
                .iter()
                .find(|r| r.id == "sitedef.site.dns-names")
                .expect("the dns row");
            match why {
                None => assert_eq!(row.status, Status::Pass, "{}", row.observed),
                Some(why) => {
                    assert_eq!(row.status, Status::Fail, "{}", row.observed);
                    assert!(row.observed.contains(why), "{}", row.observed);
                }
            }
        }
    }

    /// `Not applicable` beside an option that applies contradicts itself and fails the row.
    #[test]
    fn not_applicable_beside_another_option_fails_the_decision_row() {
        let text = SAMPLE.replacen(
            "  build-host: Yes\n",
            "  build-host: Yes\n  managed-host-dpu-generation: [BF3, Not applicable]\n",
            1,
        );
        assert_ne!(text, SAMPLE, "splice target missing");
        let sd = parse(&text).expect("parses");
        let rows = run(&sd, Register::builtin());
        let row = rows
            .iter()
            .find(|r| {
                r.id == "sitedef.decisions.managed-host-dpu-generation" && r.status == Status::Fail
            })
            .expect("a failing decision row");
        assert!(
            row.expected.contains("`Not applicable` alone"),
            "{}",
            row.expected
        );
    }

    #[test]
    fn a_command_against_an_implied_decision_fails_the_gate() {
        let text = SAMPLE.replacen(
            "--metallb-config values/metallb-config.yaml --skip-rms",
            "--metallb-config values/metallb-config.yaml",
            1,
        );
        assert_ne!(text, SAMPLE, "splice target missing");
        let sd = parse(&text).expect("parses");
        let rows = run(&sd, Register::builtin());
        let row = rows
            .iter()
            .find(|r| r.id == "sitedef.setup.command" && r.status == Status::Fail)
            .expect("a failing setup row");
        assert!(
            row.observed.contains("rms `In-cluster nv-rms`")
                && row.observed.contains("implied by optional-components"),
            "{}",
            row.observed
        );
    }

    /// Several control-plane OOB segments join the gate's rows each under its own name: one
    /// that overlaps another, or whose gateway is outside its prefix, is named by its prefix,
    /// and two disjoint ones pass.
    #[test]
    fn several_control_plane_oob_segments_are_each_checked() {
        let rows = |to: &str| {
            let text = SAMPLE.replacen(
                "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }]",
                to,
                1,
            );
            assert_ne!(text, SAMPLE, "splice target missing");
            let sd = parse(&text).expect("parses");
            run(&sd, Register::builtin())
        };
        let fails = |rows: &[Row], id: &str| {
            rows.iter()
                .filter(|r| r.id == id && r.status == Status::Fail)
                .map(|r| r.observed.clone())
                .collect::<Vec<_>>()
                .join(" | ")
        };
        let ok = rows(
            "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }, { prefix: 10.10.249.48/28, gateway: 10.10.249.62, mtu: 1500 }]",
        );
        assert_eq!(fails(&ok, "sitedef.network.no-overlap"), "");
        assert_eq!(fails(&ok, "sitedef.network.gateway-inside"), "");

        let overlap = rows(
            "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }, { prefix: 10.10.248.48/29, gateway: 10.10.248.54, mtu: 1500 }]",
        );
        let said = fails(&overlap, "sitedef.network.no-overlap");
        assert!(
            said.contains("controlPlaneOob[10.10.248.48/28]")
                && said.contains("controlPlaneOob[10.10.248.48/29]"),
            "{said}"
        );

        let outside = rows(
            "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }, { prefix: 10.10.249.48/28, gateway: 10.10.250.1, mtu: 1500 }]",
        );
        let said = fails(&outside, "sitedef.network.gateway-inside");
        assert!(
            said.contains("network.segments.controlPlaneOob[10.10.249.48/28].gateway"),
            "{said}"
        );
    }

    #[test]
    fn an_ipv6_gateway_on_the_last_or_zero_address_is_accepted() {
        for gateway in ["fd00:1::3", "fd00:1::"] {
            let text = SAMPLE.replacen(
                "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }]",
                &format!("controlPlaneOob: [{{ prefix: \"fd00:1::/126\", gateway: \"{gateway}\", mtu: 1500 }}]"),
                1,
            );
            assert_ne!(text, SAMPLE, "splice target missing");
            let sd = parse(&text).expect("parses");
            let rows = run(&sd, Register::builtin());
            let gateway_rows: Vec<_> = rows
                .iter()
                .filter(|r| r.id == "sitedef.network.gateway-inside" && r.status == Status::Fail)
                .collect();
            assert!(gateway_rows.is_empty(), "{gateway}: {gateway_rows:#?}");
        }
    }

    /// `dpf` is read from the command when it is not pinned, so a conflict that depends
    /// on it fires at the gate.
    #[test]
    fn a_skip_dpf_command_makes_a_bf4_fleet_fail_the_gate() {
        let text = SAMPLE
            .replacen(
                "--metallb-config values/metallb-config.yaml --skip-rms",
                "--metallb-config values/metallb-config.yaml --skip-rms --skip-dpf",
                1,
            )
            .replacen(
                "  build-host: Yes\n",
                "  build-host: Yes\n  managed-host-dpu-generation: BF4 generic\n",
                1,
            );
        assert_ne!(text, SAMPLE, "splice targets missing");
        let sd = parse(&text).expect("parses");
        let effective = effective_decisions(&sd, Register::builtin());
        assert_eq!(effective.values.get("dpf"), Some(&vec!["Skip".to_string()]));
        assert_eq!(
            effective.implied_by.get("dpf").map(String::as_str),
            Some("setup.command")
        );
        let rows = run(&sd, Register::builtin());
        assert!(
            rows.iter()
                .any(|r| r.status == Status::Fail && r.observed.contains("BF4 generic")),
            "{rows:#?}"
        );
    }

    #[test]
    fn duplicate_or_datacenter_controller_asns_fail_the_gate() {
        for (name, layout, needle) in [
            (
                "two controllers on one ASN",
                "  asnLayout: { siteControllers: { 2: 4244766861 } }",
                "nodeId 1 and nodeId 2 both take 4244766861",
            ),
            (
                "a controller on the datacenter ASN",
                "  asnLayout: { siteControllers: { 3: 65034 } }",
                "nodeId 3 takes 65034, the datacenter ASN",
            ),
        ] {
            let text = SAMPLE.replacen(
                "bgpAsnEnd: 4244767060",
                &format!("bgpAsnEnd: 4244767060\n{layout}"),
                1,
            );
            let sd = parse(&text).expect("parses");
            let rows = run(&sd, Register::builtin());
            let hit = rows.iter().any(|r| {
                r.id == "sitedef.network.asn-layout"
                    && r.status == Status::Fail
                    && r.observed.contains(needle)
            });
            assert!(hit, "{name}: {rows:#?}");
        }
    }

    #[test]
    fn a_probe_on_an_unknown_segment_fails_the_gate() {
        let text = SAMPLE.replacen(
            "{ name: rack1, address: 10.10.72.250 }",
            "{ name: rack9, address: 10.10.72.250 }",
            1,
        );
        assert_ne!(text, SAMPLE, "splice target missing");
        let sd = parse(&text).expect("parses");
        let rows = run(&sd, Register::builtin());
        let row = rows
            .iter()
            .find(|r| r.id == "sitedef.hosts.probe-hosts")
            .expect("row");
        assert_eq!(row.status, Status::Fail);
        assert!(row.observed.contains("rack9"), "{}", row.observed);
    }

    #[test]
    fn implications_fill_in_what_the_stated_decisions_imply() {
        let sd = parse(SAMPLE).expect("sample parses");
        let effective = effective_decisions(&sd, Register::builtin());
        let one = |s: &str| vec![s.to_string()];
        // An air-gapped staging host implies the external registry answer.
        assert_eq!(
            effective.values.get("external-registry-access"),
            Some(&one("Not applicable"))
        );
        assert_eq!(
            effective
                .implied_by
                .get("external-registry-access")
                .map(String::as_str),
            Some("staging-host")
        );
        // A `lacks` rule: the pinned Optional components list has no RMS box, so
        // rms is implied Not applicable, and through it the RMS chart source. Rack
        // profiles stay open: they place hosts in racks whether or not RMS runs.
        assert_eq!(effective.values.get("rms"), Some(&one("Not applicable")));
        assert_eq!(
            effective
                .implied_by
                .get("rms-chart-source")
                .map(String::as_str),
            Some("rms")
        );
        assert!(!effective.implied_by.contains_key("rack-profiles"));
        // Stated entries are never overwritten by an implication.
        assert_eq!(effective.values.get("build-host"), Some(&one("Yes")));
        assert!(!effective.implied_by.contains_key("build-host"));
    }

    /// One broken value per invariant; each case names the row id that must fail
    /// and a fragment the row's observed text must carry.
    #[test]
    fn each_invariant_names_its_offender() {
        struct Case {
            name: &'static str,
            from: &'static str,
            to: &'static str,
            row: &'static str,
            observed: &'static str,
        }
        let cases = [
            Case {
                name: "unknown decision",
                from: "  build-host: Yes\n",
                to: "  build-host: Yes\n  colour-scheme: blue\n",
                row: "sitedef.decisions.colour-scheme",
                observed: "not in the register",
            },
            Case {
                name: "invalid option",
                from: "staging-host: Air-gapped with a transfer path",
                to: "staging-host: Sometimes connected",
                row: "sitedef.decisions.staging-host",
                observed: "Sometimes connected",
            },
            Case {
                name: "stated decision absent",
                from: "  build-host: Yes\n",
                to: "",
                row: "sitedef.decisions.build-host",
                observed: "absent",
            },
            Case {
                name: "implied decision may be stated when it agrees",
                from: "  build-host: Yes\n",
                to: "  build-host: Yes\n  external-registry-access: Not applicable\n",
                row: "sitedef.decisions",
                observed: "8 stated",
            },
            Case {
                name: "stated value contradicts an implication",
                from: "  build-host: Yes\n",
                to: "  build-host: Yes\n  external-registry-access: Direct\n",
                row: "sitedef.decisions.external-registry-access",
                observed: "`Direct`",
            },
            Case {
                name: "an rms component-manager role without any RMS",
                from: "  build-host: Yes\n",
                to: "  build-host: Yes\n  component-manager-backends: RMS for every role\n",
                row: "sitedef.decisions.conflict",
                observed: "component-manager-backends = `RMS for every role`",
            },
            Case {
                name: "machines registered without a TPM cannot be attested",
                from: "  build-host: Yes\n",
                to: "  build-host: Yes\n  tpm-required: Not required\n  measured-boot-attestation: 'On'\n",
                row: "sitedef.decisions.conflict",
                observed: "tpm-required = `Not required`",
            },
            Case {
                name: "conflict between held options",
                from: "  build-host: Yes\n",
                to: "  build-host: Yes\n  source-of-the-nico-images: Pulled from NGC\n",
                row: "sitedef.decisions.conflict",
                observed: "source-of-the-nico-images = `Pulled from NGC`",
            },
            Case {
                name: "a Postgres store with an empty KEK-provider list",
                from: "  build-host: Yes\n",
                to: "  build-host: Yes\n  credential-store: Postgres envelope-encrypted\n  key-wrapping-for-the-postgres-store: []\n",
                row: "sitedef.decisions.conflict",
                observed: "key-wrapping-for-the-postgres-store",
            },
            Case {
                name: "conflict with an unticked box",
                from: "  rack-profiles: Not applicable",
                to: "  rack-profiles: Built-in profiles",
                row: "sitedef.decisions.conflict",
                observed: "rack-profiles = `Built-in profiles`",
            },
            Case {
                name: "list given to a single-select",
                from: "  build-host: Yes\n",
                to: "  build-host: [Yes, No]\n",
                row: "sitedef.decisions.build-host",
                observed: "2 values",
            },
            Case {
                name: "misaligned prefix",
                from: "forgeServiceVipPrefix: 10.10.126.192/27",
                to: "forgeServiceVipPrefix: 10.10.126.193/27",
                row: "sitedef.network.prefix-aligned",
                observed: "network.forgeServiceVipPrefix",
            },
            Case {
                name: "overlapping prefixes",
                from: "admin:           { prefix: 10.10.60.0/24, gateway: 10.10.60.1",
                to: "admin:           { prefix: 10.10.63.128/26, gateway: 10.10.63.129",
                row: "sitedef.network.no-overlap",
                observed: "network.segments.admin.prefix",
            },
            Case {
                name: "gateway outside its prefix",
                from: "gateway: 10.10.248.62, mtu: 1500 }",
                to: "gateway: 10.10.248.1, mtu: 1500 }",
                row: "sitedef.network.gateway-inside",
                observed: "network.segments.controlPlaneOob.gateway",
            },
            Case {
                name: "an unterminated quote in the setup command",
                from: "--skip-rms",
                to: "--skip-rms \"--skip-dpf",
                row: "sitedef.setup.command",
                observed: "unterminated double quote",
            },
            Case {
                name: "a switch setup.sh does not know",
                from: "--skip-rms",
                to: "--skip-rms --skpi-dpf",
                row: "sitedef.setup.command",
                observed: "does not accept `--skpi-dpf`",
            },
            Case {
                name: "an install variable setup.sh would reject",
                from: "command: ./setup.sh",
                to: "command: NICO_INSTALL_DPF=yes ./setup.sh",
                row: "sitedef.setup.command",
                observed: "NICO_INSTALL_DPF must be true or false",
            },
            Case {
                name: "gateway on the network address",
                from: "gateway: 10.10.248.62, mtu: 1500 }",
                to: "gateway: 10.10.248.48, mtu: 1500 }",
                row: "sitedef.network.gateway-inside",
                observed: "the network address",
            },
            Case {
                name: "a DPU loopback pool that covers the control-plane DPUs' loopbacks",
                from: "dpuLoopback: { prefix: 10.10.62.0/24 }",
                to: "dpuLoopback: { prefix: 10.10.63.128/26 }",
                row: "sitedef.network.dpu-loopback-pool",
                observed: "hands out 10.10.63.129, a control-plane DPU loopback",
            },
            Case {
                name: "a VRF loopback prefix with fewer addresses left than managed DPUs warns",
                from: "vpcVrfLoopbackPrefix: 10.10.255.0/24",
                to: "vpcVrfLoopbackPrefix: 10.10.255.0/27",
                row: "sitedef.network.vpc-vrf-loopback",
                observed: "31 addresses, 3 for the control-plane DPUs, 28 left for 128 managed DPUs",
            },
            Case {
                name: "a DPU loopback pool too small for the managed DPUs",
                from: "dpuLoopback: { prefix: 10.10.62.0/24 }",
                to: "dpuLoopback: { ranges: [{ start: 10.10.62.1, end: 10.10.62.2 }] }",
                row: "sitedef.network.dpu-loopback-pool",
                observed: "2 addresses for 128 managed DPUs (counts.dpus)",
            },
            Case {
                name: "a DPU loopback pool with both a prefix and ranges",
                from: "dpuLoopback: { prefix: 10.10.62.0/24 }",
                to: "dpuLoopback: { prefix: 10.10.62.0/24, ranges: [{ start: 10.10.62.1, end: 10.10.62.9 }] }",
                row: "sitedef.network.dpu-loopback-pool",
                observed: "both prefix and ranges stated",
            },
            Case {
                name: "a service VIP outside the prefix",
                from: "api: 10.10.126.208",
                to: "api: 10.10.127.208",
                row: "sitedef.network.service-vips",
                observed: "serviceVips.api 10.10.127.208 outside forgeServiceVipPrefix",
            },
            Case {
                name: "two services on one VIP",
                from: "dns: [10.10.126.195, 10.10.126.196]",
                to: "dns: [10.10.126.195, 10.10.126.195]",
                row: "sitedef.network.service-vips",
                observed: "serviceVips.dns[1] and serviceVips.dns[0] both 10.10.126.195",
            },
            Case {
                name: "Not applicable with a trailing blank still contradicts the option beside it",
                from: "  build-host: Yes\n",
                to: "  build-host: Yes\n  managed-host-dpu-generation: [BF3, \"Not applicable \"]\n",
                row: "sitedef.decisions.managed-host-dpu-generation",
                observed: "Not applicable",
            },
            Case {
                name: "the Kubernetes API VIP on a service VIP",
                from: "apiVip: 10.10.126.193",
                to: "apiVip: 10.10.126.208",
                row: "sitedef.network.service-vips",
                observed: "kubernetes.apiVip 10.10.126.208 is also serviceVips.api",
            },
            Case {
                name: "an IPv6 address as the DHCP VIP",
                from: "    dhcp: 10.10.126.194",
                to: "    dhcp: fd00:10:10:126::1",
                row: "sitedef.network.service-vips",
                observed: "serviceVips.dhcp fd00:10:10:126::1 is IPv6; the DHCP Service is rendered IPv4 only",
            },
            Case {
                name: "an IPv4 address as the DHCPv6 relay VIP",
                from: "    # dhcpV6: fd00:10:10:126::194",
                to: "    dhcpV6: 10.10.126.203",
                row: "sitedef.network.service-vips",
                observed: "serviceVips.dhcpV6 10.10.126.203 is IPv4; the DHCPv6 relay VIP is an IPv6 address",
            },
            Case {
                name: "a managed DPU loopback prefix over the admin segment",
                from: "dpuLoopback: { prefix: 10.10.62.0/24 }",
                to: "dpuLoopback: { prefix: 10.10.60.0/24 }",
                row: "sitedef.network.dpu-loopback-pool",
                observed: "overlaps network.segments.admin.prefix 10.10.60.0/24",
            },
            Case {
                name: "a managed DPU loopback range inside the admin segment",
                from: "dpuLoopback: { prefix: 10.10.62.0/24 }",
                to: "dpuLoopback: { ranges: [{ start: 10.10.60.5, end: 10.10.60.9 }] }",
                row: "sitedef.network.dpu-loopback-pool",
                observed: "overlaps network.segments.admin.prefix 10.10.60.0/24",
            },
            Case {
                name: "a managed DPU loopback pool holding the Kubernetes API VIP",
                from: "apiVip: 10.10.126.193",
                to: "apiVip: 10.10.62.7",
                row: "sitedef.network.dpu-loopback-pool",
                observed: "hands out 10.10.62.7, the Kubernetes API VIP (kubernetes.apiVip)",
            },
            Case {
                name: "a managed DPU loopback prefix not aligned to its mask",
                from: "dpuLoopback: { prefix: 10.10.62.0/24 }",
                to: "dpuLoopback: { prefix: 10.10.62.1/24 }",
                row: "sitedef.network.dpu-loopback-pool",
                observed: "prefix 10.10.62.1/24 is not aligned to its mask (use 10.10.62.0/24)",
            },
            Case {
                name: "an IPv6 relay VIP with no IPv6 service pool",
                from: "    # dhcpV6: fd00:10:10:126::194",
                to: "    dhcpV6: fd00:10:10:126::194",
                row: "sitedef.network.service-vips",
                observed: "serviceVips.dhcpV6 fd00:10:10:126::194 is IPv6 while forgeServiceVipPrefixV6 is absent",
            },
            Case {
                name: "an IPv4 prefix as the IPv6 service pool",
                from: "  # forgeServiceVipPrefixV6: fd00:10:10:126::/64",
                to: "  forgeServiceVipPrefixV6: 10.10.127.0/24",
                row: "sitedef.network.service-vips",
                observed: "forgeServiceVipPrefixV6 10.10.127.0/24 is IPv4",
            },
            Case {
                name: "an IPv6 relay VIP outside the IPv6 service pool",
                from: "    # dhcpV6: fd00:10:10:126::194",
                to: "    dhcpV6: fd00:10:10:127::194",
                row: "sitedef.network.service-vips",
                observed: "serviceVips.dhcpV6 fd00:10:10:127::194 is IPv6 while forgeServiceVipPrefixV6 is absent",
            },
            Case {
                name: "VLAN pool beyond 4094",
                from: "vlan: { start: 100, end: 501 }",
                to: "vlan: { start: 100, end: 4095 }",
                row: "sitedef.network.pool-range",
                observed: "network.pools.vlan",
            },
            Case {
                name: "inverted pool",
                from: "vlan: { start: 100, end: 501 }",
                to: "vlan: { start: 501, end: 100 }",
                row: "sitedef.network.pool-order",
                observed: "network.pools.vlan",
            },
            Case {
                name: "datacenter ASN inside the per-DPU pool",
                from: "datacenterAsn: 65034",
                to: "datacenterAsn: 4244766865",
                row: "sitedef.network.asn-layout",
                observed: "network.datacenterAsn",
            },
            Case {
                name: "a zero ASN, which the ISO builder rejects",
                from: "datacenterAsn: 65034",
                to: "datacenterAsn: 0",
                row: "sitedef.network.asn-layout",
                observed: "network.datacenterAsn = 0",
            },
            Case {
                name: "ASN range too small for the site controllers and a DPU",
                from: "bgpAsnEnd: 4244767060",
                to: "bgpAsnEnd: 4244766863",
                row: "sitedef.network.asn-layout",
                observed: "no ASN left for DPUs",
            },
            Case {
                name: "ASN override for a node that does not exist",
                from: "bgpAsnEnd: 4244767060",
                to: "bgpAsnEnd: 4244767060\n  asnLayout: { siteControllers: { 7: 4244766867 } }",
                row: "sitedef.network.asn-layout",
                observed: "nodeId 7",
            },
            Case {
                name: "node id gap",
                from: "nodeId: 3, bmc: 10.10.248.51",
                to: "nodeId: 4, bmc: 10.10.248.51",
                row: "sitedef.hosts.node-ids",
                observed: "[1, 2, 4]",
            },
            Case {
                name: "duplicate hostname",
                from: "hostName: sc3,",
                to: "hostName: sc1,",
                row: "sitedef.hosts.unique",
                observed: "hostName `sc1`",
            },
            Case {
                name: "unparsable MAC",
                from: "p0Mac: \"aa:bb:cc:dd:ee:03\"",
                to: "p0Mac: \"not-a-mac\"",
                row: "sitedef.hosts.p0-mac",
                observed: "sc3: `not-a-mac`",
            },
        ];
        for case in &cases {
            assert!(
                SAMPLE.contains(case.from),
                "{}: fixture anchor missing",
                case.name
            );
            let sd = parse(&SAMPLE.replacen(case.from, case.to, 1))
                .unwrap_or_else(|e| panic!("{}: fixture must parse: {e}", case.name));
            let rows = run(&sd, Register::builtin());
            let hit = rows
                .iter()
                .find(|r| r.id == case.row && r.observed.contains(case.observed));
            assert!(
                hit.is_some(),
                "{}: no row {} with `{}` in {:#?}",
                case.name,
                case.row,
                case.observed,
                rows
            );
            let expect_pass = case.row == "sitedef.decisions";
            assert_eq!(
                hit.map(|r| r.status == Status::Pass),
                Some(expect_pass),
                "{}: status",
                case.name
            );
        }
    }
}
