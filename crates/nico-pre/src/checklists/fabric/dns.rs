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

//! `fabric.dns.resolution`: from the probe hosts, the names the site depends on resolve through
//! the site's resolver (`network.nameServer`) to what the plan says.
//!
//! One `dig` script runs on each vantage point over SSH: the admin probe host, which stands for
//! the admin segment and, with DPF, for the DPU network, and the BMC probe host. The lookups are:
//!
//! * `site.apiHostname`, which must resolve to exactly the Core API VIP (`serviceVips.api`);
//! * the reverse lookup of that VIP, whose absence is a warning, not a failure;
//! * with the decision `External DNS`, every `.forge` name NICo's services answer to, each to the
//!   VIPs the site definition gives it (with the built-in unbound the records do not exist before
//!   `setup.sh`, so these lookups are left out);
//! * with DPF installed, the registry host name, from the admin probe host.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::net::IpAddr;

use eyre::eyre;

use super::super::config::{DPF_HELM_REPO_DEFAULTS, DPF_IMAGE_REPO_DEFAULT};
use super::vantage::probe_hosts;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner};
use crate::setup_cmd::{Resolved, SetupCommand};
use crate::sitedef::SiteDef;

/// Seconds `dig` waits for an answer, and the number of tries.
const DIG: [&str; 4] = ["+time=2", "+tries=2", "+noall", "+comments"];

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let what = Scope {
        external_dns: ctx.decided("recursive-resolver-for-managed-machines", "External DNS"),
        dpf: ctx.decided("dpf", "Install"),
        repos: dpf_repo_names(ctx),
    };
    check(ctx.sd, &what, &probe::shared())
}

/// The decisions that change which names are looked up.
#[derive(Debug, Clone)]
struct Scope {
    external_dns: bool,
    dpf: bool,
    /// With DPF, the names of the helm and image repositories the setup states.
    repos: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
enum Expect {
    /// The answer holds exactly these addresses.
    Exactly(BTreeSet<IpAddr>),
    /// Any address will do: the name only has to resolve.
    Resolves,
    /// The reverse lookup: any name; its absence is a warning.
    Ptr,
}

#[derive(Debug, Clone, PartialEq)]
struct Query {
    /// What the lookup is called: `apiHostname api.site1.dc1.example.net`.
    label: String,
    /// The name looked up, or the address for a reverse lookup.
    subject: String,
    reverse: bool,
    expect: Expect,
    /// Run only from the admin probe host (the DPU network).
    admin_only: bool,
}

/// The `.forge` names and the service VIP each answers to; the same list as
/// `config.helm-prereqs.rules` checks the built-in unbound for.
const FORGE_NAMES: [(&str, &str); 7] = [
    ("carbide-api.forge", "api"),
    ("nico-api.forge", "api"),
    ("carbide-pxe.forge", "pxe"),
    ("nico-pxe.forge", "pxe"),
    ("carbide-static-pxe.forge", "pxe"),
    ("carbide-ntp.forge", "ntp"),
    ("nico-ntp.forge", "ntp"),
];

fn addresses(sd: &SiteDef, vip: &str) -> BTreeSet<IpAddr> {
    let v = &sd.network.service_vips;
    match vip {
        "api" => BTreeSet::from([v.api]),
        "pxe" => BTreeSet::from([v.pxe]),
        _ => v.ntp.iter().copied().collect(),
    }
}

/// The host of a URL or a repository reference (`oci://host/path`, `https://host`, `host/path`),
/// when it is a name and not an address.
fn host_name(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    if rest.starts_with('[') {
        return None;
    }
    let host = rest.split(['/', ':']).next()?;
    (host.parse::<IpAddr>().is_err() && is_dns_name(host)).then(|| host.to_string())
}

/// A DNS name: dot-separated labels of letters, digits, `-` and `_`, none empty or over 63
/// characters, the whole at most 253, and not starting with `-` (which `dig` would take for an
/// option). The text of a registry URL or a repository value reaches a shell command, so only
/// such a name does: anything else is not looked up.
fn is_dns_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && !name.starts_with('-')
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
}

/// The host of the registry URL, when it is a name.
fn registry_name(sd: &SiteDef) -> Option<String> {
    host_name(&sd.hosts.registry_host.as_ref()?.url)
}

