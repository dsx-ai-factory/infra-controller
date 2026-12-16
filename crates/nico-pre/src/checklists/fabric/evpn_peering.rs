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

//! `fabric.evpn.peering`: the EVPN overlay peering the site decided on works from the
//! control-plane DPUs.
//!
//! With `ToR peering` each DPU's EVPN session to each ToR (the same `p0_if` and `p1_if` peers as
//! the IPv4 sessions) is Established and has received EVPN routes: the DPU's L3 VNI carries type 5
//! routes, and FRR's count of the prefixes received from a peer covers every EVPN route type.
//!
//! With `Route servers` the control-plane DPUs do not peer with them (the startup configuration
//! has no route server; NICo configures the managed DPUs, after it is installed), so the check
//! proves what can be proved before: the TOML lists at least two distinct route servers, and each one
//! accepts a TCP connection on the BGP port from the DPU's own network position, inside the HBN
//! container. A route server that does not answer there will not answer a managed DPU either.

use std::net::IpAddr;

use eyre::eyre;

use super::frr::{self, Summary};
use crate::collaterals;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner};
use crate::sitedef::SiteDef;

/// What the site decided, and what it needs.
enum Peering {
    Tor,
    RouteServers(Vec<IpAddr>),
}

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    // The Core TOML is read only for a site with a control-plane DPU the tool can reach: without
    // one the check skips, and a TOML that is not there must not turn that skip into an error.
    let reachable = !frr::dpus(ctx.sd).read.is_empty();
    let peering = if control_plane_dpu
        && reachable
        && frr::decided(ctx, "evpn-overlay-peering", "Route servers")?
    {
        Peering::RouteServers(route_servers(ctx)?)
    } else {
        Peering::Tor
    };
    check(ctx.sd, control_plane_dpu, &peering, &probe::shared())
}

/// The distinct addresses of `route_servers` in the NICo TOML; an entry that is not an address is an error,
/// since the check would otherwise probe nothing for it.
fn route_servers(ctx: &Ctx) -> eyre::Result<Vec<IpAddr>> {
    let (path, table) = collaterals::core_toml(ctx)?;
    let Some(list) = table.get("route_servers") else {
        return Ok(Vec::new());
    };
    let Some(list) = list.as_array() else {
        return Err(eyre!("{}: route_servers is not a list", path.display()));
    };
    let mut servers: Vec<IpAddr> = Vec::new();
    for v in list {
        let address = v
            .as_str()
            .and_then(|s| s.parse::<IpAddr>().ok())
            .ok_or_else(|| {
                eyre!(
                    "{}: route_servers holds {v}, not an address",
                    path.display()
                )
            })?;
        // An address listed twice is one route server, and is probed and counted once.
        if !servers.contains(&address) {
            servers.push(address);
        }
    }
    Ok(servers)
}

/// What is wrong with the EVPN sessions of one DPU, or what held.
fn judge_tor(summary: &Summary, uplinks: &[String]) -> Result<String, Vec<String>> {
    let mut problems = Vec::new();
    let mut held = Vec::new();
    for name in uplinks {
        let Some(peer) = summary.afi("l2VpnEvpn").iter().find(|p| &p.name == name) else {
            problems.push(format!("{name}: no EVPN session is configured"));
            continue;
        };
        if !peer.established() {
            problems.push(format!(
                "{name}: the EVPN session is {}, not Established",
                peer.state
            ));
        } else if peer.received == 0 {
            problems.push(format!(
                "{name}: the EVPN session is Established but no EVPN routes are received from the ToR"
            ));
        } else {
            held.push(format!("{name} ({} routes received)", peer.received));
        }
    }
    if problems.is_empty() {
        Ok(format!("EVPN sessions Established: {}", held.join(", ")))
    } else {
        Err(problems)
    }
}

/// The command a DPU runs in the HBN container: one TCP connect to the BGP port per route
/// server, from the container's own network position. The addresses are parsed, so nothing but
/// an address reaches the shell.
fn probe_command(servers: &[IpAddr]) -> String {
    let list: Vec<String> = servers.iter().map(IpAddr::to_string).collect();
    format!(
        "sh -c 'command -v timeout >/dev/null 2>&1 && command -v bash >/dev/null 2>&1 || {{ echo \"no probe tool: timeout and bash are needed\"; exit 127; }}; for a in {}; do if timeout 3 bash -c \"exec 3<>/dev/tcp/$a/179\" 2>/dev/null; then echo \"$a open\"; else echo \"$a closed\"; fi; done'",
        list.join(" ")
    )
}