/// The names the DPF installation pulls from besides the registry, as the setup states them:
/// each helm repository (`NICO_DPF_HELM_REPO_*`, or setup.sh's default when the variable is
/// unset) and the image repository `NICO_DPF_IMAGE_REPO`. A variable whose value comes from a
/// source or an expression is not read here, and a repository given as an address has nothing to
/// resolve. Each name once, in the order stated.
fn dpf_repo_names(ctx: &Ctx) -> Vec<String> {
    let setup = &ctx.sd.setup;
    let cmd = SetupCommand::parse(setup);
    let mut urls: Vec<&str> = Vec::new();
    for (var, default) in DPF_HELM_REPO_DEFAULTS {
        // setup.sh reads `${VAR:-default}`: an empty value is the default too.
        match cmd.variable(var, setup) {
            Resolved::Plain(v) if !v.is_empty() => urls.push(v),
            Resolved::Plain(_) | Resolved::Absent => urls.push(default),
            _ => {}
        }
    }
    match cmd.variable("NICO_DPF_IMAGE_REPO", setup) {
        Resolved::Plain(v) if !v.is_empty() => urls.push(v),
        Resolved::Plain(_) | Resolved::Absent => urls.push(DPF_IMAGE_REPO_DEFAULT),
        _ => {}
    }
    let mut names: Vec<String> = Vec::new();
    for name in urls.into_iter().filter_map(host_name) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

fn queries(sd: &SiteDef, scope: &Scope) -> Vec<Query> {
    let api = sd.network.service_vips.api;
    let mut out = vec![
        Query {
            label: format!("apiHostname {}", sd.site.api_hostname),
            subject: sd.site.api_hostname.clone(),
            reverse: false,
            expect: Expect::Exactly(BTreeSet::from([api])),
            admin_only: false,
        },
        Query {
            label: format!("reverse {api}"),
            subject: api.to_string(),
            reverse: true,
            expect: Expect::Ptr,
            admin_only: false,
        },
    ];
    if scope.external_dns {
        for (name, vip) in FORGE_NAMES {
            out.push(Query {
                label: name.to_string(),
                subject: name.to_string(),
                reverse: false,
                expect: Expect::Exactly(addresses(sd, vip)),
                admin_only: false,
            });
        }
    }
    if scope.dpf {
        let registry = registry_name(sd);
        let repos = scope.repos.iter().filter(|r| Some(*r) != registry.as_ref());
        let named = registry
            .iter()
            .map(|n| (format!("registry {n}"), n.clone()))
            .chain(repos.map(|n| (format!("DPF repository {n}"), n.clone())));
        for (label, subject) in named {
            out.push(Query {
                label,
                subject,
                reverse: false,
                expect: Expect::Resolves,
                admin_only: true,
            });
        }
    }
    out
}

/// The script one vantage point runs: one `dig` per query, each under a `@@` line.
fn script(resolver: IpAddr, queries: &[&Query]) -> String {
    let mut s = String::new();
    for (i, q) in queries.iter().enumerate() {
        let _ = write!(s, "echo '@@{i}'; dig @{resolver} ");
        // The subject is a validated name or an address; it is quoted all the same.
        if q.reverse {
            let _ = write!(s, "-x '{}' ", q.subject);
        } else {
            let _ = write!(s, "'{}' A ", q.subject);
        }
        let _ = writeln!(s, "{} +answer 2>&1", DIG.join(" "));
    }
    s
}

/// What one `dig` printed.
#[derive(Debug, Clone, PartialEq)]
enum Reply {
    Got {
        /// The header's status: `NOERROR`, `NXDOMAIN`, `SERVFAIL`, `REFUSED`.
        status: String,
        /// The data of each answer record: an address, or a name without its final dot.
        data: Vec<String>,
        /// The type of each answer record (`A`, `CNAME`, `PTR`), as `data`.
        kinds: Vec<String>,
    },
    /// No server answered: unreachable, refused or timed out.
    NoServer,
    /// `dig` is not installed there.
    Missing,
    Other(String),
}

fn parse_dig(text: &str) -> Reply {
    if text.contains("dig: not found") || text.contains("dig: command not found") {
        return Reply::Missing;
    }
    if text.contains("no servers could be reached") {
        return Reply::NoServer;
    }
    let Some(status) = text
        .lines()
        .find(|l| l.contains("->>HEADER<<-"))
        .and_then(|l| l.split("status: ").nth(1))
        .and_then(|l| l.split(',').next())
    else {
        return Reply::Other(
            text.lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("no output")
                .to_string(),
        );
    };
    let (data, kinds): (Vec<String>, Vec<String>) = text
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with(';'))
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (_name, _ttl, class) = (f.next()?, f.next()?, f.next()?);
            (class == "IN").then_some(())?;
            let kind = f.next()?.to_string();
            Some((
                f.collect::<Vec<_>>()
                    .join(" ")
                    .trim_end_matches('.')
                    .to_string(),
                kind,
            ))
        })
        .unzip();
    Reply::Got {
        status: status.trim().to_string(),
        data,
        kinds,
    }
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Ok(String),
    Warn(String),
    Fail(String),
}

fn judge(q: &Query, reply: &Reply) -> Verdict {
    let (status, data, kinds) = match reply {
        Reply::Got {
            status,
            data,
            kinds,
        } => (status.as_str(), data, kinds),
        Reply::NoServer => return Verdict::Fail("no answer from the resolver".to_string()),
        Reply::Missing => return Verdict::Fail("`dig` is not installed".to_string()),
        Reply::Other(why) => return Verdict::Fail(why.clone()),
    };
    if status != "NOERROR" {
        return match q.expect {
            Expect::Ptr => Verdict::Warn(format!("no PTR record ({status})")),
            _ => Verdict::Fail(status.to_string()),
        };
    }
    match &q.expect {
        Expect::Ptr if data.is_empty() => Verdict::Warn("no PTR record".to_string()),
        // A CNAME that leads to no PTR answers NOERROR with a name in it, which is not a
        // reverse record.
        Expect::Ptr if !kinds.iter().any(|k| k == "PTR") => {
            Verdict::Warn(format!("answers {} but no PTR record", data.join(", ")))
        }
        Expect::Ptr => Verdict::Ok(data.join(", ")),
        _ if data.is_empty() => Verdict::Fail("answers with no records".to_string()),
        // A CNAME that leads nowhere answers NOERROR with no address in it.
        Expect::Resolves if !data.iter().any(|d| d.parse::<IpAddr>().is_ok()) => {
            Verdict::Fail(format!("answers {} but no address", data.join(", ")))
        }
        Expect::Resolves => Verdict::Ok(data.join(", ")),
        Expect::Exactly(want) => {
            let got: BTreeSet<IpAddr> = data.iter().filter_map(|d| d.parse().ok()).collect();
            if &got == want {
                Verdict::Ok(data.join(", "))
            } else {
                let list = |s: &BTreeSet<IpAddr>| {
                    s.iter()
                        .map(IpAddr::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                Verdict::Fail(format!("answers {}, expected {}", list(&got), list(want)))
            }
        }
    }
}

fn check(sd: &SiteDef, scope: &Scope, runner: &Runner) -> eyre::Result<Outcome> {
    let all = queries(sd, scope);
    let (vantages, deferred) = probe_hosts(sd);
    if vantages.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no vantage point stated: {}",
            deferred.join(", ")
        )));
    }
    let resolver = sd.network.name_server;
    let mut fails = Vec::new();
    let mut warns = Vec::new();
    let mut unreached = Vec::new();
    let mut lookups = 0;
    let mut api = String::new();
    for v in &vantages {
        let mine: Vec<&Query> = all.iter().filter(|q| v.admin || !q.admin_only).collect();
        let out = match runner.run(&v.target, &["sh", "-c", &script(resolver, &mine)], None) {
            Ok(out) => out,
            Err(e) => {
                unreached.push(format!("{}: {e}", v.name));
                continue;
            }
        };
        let text = out.stdout_text();
        let mut sections: Vec<(usize, String)> = Vec::new();
        for line in text.lines() {
            if let Some(n) = line.strip_prefix("@@").and_then(|n| n.trim().parse().ok()) {
                sections.push((n, String::new()));
            } else if let Some((_, body)) = sections.last_mut() {
                body.push_str(line);
                body.push('\n');
            }
        }
        if sections.is_empty() {
            unreached.push(format!(
                "{}: the lookups gave no answer ({})",
                v.name,
                out.stderr_text().lines().next().unwrap_or("no output")
            ));
            continue;
        }
        for (i, q) in mine.iter().enumerate() {
            lookups += 1;
            let reply = sections
                .iter()
                .find(|(n, _)| *n == i)
                .map_or(Reply::Other("no output".to_string()), |(_, b)| parse_dig(b));
            if reply == Reply::Missing {
                unreached.push(format!("{}: `dig` is not installed there", v.name));
                break;
            }
            match judge(q, &reply) {
                Verdict::Ok(got) if q.label.starts_with("apiHostname") => api = got,
                Verdict::Ok(_) => {}
                Verdict::Warn(why) => {
                    warns.push(format!("{} from {}: {why}", q.label, v.name));
                }
                Verdict::Fail(why) => {
                    fails.push(format!("{} from {}: {why}", q.label, v.name));
                }
            }
        }
    }
    let note = if deferred.is_empty() {
        String::new()
    } else {
        format!("; deferred: {}", deferred.join(", "))
    };
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{}{note}", fails.join("; ")),
            fix: format!(
                "the records of the resolver {resolver}: the site zone `{}` and `apiHostname`",
                sd.site.dns_zone
            ),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!("could not look up from {}", unreached.join("; ")));
    }
    if !warns.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{}{note}", warns.join("; ")),
            fix: "add the PTR record for the API VIP to the reverse zone".to_string(),
        });
    }
    Ok(Outcome::Pass(format!(
        "{} vantage points, {lookups} lookups through {resolver} ok; {} -> {api}{note}",
        vantages.len(),
        sd.site.api_hostname
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    /// What `dig` of BIND 9.18 printed on a Linux host (captured in a container against a
    /// local `dnsmasq`): answers, a PTR, a refusal, an authoritative NXDOMAIN, and no server.
    const REAL: &str = include_str!("fixtures/dig-bind-linux.txt");

    fn real(section: &str) -> String {
        REAL.split("== ")
            .find(|s| s.starts_with(section))
            .and_then(|b| b.split_once('\n'))
            .map(|(_, rest)| {
                rest.lines()
                    .filter(|l| !l.starts_with("status="))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_else(|| panic!("no `{section}` in the fixture"))
    }

    /// A reply whose records are addresses (`A`) or, for a name, a `PTR`.
    fn got(status: &str, data: &[&str]) -> Reply {
        Reply::Got {
            status: status.to_string(),
            data: data.iter().map(|d| d.to_string()).collect(),
            kinds: data
                .iter()
                .map(|d| {
                    if d.parse::<IpAddr>().is_ok() {
                        "A"
                    } else {
                        "PTR"
                    }
                    .to_string()
                })
                .collect(),
        }
    }

    /// `dig` output read as a reply: the real captures, and the forms for a missing program.
    #[test]
    fn dig_output_is_read_as_a_reply() {
        let cases = [
            (
                "a (two addresses)",
                got("NOERROR", &["10.1.1.1", "10.1.1.2"]),
            ),
            ("refused", got("REFUSED", &[])),
            ("ptr", got("NOERROR", &["api.site.test"])),
            ("nxdomain", got("NXDOMAIN", &[])),
            ("refused port", Reply::NoServer),
        ];
        for (section, want) in cases {
            assert_eq!(parse_dig(&real(section)), want, "{section}");
        }
        assert_eq!(parse_dig("sh: dig: not found\n"), Reply::Missing);
        assert_eq!(parse_dig("sh: 1: dig: not found\n"), Reply::Missing);
    }

    fn query(expect: Expect) -> Query {
        Query {
            label: "apiHostname api.site1.dc1.example.net".to_string(),
            subject: "api.site1.dc1.example.net".to_string(),
            reverse: false,
            expect,
            admin_only: false,
        }
    }

    fn set(addrs: &[&str]) -> BTreeSet<IpAddr> {
        addrs.iter().map(|a| a.parse().unwrap()).collect()
    }

    /// Each way a lookup can answer, as the check judges it.
    #[test]
    fn a_lookup_passes_warns_or_fails_by_what_it_answers() {
        let api = query(Expect::Exactly(set(&["10.10.126.208"])));
        let ntp = query(Expect::Exactly(set(&["10.10.126.199", "10.10.126.200"])));
        let ptr = query(Expect::Ptr);
        let resolves = query(Expect::Resolves);
        let cases: Vec<(&str, &Query, Reply, &str, &str)> = vec![
            (
                "the expected address",
                &api,
                got("NOERROR", &["10.10.126.208"]),
                "ok",
                "",
            ),
            (
                "another address names both",
                &api,
                got("NOERROR", &["10.10.126.99"]),
                "fail",
                "answers 10.10.126.99, expected 10.10.126.208",
            ),
            (
                "an extra address",
                &api,
                got("NOERROR", &["10.10.126.208", "10.10.126.99"]),
                "fail",
                "answers 10.10.126.99, 10.10.126.208, expected 10.10.126.208",
            ),
            ("NXDOMAIN", &api, got("NXDOMAIN", &[]), "fail", "NXDOMAIN"),
            ("SERVFAIL", &api, got("SERVFAIL", &[]), "fail", "SERVFAIL"),
            ("REFUSED", &api, got("REFUSED", &[]), "fail", "REFUSED"),
            (
                "an empty answer",
                &api,
                got("NOERROR", &[]),
                "fail",
                "answers with no records",
            ),
            (
                "no server",
                &api,
                Reply::NoServer,
                "fail",
                "no answer from the resolver",
            ),
            (
                "every address of a set",
                &ntp,
                got("NOERROR", &["10.10.126.200", "10.10.126.199"]),
                "ok",
                "",
            ),
            (
                "one of a set is not all",
                &ntp,
                got("NOERROR", &["10.10.126.199"]),
                "fail",
                "expected 10.10.126.199, 10.10.126.200",
            ),
            (
                "a name that only has a CNAME",
                &resolves,
                got("NOERROR", &["target.example.net"]),
                "fail",
                "answers target.example.net but no address",
            ),
            (
                "a name with a CNAME and its address",
                &resolves,
                got("NOERROR", &["target.example.net", "10.10.250.30"]),
                "ok",
                "",
            ),
            (
                "a PTR present",
                &ptr,
                got("NOERROR", &["api.site1.dc1.example.net"]),
                "ok",
                "",
            ),
            (
                "a PTR absent is a warning",
                &ptr,
                got("NXDOMAIN", &[]),
                "warn",
                "no PTR record (NXDOMAIN)",
            ),
            (
                "a PTR with an empty answer is a warning",
                &ptr,
                got("NOERROR", &[]),
                "warn",
                "no PTR record",
            ),
            (
                "a name that only has to resolve",
                &resolves,
                got("NOERROR", &["10.10.250.9"]),
                "ok",
                "",
            ),
            (
                "a registry name that does not resolve",
                &resolves,
                got("NXDOMAIN", &[]),
                "fail",
                "NXDOMAIN",
            ),
        ];
        for (name, q, reply, kind, said) in cases {
            let verdict = judge(q, &reply);
            let (k, text) = match &verdict {
                Verdict::Ok(_) => ("ok", ""),
                Verdict::Warn(t) => ("warn", t.as_str()),
                Verdict::Fail(t) => ("fail", t.as_str()),
            };
            assert_eq!(k, kind, "{name}: {verdict:?}");
            assert!(text.contains(said), "{name}: `{text}` lacks `{said}`");
        }
    }

    /// The queries follow the decisions: the API name and its reverse always; the `.forge` names
    /// with External DNS, each to the VIPs the site gives it; the registry name with DPF, from
    /// the admin probe host only, and not when the registry is an address.
    #[test]
    fn the_queries_follow_the_decisions() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let sd = ctx.sd;
            let plain = queries(
                sd,
                &Scope {
                    external_dns: false,
                    dpf: false,
                    repos: vec![],
                },
            );
            assert_eq!(
                plain.iter().map(|q| q.label.as_str()).collect::<Vec<_>>(),
                [
                    "apiHostname api.site1.dc1.example.net",
                    "reverse 10.10.126.208"
                ]
            );
            let external = queries(
                sd,
                &Scope {
                    external_dns: true,
                    dpf: false,
                    repos: vec![],
                },
            );
            assert_eq!(external.len(), 2 + FORGE_NAMES.len());
            let ntp = external
                .iter()
                .find(|q| q.label == "nico-ntp.forge")
                .unwrap();
            assert_eq!(
                ntp.expect,
                Expect::Exactly(set(&["10.10.126.199", "10.10.126.200", "10.10.126.201"]))
            );
            let pxe = external
                .iter()
                .find(|q| q.label == "carbide-static-pxe.forge")
                .unwrap();
            assert_eq!(pxe.expect, Expect::Exactly(set(&["10.10.126.197"])));
            let dpf = queries(
                sd,
                &Scope {
                    external_dns: false,
                    dpf: true,
                    repos: vec![],
                },
            );
            let registry = dpf.last().unwrap();
            assert_eq!(registry.label, "registry registry.site1.dc1.example.net");
            assert!(registry.admin_only && registry.expect == Expect::Resolves);
            // The repositories come after the registry, each once, and not the registry again.
            let repos = [
                "registry.site1.dc1.example.net",
                "nvcr.io",
                "helm.ngc.nvidia.com",
            ]
            .map(String::from)
            .to_vec();
            let dpf = queries(
                sd,
                &Scope {
                    external_dns: false,
                    dpf: true,
                    repos,
                },
            );
            let labels: Vec<&str> = dpf.iter().skip(2).map(|q| q.label.as_str()).collect();
            assert_eq!(
                labels,
                [
                    "registry registry.site1.dc1.example.net",
                    "DPF repository nvcr.io",
                    "DPF repository helm.ngc.nvidia.com"
                ]
            );
            assert!(
                dpf.iter()
                    .skip(2)
                    .all(|q| q.admin_only && q.expect == Expect::Resolves)
            );
            // A registry given as an address has nothing to resolve.
            assert_eq!(
                registry_name(sd),
                Some("registry.site1.dc1.example.net".to_string())
            );
        });
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "url: registry.site1.dc1.example.net",
            "url: https://10.10.250.30:5000/v2",
        );
        example.with_ctx(|ctx| assert_eq!(registry_name(ctx.sd), None));
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "url: registry.site1.dc1.example.net",
            "url: https://reg.example.net:5000/v2",
        );
        example
            .with_ctx(|ctx| assert_eq!(registry_name(ctx.sd), Some("reg.example.net".to_string())));
    }

    /// The repository names come from the helm variables (setup.sh's default where unset) and
    /// `NICO_DPF_IMAGE_REPO`: each host once, none for an address, none for a value this tool
    /// cannot read.
    #[test]
    fn the_dpf_repository_names_come_from_the_setup() {
        let example = Example::new();
        // The example sets one helm repository, on the registry; the other two are defaults.
        example.with_ctx(|ctx| {
            assert_eq!(
                dpf_repo_names(ctx),
                [
                    "registry.site1.dc1.example.net",
                    "nvcr.io",
                    "helm.ngc.nvidia.com"
                ]
            );
        });
        let from =
            "    NICO_DPF_HELM_REPO_CARBIDE: oci://registry.site1.dc1.example.net/nico-charts";
        for (to, want) in [
            // An address and a source resolve to nothing to look up; an empty value is
            // setup.sh's default (`${VAR:-default}`), and an unset image repository is too.
            (
                "    NICO_DPF_HELM_REPO_CARBIDE: oci://10.10.250.30/nico-charts\n    NICO_DPF_IMAGE_REPO: images.site1.example.net/nico",
                vec!["nvcr.io", "helm.ngc.nvidia.com", "images.site1.example.net"],
            ),
            (
                "    NICO_DPF_HELM_REPO_CARBIDE: { from: file, path: ./charts-repo }\n    NICO_DPF_HELM_REPO_OCI: \"\"",
                vec!["nvcr.io", "helm.ngc.nvidia.com"],
            ),
            (
                "    NICO_DPF_HELM_REPO_CARBIDE: https://charts.example.net/a\n    NICO_DPF_HELM_REPO_OCI: charts.example.net/b\n    NICO_DPF_HELM_REPO_HTTPS: https://charts.example.net:8443",
                // Every helm repository is on one host, and the image repository, unset, is
                // setup.sh's default on NGC.
                vec!["charts.example.net", "nvcr.io"],
            ),
            // An image repository the setup states replaces the default.
            (
                "    NICO_DPF_HELM_REPO_CARBIDE: https://charts.example.net/a\n    NICO_DPF_HELM_REPO_OCI: charts.example.net/b\n    NICO_DPF_HELM_REPO_HTTPS: https://charts.example.net:8443\n    NICO_DPF_IMAGE_REPO: images.example.net/dpf",
                vec!["charts.example.net", "images.example.net"],
            ),
        ] {
            let example = Example::new();
            example.splice("site-def.yaml", from, to);
            example.with_ctx(|ctx| assert_eq!(dpf_repo_names(ctx), want, "{to}"));
        }
        assert_eq!(host_name("[fd00::30]:5000"), None);
        assert_eq!(
            host_name("oci://reg.example.net:5000/x").as_deref(),
            Some("reg.example.net")
        );
    }

    /// The `.forge` names are the ones `config` looks for in the built-in unbound.
    #[test]
    fn the_forge_names_are_the_ones_config_checks() {
        let config = include_str!("../config.rs");
        for (name, _) in FORGE_NAMES {
            assert!(
                config.contains(&format!("(\"{name}\", ")),
                "{name} is not in config.rs"
            );
        }
    }

    /// The script holds one `dig` per query through the resolver, forward or reverse.
    #[test]
    fn the_script_asks_the_resolver_for_each_query() {
        let q = [
            query(Expect::Resolves),
            Query {
                reverse: true,
                subject: "10.10.126.208".to_string(),
                ..query(Expect::Ptr)
            },
        ];
        let refs: Vec<&Query> = q.iter().collect();
        let s = script("10.10.0.11".parse().unwrap(), &refs);
        assert!(s.contains("echo '@@0'; dig @10.10.0.11 'api.site1.dc1.example.net' A +time=2 +tries=2 +noall +comments +answer 2>&1"), "{s}");
        assert!(
            s.contains("echo '@@1'; dig @10.10.0.11 -x '10.10.126.208' +time=2"),
            "{s}"
        );
    }

    /// Fake `ssh` that is a probe host with a resolver behind it: it answers every `dig` in the
    /// script from `answers`, in the form `dig` prints.
    fn probe_host(dir: &std::path::Path, api_answer: &str, ptr: bool) -> Runner {
        let path = dir.join("ssh");
        let ptr_block = if ptr {
            "echo ';; ->>HEADER<<- opcode: QUERY, status: NOERROR, id: 1'; echo ';; ANSWER SECTION:'; echo '208.126.10.10.in-addr.arpa. 300 IN PTR api.site1.dc1.example.net.'"
        } else {
            "echo ';; ->>HEADER<<- opcode: QUERY, status: NXDOMAIN, id: 1'"
        };
        let body = format!(
            r#"for last; do :; done
case "$last" in
  *"api.site1.dc1.example.net"*)
    echo '@@0'
    echo ';; ->>HEADER<<- opcode: QUERY, status: NOERROR, id: 2'
    echo ';; ANSWER SECTION:'
    echo 'api.site1.dc1.example.net. 300 IN A {api_answer}' ;;
esac
case "$last" in
  *"-x "*"10.10.126.208"*) echo '@@1'; {ptr_block};;