/// The route servers that did not accept a connection, by what the DPU printed; one the output
/// does not mention counts as not answering.
fn closed(output: &str, servers: &[IpAddr]) -> Vec<IpAddr> {
    servers
        .iter()
        .filter(|s| {
            !output
                .lines()
                .any(|l| l.trim() == format!("{s} open").as_str())
        })
        .copied()
        .collect()
}

fn check(
    sd: &SiteDef,
    control_plane_dpu: bool,
    peering: &Peering,
    runner: &Runner,
) -> eyre::Result<Outcome> {
    if !control_plane_dpu {
        return Ok(Outcome::Skip(
            "no DPU: the control-plane DPUs are what this check reads".to_string(),
        ));
    }
    // Whether the probe can run comes first: with no DPU to read there is nothing to count the
    // route servers for.
    let dpus = frr::dpus(sd);
    if dpus.read.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no site controller states dpuSsh{}",
            frr::deferred_note(&dpus.deferred)
        )));
    }
    if let Peering::RouteServers(servers) = peering
        && servers.len() < 2
    {
        return Ok(Outcome::Fail {
            observed: format!(
                "the decision is Route servers but the TOML's route_servers lists {}",
                match servers.len() {
                    0 => "none".to_string(),
                    n => format!("{n} distinct address(es)"),
                }
            ),
            fix: "list at least two distinct route servers in `route_servers` of the NICo TOML"
                .to_string(),
        });
    }
    let (mut fails, mut unreached, mut held) = (Vec::new(), Vec::new(), Vec::new());
    for dpu in &dpus.read {
        let sc = dpu.controller;
        match peering {
            Peering::Tor => {
                let summary = frr::read_hbn(
                    runner,
                    &dpu.target,
                    &[("summary", "vtysh -c 'show bgp summary json'")],
                )
                .and_then(|s| frr::parse_summary(s.get("summary").unwrap_or_default()));
                match summary {
                    Err(e) => unreached.push(format!("the DPU of {}: {e}", sc.host_name)),
                    Ok(summary) => match judge_tor(&summary, &frr::uplink_peers(sc)) {
                        Ok(text) => held.push(format!("{}: {text}", sc.host_name)),
                        Err(p) => fails.push(format!("{}: {}", sc.host_name, p.join("; "))),
                    },
                }
            }
            Peering::RouteServers(servers) => {
                let command = probe_command(servers);
                // The probe tries the servers one after the other, three seconds each at most.
                let probe_runner = runner.clone().with_timeout(runner.timeout().max(
                    std::time::Duration::from_secs(30 + 4 * servers.len() as u64),
                ));
                match frr::read_hbn(&probe_runner, &dpu.target, &[("route-servers", &command)]) {
                    Err(e) => unreached.push(format!("the DPU of {}: {e}", sc.host_name)),
                    Ok(out) => {
                        // A probe that did not run is no evidence of a refused connection.
                        let printed = out.get("route-servers").unwrap_or_default();
                        let unanswered: Vec<String> = servers
                            .iter()
                            .filter(|s| {
                                !printed.lines().any(|l| {
                                    let l = l.trim();
                                    l == format!("{s} open") || l == format!("{s} closed")
                                })
                            })
                            .map(IpAddr::to_string)
                            .collect();
                        if !unanswered.is_empty() {
                            unreached.push(format!(
                                "the DPU of {}: the probe printed no result for {}",
                                sc.host_name,
                                unanswered.join(", ")
                            ));
                            continue;
                        }
                        let shut = closed(printed, servers);
                        if shut.is_empty() {
                            held.push(format!(
                                "{}: {} route servers accept TCP 179",
                                sc.host_name,
                                servers.len()
                            ));
                        } else {
                            fails.push(format!(
                                "{}: no answer on TCP 179 from {}",
                                sc.host_name,
                                shut.iter()
                                    .map(IpAddr::to_string)
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ));
                        }
                    }
                }
            }
        }
    }
    let note = frr::deferred_note(&dpus.deferred);
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{}{note}", fails.join("; ")),
            fix: match peering {
                Peering::Tor => "the ToR's EVPN address family toward the DPU's ports (activate \
                                 l2vpn evpn on the neighbour and advertise the overlay routes)"
                    .to_string(),
                Peering::RouteServers(_) => "the route servers' reachability from the DPU's \
                                             network (routing, firewalls) and their BGP listener"
                    .to_string(),
            },
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!(
            "could not read the EVPN peering of {}",
            unreached.join("; ")
        ));
    }
    Ok(Outcome::Pass(format!("{}{note}", held.join("; "))))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::checklists::fabric::frr::{real, summary_with_peers};
    use crate::fixture::Example;

    fn uplinks() -> Vec<String> {
        vec!["p0_if".to_string(), "p1_if".to_string()]
    }

    fn summary(heading: &str) -> Summary {
        frr::parse_summary(&summary_with_peers(&real(heading), &["p0_if", "p1_if"])).unwrap()
    }

    /// Real FRR output: both EVPN sessions Established with routes received pass; a session
    /// stuck in `Connect` is named; an Established one that received nothing is named apart,
    /// since the ToR is up but not advertising; and a peer with no EVPN family fails.
    #[test]
    fn tor_peering_is_judged_by_state_and_routes_received() {
        // The capture's EVPN peer received no routes: Established, nothing to learn.
        assert_eq!(
            judge_tor(&summary("summary: unnumbered"), &uplinks()).unwrap_err(),
            [
                "p0_if: the EVPN session is Established but no EVPN routes are received from the ToR",
                "p1_if: the EVPN session is Established but no EVPN routes are received from the ToR"
            ]
        );
        let with_routes = |state: &str, received: u64| {
            let peer =
                json!({ "remoteAs": 65034, "localAs": 1, "state": state, "pfxRcd": received });
            frr::parse_summary(
                &json!({ "l2VpnEvpn": { "peers": { "p0_if": peer, "p1_if": peer } } }).to_string(),
            )
            .unwrap()
        };
        assert_eq!(
            judge_tor(&with_routes("Established", 12), &uplinks()),
            Ok(
                "EVPN sessions Established: p0_if (12 routes received), p1_if (12 routes received)"
                    .to_string()
            )
        );
        assert_eq!(
            judge_tor(&summary("summary: a password that differs"), &uplinks()).unwrap_err()[0],
            "p0_if: the EVPN session is Connect, not Established"
        );
        // A DPU whose FRR has only the IPv4 family for its peers.
        let v4_only =
            frr::parse_summary(&json!({ "ipv4Unicast": { "peers": {} } }).to_string()).unwrap();
        assert_eq!(
            judge_tor(&v4_only, &uplinks()).unwrap_err(),
            [
                "p0_if: no EVPN session is configured",
                "p1_if: no EVPN session is configured"
            ]
        );
    }

    #[test]
    fn the_route_server_probe_names_the_ones_that_do_not_answer() {
        let servers: Vec<IpAddr> = vec!["10.20.0.1".parse().unwrap(), "10.20.0.2".parse().unwrap()];
        let command = probe_command(&servers);
        assert!(
            command.starts_with("sh -c 'command -v timeout")
                && command.contains("for a in 10.20.0.1 10.20.0.2; do ")
                && command.contains("/dev/tcp/$a/179"),
            "{command}"
        );
        // Without `timeout` and `bash` the probe says so and exits 127, and prints no `closed`: no
        // connection was tried.
        let bin = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/bin/sh", bin.path().join("sh")).unwrap();
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&command)
            .env("PATH", bin.path())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(127));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("no probe tool") && !text.contains("closed"),
            "{text}"
        );
        assert!(closed("10.20.0.1 open\n10.20.0.2 open\n", &servers).is_empty());
        assert_eq!(
            closed("10.20.0.1 open\n10.20.0.2 closed\n", &servers),
            [servers[1]]
        );
        // A server the output does not mention did not answer; `10.20.0.10` is not `10.20.0.1`.
        assert_eq!(closed("10.20.0.10 open\n", &servers), servers);
    }

    /// A stand-in `ssh`: every DPU answers with `section` under `label`.
    fn site(dir: &std::path::Path, label: &str, body: &str) -> Runner {
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!(
                "echo '@@nico-pre:{label}@@'\ncat <<'NICO_EOF'\n{body}\nNICO_EOF\nprintf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The whole check with `ToR peering` over the example: sessions with routes pass all three
    /// DPUs, sessions without fail naming each, and `run` follows the decision (the example
    /// decides ToR peering).
    #[test]
    fn the_check_reads_the_tor_sessions_of_every_dpu() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let peer =
                json!({ "remoteAs": 65034, "localAs": 1, "state": "Established", "pfxRcd": 3 });
            let up =
                json!({ "l2VpnEvpn": { "peers": { "p0_if": peer, "p1_if": peer } } }).to_string();
            let outcome =
                probe::with_test_runner(site(dir.path(), "summary", &up), || run(ctx).unwrap());
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with("sc1: EVPN sessions Established: p0_if (3 routes received)")
                    && text.contains("; sc3: EVPN"),
                "{text}"
            );
            let idle = summary_with_peers(&real("summary: the leaf gone"), &["p0_if", "p1_if"]);
            let outcome = check(
                ctx.sd,
                true,
                &Peering::Tor,
                &site(dir.path(), "summary", &idle),
            )
            .unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("sc2: p0_if: the EVPN session is Active, not Established"),
                "{observed}"
            );
            assert!(matches!(
                check(ctx.sd, false, &Peering::Tor, &Runner::default()).unwrap(),
                Outcome::Skip(w) if w.contains("no DPU")
            ));
        });
    }

    /// With `Route servers`: fewer than two in the TOML fails without reading a DPU; each DPU
    /// reaching both passes; one that cannot reach one fails naming it; and a TOML entry that is
    /// not an address is an error.
    #[test]
    fn route_servers_are_counted_and_probed_from_each_dpu() {
        let example = Example::new();
        example.splice(
            "helm-prereqs/values/nico-core.yaml",
            "enable_route_servers = false",
            "enable_route_servers = true",
        );
        example.with_ctx(|ctx| {
            let outcome = probe::with_test_runner(Runner::default(), || run(ctx).unwrap());
            assert!(
                matches!(&outcome, Outcome::Fail { observed, .. } if observed.contains("route_servers lists none")),
                "{outcome:?}"
            );
        });
        // The same address twice is one route server.
        example.splice(
            "helm-prereqs/values/nico-core.yaml",
            "route_servers = []",
            "route_servers = [\"10.20.0.1\", \"10.20.0.1\"]",
        );
        example.with_ctx(|ctx| {
            let outcome = probe::with_test_runner(Runner::default(), || run(ctx).unwrap());
            assert!(
                matches!(&outcome, Outcome::Fail { observed, .. } if observed.contains("route_servers lists 1 distinct address(es)")),
                "{outcome:?}"
            );
        });
        example.splice(
            "helm-prereqs/values/nico-core.yaml",
            "route_servers = [\"10.20.0.1\", \"10.20.0.1\"]",
            "route_servers = [\"10.20.0.1\", \"10.20.0.2\"]",
        );
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = probe::with_test_runner(
                site(
                    dir.path(),
                    "route-servers",
                    "10.20.0.1 open\n10.20.0.2 open",
                ),
                || run(ctx).unwrap(),
            );
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with("sc1: 2 route servers accept TCP 179"),
                "{text}"
            );
            let outcome = probe::with_test_runner(
                site(
                    dir.path(),
                    "route-servers",
                    "10.20.0.1 open\n10.20.0.2 closed",
                ),
                || run(ctx).unwrap(),
            );
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.starts_with("sc1: no answer on TCP 179 from 10.20.0.2"),
                "{observed}"
            );
        });
        example.splice(
            "helm-prereqs/values/nico-core.yaml",
            "route_servers = [\"10.20.0.1\", \"10.20.0.2\"]",
            "route_servers = [\"10.20.0.1\", \"rs.example.com\"]",
        );
        example.with_ctx(|ctx| {
            let err = run(ctx).unwrap_err().to_string();
            assert!(err.contains("rs.example.com"), "{err}");
        });
    }

    /// With no `dpuSsh` the check skips before it counts the route servers, and a probe that did
    /// not run, or printed nothing for a server, is an error and not a refused connection.
    #[test]
    fn a_probe_that_did_not_run_is_not_a_refused_connection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ssh");
        probe::write_script(
            &path,
            "echo '@@nico-pre:route-servers@@'\n\
             echo '@@nico-pre-status@@ 1 sudo: a password is required'\n\
             printf '\\n@nico-pre-exit=0@\\n' >&2",
        );
        let runner = Runner::default().with_ssh_program(path);
        let example = Example::new();
        example.with_ctx(|ctx| {
            let two: Vec<IpAddr> = vec!["10.20.0.1".parse().unwrap(), "10.20.0.2".parse().unwrap()];
            let err = check(ctx.sd, true, &Peering::RouteServers(two.clone()), &runner)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(
                    "the command `route-servers` failed: sudo: a password is required (exit 1)"
                ),
                "{err}"
            );
            // The probe tools are missing in the container: not a refused connection.
            let no_tool = dir.path().join("ssh-notool");
            probe::write_script(
                &no_tool,
                "echo '@@nico-pre:route-servers@@'\n\
                 echo 'no probe tool: timeout and bash are needed'\n\
                 echo '@@nico-pre-status@@ 127 '\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2",
            );
            let runner = Runner::default().with_ssh_program(no_tool);
            let err = check(ctx.sd, true, &Peering::RouteServers(two.clone()), &runner)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(
                    "the command `route-servers` failed: exit 127, it printed `no probe tool"
                ),
                "{err}"
            );
            assert!(!err.contains("no answer on TCP 179"), "{err}");
            // Nothing printed for a server at all.
            let empty = dir.path().join("ssh-empty");
            probe::write_script(
                &empty,
                "echo '@@nico-pre:route-servers@@'\n\
                 echo '10.20.0.1 open'\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2",
            );
            let runner = Runner::default().with_ssh_program(empty);
            let err = check(ctx.sd, true, &Peering::RouteServers(two), &runner)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("the probe printed no result for 10.20.0.2"),
                "{err}"
            );
            // No route server listed and no dpuSsh: the skip, not the count.
            let one: Vec<IpAddr> = Vec::new();
            assert!(matches!(
                check(
                    ctx.sd,
                    true,
                    &Peering::RouteServers(one),
                    &Runner::default()
                )
                .unwrap(),
                Outcome::Fail { .. }
            ));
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
                check(ctx.sd, true, &Peering::RouteServers(Vec::new()), &Runner::default())
                    .unwrap(),
                Outcome::Skip(w) if w.contains("no site controller states dpuSsh")
            ));
        });
    }

    /// A site with no DPU skips before it needs the Core TOML: with `Route servers` decided and
    /// no TOML to read, the result is the skip and not a collateral error.
    #[test]
    fn a_site_without_a_dpu_skips_without_reading_the_toml() {
        use crate::fixture::Example;

        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "  dpu-in-the-site-controllers: BF3 DPU in DPU mode",
            "  dpu-in-the-site-controllers: no DPU\n  evpn-overlay-peering: Route servers",
        );
        example.splice(
            "site-def.yaml",
            "coreValues: ./helm-prereqs/values/nico-core.yaml",
            "coreValues: ./nowhere/nico-core.yaml",
        );
        example.with_ctx(|ctx| {
            let outcome = run(ctx).unwrap();
            assert!(
                matches!(outcome, Outcome::Skip(ref w) if w.starts_with("no DPU")),
                "{outcome:?}"
            );
        });
    }

    /// A site with DPUs but no `dpuSsh` skips before it needs the Core TOML as well: `Route servers`
    /// decided and the Core values missing is the skip, not a collateral error.
    #[test]
    fn a_site_without_dpu_ssh_skips_without_reading_the_toml() {
        use crate::fixture::Example;

        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "  dpu-in-the-site-controllers: BF3 DPU in DPU mode",
            "  dpu-in-the-site-controllers: BF3 DPU in DPU mode\n  evpn-overlay-peering: Route servers",
        );
        for ip in [55, 56, 57] {
            example.splice(
                "site-def.yaml",
                &format!("dpuSsh: {{ address: 10.10.248.{ip}, user: ubuntu }},"),
                "",
            );
        }
        example.splice(
            "site-def.yaml",
            "coreValues: ./helm-prereqs/values/nico-core.yaml",
            "coreValues: ./nowhere/nico-core.yaml",
        );
        example.with_ctx(|ctx| {
            let outcome = run(ctx).unwrap();
            assert!(
                matches!(outcome, Outcome::Skip(ref w) if w.starts_with("no site controller states dpuSsh")),
                "{outcome:?}"
            );
        });
    }
}