esac
case "$last" in
  *"registry.site1.dc1.example.net"*)
    echo '@@2'
    echo ';; ->>HEADER<<- opcode: QUERY, status: NOERROR, id: 3'
    echo ';; ANSWER SECTION:'
    echo 'registry.site1.dc1.example.net. 300 IN A 10.10.250.30' ;;
esac
case "$last" in
  *"nvcr.io"*)
    echo '@@3'
    echo ';; ->>HEADER<<- opcode: QUERY, status: NOERROR, id: 4'
    echo ';; ANSWER SECTION:'
    echo 'nvcr.io. 300 IN A 10.10.250.31' ;;
esac
case "$last" in
  *"helm.ngc.nvidia.com"*)
    echo '@@4'
    echo ';; ->>HEADER<<- opcode: QUERY, status: NOERROR, id: 5'
    echo ';; ANSWER SECTION:'
    echo 'helm.ngc.nvidia.com. 300 IN A 10.10.250.32' ;;
esac
printf '\n@nico-pre-exit=0@\n' >&2"#
        );
        probe::write_script(&path, &body);
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example: both probe hosts look up the API name and its reverse
    /// through the resolver; a wrong address fails naming both, a missing PTR warns, and without
    /// a probe host for a segment that segment is deferred.
    #[test]
    fn the_check_looks_up_from_each_probe_host() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let scope = Scope { external_dns: false, dpf: false, repos: vec![] };

            let outcome = check(ctx.sd, &scope, &probe_host(dir.path(), "10.10.126.208", true)).unwrap();
            assert_eq!(
                outcome,
                Outcome::Pass("2 vantage points, 4 lookups through 10.10.0.11 ok; api.site1.dc1.example.net -> 10.10.126.208".to_string())
            );

            let outcome = check(ctx.sd, &scope, &probe_host(dir.path(), "10.10.126.99", true)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else { panic!("{outcome:?}") };
            assert!(observed.contains("apiHostname api.site1.dc1.example.net from probeHosts.admin 10.10.60.250: answers 10.10.126.99, expected 10.10.126.208"), "{observed}");
            assert!(observed.contains("hosts.bmcProbeHost 10.10.250.20"), "{observed}");

            let outcome = check(ctx.sd, &scope, &probe_host(dir.path(), "10.10.126.208", false)).unwrap();
            let Outcome::Warn { observed, .. } = &outcome else { panic!("{outcome:?}") };
            assert!(observed.contains("reverse 10.10.126.208 from probeHosts.admin 10.10.60.250: no PTR record (NXDOMAIN)"), "{observed}");

            // Through the process-wide runner, as the checklist runs it.
            let outcome = probe::with_test_runner(probe_host(dir.path(), "10.10.126.208", true), || run(ctx).unwrap());
            // The example installs DPF, so the admin probe host also looks up the registry name
            // and the two helm repositories the setup leaves at setup.sh's defaults.
            let Outcome::Pass(text) = &outcome else { panic!("{outcome:?}") };
            assert!(text.contains("7 lookups"), "{text}");
        });
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "  bmcProbeHost: 10.10.250.20",
            "  # no bmcProbeHost",
        );
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let scope = Scope {
                external_dns: false,
                dpf: false,
                repos: vec![],
            };
            let outcome = check(
                ctx.sd,
                &scope,
                &probe_host(dir.path(), "10.10.126.208", true),
            )
            .unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.contains("1 vantage points")
                    && text.contains("deferred: the BMC segment (no hosts.bmcProbeHost)"),
                "{text}"
            );
        });
    }

    /// A probe host without `dig` is an error, not a pass; no probe host at all is a skip.
    #[test]
    fn a_missing_dig_is_an_error_and_no_vantage_point_is_a_skip() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ssh");
            probe::write_script(
                &path,
                "echo '@@0'; echo 'sh: dig: not found'; printf '\\n@nico-pre-exit=0@\\n' >&2",
            );
            let runner = Runner::default().with_ssh_program(path);
            let scope = Scope {
                external_dns: false,
                dpf: false,
                repos: vec![],
            };
            let err = check(ctx.sd, &scope, &runner).unwrap_err().to_string();
            assert!(err.contains("`dig` is not installed there"), "{err}");
        });
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "  bmcProbeHost: 10.10.250.20",
            "  # no bmcProbeHost",
        );
        example.with_ctx(|ctx| {
            let mut text = std::fs::read_to_string(ctx.site_def_path).unwrap();
            let start = text.find("  probeHosts:").unwrap();
            let end = start + text[start..].find("  siteControllers:").unwrap();
            text.replace_range(start..end, "");
            let sd = crate::sitedef::parse(&text).unwrap();
            let scope = Scope {
                external_dns: false,
                dpf: false,
                repos: vec![],
            };
            let outcome = check(&sd, &scope, &Runner::default()).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(why) if why.contains("no hosts.probeHosts.admin")),
                "{outcome:?}"
            );
        });
    }
    /// The text of a registry URL or a repository value reaches a shell command, so only a DNS
    /// name does: shell syntax, a name that starts like an option and an over-long label are not
    /// looked up, and the script quotes what it does look up.
    #[test]
    fn only_a_dns_name_reaches_the_script() {
        for bad in [
            "reg$(id).example.net",
            "reg;reboot",
            "a b.example.net",
            "reg`id`.example.net",
            "-x.example.net",
            "reg..example.net",
            "reg.example.net.",
            "",
        ] {
            assert!(!is_dns_name(bad), "{bad:?}");
            assert_eq!(host_name(&format!("oci://{bad}/charts")), None, "{bad:?}");
        }
        for good in [
            "registry.site1.dc1.example.net",
            "nvcr.io",
            "a-b_c.d9.example",
        ] {
            assert!(is_dns_name(good), "{good}");
        }
        assert!(!is_dns_name(&format!("{}.example", "a".repeat(64))));
        assert_eq!(host_name("oci://reg$(id).example.net/x"), None);
        let q = Query {
            subject: "nvcr.io".to_string(),
            ..query(Expect::Resolves)
        };
        let s = script("10.10.0.11".parse().unwrap(), &[&q]);
        assert!(s.contains("dig @10.10.0.11 'nvcr.io' A"), "{s}");

        // Run as written with a stand-in `dig`, the shell hands it the bare name.
        let dir = tempfile::tempdir().unwrap();
        probe::write_script(&dir.path().join("dig"), "echo \"ARGS: $*\"");
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&s)
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("ARGS: @10.10.0.11 nvcr.io A "), "{text}");
    }

    /// A reverse lookup is a pass only with a PTR record: a CNAME that leads to none is a
    /// warning, and a CNAME followed by its PTR passes.
    #[test]
    fn a_reverse_lookup_needs_a_ptr_record() {
        let q = Query {
            reverse: true,
            subject: "10.10.126.208".to_string(),
            ..query(Expect::Ptr)
        };
        let header = ";; ->>HEADER<<- opcode: QUERY, status: NOERROR, id: 1\n;; ANSWER SECTION:\n";
        let cname = "208.126.10.10.in-addr.arpa. 300 IN CNAME 208.0-25.126.10.10.in-addr.arpa.\n";
        let ptr = "208.0-25.126.10.10.in-addr.arpa. 300 IN PTR api.site1.dc1.example.net.\n";
        assert_eq!(
            judge(&q, &parse_dig(&format!("{header}{cname}"))),
            Verdict::Warn("answers 208.0-25.126.10.10.in-addr.arpa but no PTR record".to_string())
        );
        assert_eq!(
            judge(&q, &parse_dig(&format!("{header}{cname}{ptr}"))),
            Verdict::Ok("208.0-25.126.10.10.in-addr.arpa, api.site1.dc1.example.net".to_string())
        );
    }
}
