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

//! `fabric.uplinks.lldp`: each site controller's uplinks are up and see the ToR the cabling plan
//! names.
//!
//! Read in the OS of the control-plane DPU over `dpuSsh` (the controller itself over SSH to its
//! `hostName` with no DPU): `lldpcli show neighbors -f json0` and `ip -j link show dev <port>` for
//! each uplink. `json0` is the form with one shape: `-f json` prints `interface` as an object
//! when one interface has a neighbour and as a list when several do. The port names are the
//! ones `siteControllers[].uplinks` lists, and `p0` and `p1` for a DPU whose list is absent.

use eyre::eyre;
use serde_json::Value;

use super::frr::{self, Sections};
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::{SiteController, SiteDef};

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    check(ctx.sd, control_plane_dpu, &probe::shared())
}

/// An uplink to read: the local port and, when the site definition states them, the ToR's LLDP
/// system name and its port.
#[derive(Debug, Clone, PartialEq)]
struct Port {
    name: String,
    tor: Option<String>,
    tor_port: Option<String>,
}

/// The uplinks of `sc` and whether the site definition states them. A DPU has p0 and p1 whether
/// or not they are stated; a host's port names are not known, so without them it has none.
fn ports(sc: &SiteController, control_plane_dpu: bool) -> eyre::Result<Option<(Vec<Port>, bool)>> {
    match &sc.uplinks {
        Some(list) if !list.is_empty() => {
            let mut out = Vec::new();
            for u in list {
                // The name reaches a shell: only an interface name does.
                if u.port.is_empty()
                    || !u
                        .port
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
                {
                    return Err(eyre!(
                        "{}: the uplink port `{}` is not an interface name",
                        sc.host_name,
                        u.port
                    ));
                }
                out.push(Port {
                    name: u.port.clone(),
                    tor: Some(u.tor.clone()),
                    tor_port: u.tor_port.clone(),
                });
            }
            Ok(Some((out, true)))
        }
        _ if control_plane_dpu => Ok(Some((
            ["p0", "p1"]
                .iter()
                .map(|p| Port {
                    name: (*p).to_string(),
                    tor: None,
                    tor_port: None,
                })
                .collect(),
            false,
        ))),
        _ => Ok(None),
    }
}

/// An LLDP neighbour of one of the machine's interfaces.
#[derive(Debug, Clone, PartialEq)]
struct Neighbour {
    interface: String,
    /// The neighbour's LLDP system name.
    system: Option<String>,
    port_id: Option<String>,
    port_descr: Option<String>,
}

/// `lldpcli show neighbors -f json0`. An error is the first line of what was not JSON (a refused
/// `sudo`, no `lldpcli`, no daemon).
fn parse_neighbours(text: &str) -> Result<Vec<Neighbour>, String> {
    let value: Value = serde_json::from_str(text.trim()).map_err(|_| {
        // `sudo` on a machine that cannot resolve its own hostname prints a warning before it runs
        // the command; the reason is the line after it, not the warning.
        let reason = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("sudo: unable to resolve host"))
            .unwrap_or("no output");
        if reason.contains("command not found") {
            format!("{reason} (install `lldpd` there and start it)")
        } else {
            reason.to_string()
        }
    })?;
    let first = |v: Option<&Value>, key: &str| -> Option<String> {
        v?.get(0)?
            .get(key)?
            .get(0)?
            .get("value")?
            .as_str()
            .map(str::to_string)
    };
    Ok(value
        .pointer("/lldp/0/interface")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|i| {
            Some(Neighbour {
                interface: i.get("name")?.as_str()?.to_string(),
                system: first(i.get("chassis"), "name"),
                port_id: first(i.get("port"), "id"),
                port_descr: first(i.get("port"), "descr"),
            })
        })
        .collect())
}

/// What `ip -j link show dev <port>` said of an uplink.
#[derive(Debug, PartialEq)]
enum Link {
    Up,
    /// Its operational state, as iproute2 prints it.
    Down(String),
    /// The reason `ip` gave: no such device, no `ip`.
    Missing(String),
}

fn parse_link(text: &str) -> Link {
    let state = serde_json::from_str::<Value>(text.trim())
        .ok()
        .and_then(|v| v.get(0)?.get("operstate")?.as_str().map(str::to_string));
    match state {
        // A device that reports no state of its own (a virtual one) is up when it is not down.
        Some(s) if s == "UP" || s == "UNKNOWN" => Link::Up,
        Some(s) => Link::Down(s),
        None => Link::Missing(
            text.lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("no output")
                .trim()
                .to_string(),
        ),
    }
}

/// The names agree ignoring case and a domain suffix on either (`dc1-tor-01` is
/// `dc1-tor-01.example.net`).
fn same_system(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    a == b
        || a.strip_prefix(&b).is_some_and(|r| r.starts_with('.'))
        || b.strip_prefix(&a).is_some_and(|r| r.starts_with('.'))
}

/// The script a machine runs, for `ports`.
fn script(ports: &[Port]) -> String {
    // The JSON is the stdout alone: `sudo`'s hostname warning is on stderr and must not precede
    // it. When the command fails, its stderr (a refused `sudo`, no `lldpcli`) is the section.
    let mut s = String::from(
        "e=$(mktemp)\n\
         echo '@@nico-pre:lldp@@'\n\
         out=$(sudo lldpcli show neighbors -f json0 2>\"$e\"); st=$?\n\
         if [ \"$st\" = 0 ]; then printf '%s\\n' \"$out\"; else cat \"$e\"; printf '%s\\n' \"$out\"; fi\n\
         rm -f \"$e\"\n",
    );
    for p in ports {
        s.push_str(&format!(
            "echo '@@nico-pre:link:{0}@@'\nip -j link show dev {0} 2>&1\n",
            p.name
        ));
    }
    s
}

/// What is wrong with one machine's uplinks, or what held: each uplink's link is up, has a
/// neighbour, and the neighbour is the ToR and port the site definition names.
fn judge(
    ports: &[Port],
    neighbours: &[Neighbour],
    links: &[(String, Link)],
) -> Result<String, Vec<String>> {
    let mut problems = Vec::new();
    let mut held = Vec::new();
    for p in ports {
        match links.iter().find(|(n, _)| n == &p.name).map(|(_, l)| l) {
            Some(Link::Up) => {}
            Some(Link::Down(state)) => {
                problems.push(format!("{}: the link is {state}", p.name));
                continue;
            }
            Some(Link::Missing(why)) => {
                problems.push(format!("{}: {why}", p.name));
                continue;
            }
            None => {
                problems.push(format!("{}: its link state was not read", p.name));
                continue;
            }
        }
        let seen: Vec<&Neighbour> = neighbours
            .iter()
            .filter(|n| n.interface == p.name)
            .collect();
        if seen.is_empty() {
            problems.push(format!(
                "{}: the link is up but LLDP shows no neighbour",
                p.name
            ));
            continue;
        }
        let describe = |n: &Neighbour| {
            format!(
                "{}{}",
                n.system.as_deref().unwrap_or("an unnamed switch"),
                n.port_id
                    .as_deref()
                    .map_or(String::new(), |id| format!(" {id}"))
            )
        };
        let tor_ok = |n: &Neighbour| match (&p.tor, &n.system) {
            (Some(want), Some(got)) => same_system(want, got),
            (Some(_), None) => false,
            (None, _) => true,
        };
        let port_ok = |n: &Neighbour| match &p.tor_port {
            Some(want) => [&n.port_id, &n.port_descr]
                .iter()
                .any(|v| v.as_deref().is_some_and(|v| v.eq_ignore_ascii_case(want))),
            None => true,
        };
        let on_tor: Vec<&Neighbour> = seen.iter().copied().filter(|n| tor_ok(n)).collect();
        let Some(first) = on_tor.first() else {
            problems.push(format!(
                "{}: the neighbour is {}, the site definition says {}",
                p.name,
                seen.iter()
                    .map(|n| describe(n))
                    .collect::<Vec<_>>()
                    .join(", "),
                p.tor.as_deref().unwrap_or_default()
            ));
            continue;
        };
        let Some(on_port) = on_tor.iter().copied().find(|n| port_ok(n)) else {
            problems.push(format!(
                "{}: the neighbour's port is {}, the site definition says {}",
                p.name,
                first.port_id.as_deref().unwrap_or("not given"),
                p.tor_port.as_deref().unwrap_or_default()
            ));
            continue;
        };
        held.push(format!("{} -> {}", p.name, describe(on_port)));
    }
    if problems.is_empty() {
        Ok(held.join(", "))
    } else {
        Err(problems)
    }
}

fn check(sd: &SiteDef, control_plane_dpu: bool, runner: &Runner) -> eyre::Result<Outcome> {
    let (mut fails, mut warns, mut unreached, mut held, mut deferred) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for sc in &sd.hosts.site_controllers {
        let target = if control_plane_dpu {
            match frr::ssh_target(sc) {
                Some(t) => t,
                None => {
                    deferred.push(format!("the DPU of {} (no dpuSsh)", sc.host_name));
                    continue;
                }
            }
        } else {
            Target::Ssh(sc.host_name.clone())
        };
        let Some((ports, stated)) = ports(sc, control_plane_dpu)? else {
            deferred.push(format!(
                "the uplinks of {} (not stated, and the host's port names are not known)",
                sc.host_name
            ));
            continue;
        };
        let read = frr::read(runner, &target, &script(&ports)).and_then(|s: Sections| {
            let neighbours = parse_neighbours(s.get("lldp").unwrap_or_default())?;
            let links = ports
                .iter()
                .map(|p| {
                    (
                        p.name.clone(),
                        parse_link(s.get(&format!("link:{}", p.name)).unwrap_or_default()),
                    )
                })
                .collect::<Vec<_>>();
            Ok((neighbours, links))
        });
        match read {
            Err(e) => unreached.push(format!("{}: {e}", sc.host_name)),
            Ok((neighbours, links)) => match judge(&ports, &neighbours, &links) {
                Ok(text) => {
                    held.push(format!("{}: {text}", sc.host_name));
                    if !stated {
                        warns.push(format!(
                            "{}: `uplinks` is not stated, so the neighbours were counted, not compared with the cabling plan",
                            sc.host_name
                        ));
                    } else if ports.len() == 1 {
                        warns.push(format!(
                            "{}: one uplink only ({}): no path survives its loss",
                            sc.host_name, ports[0].name
                        ));
                    }
                }
                Err(p) => fails.push(format!("{}: {}", sc.host_name, p.join("; "))),
            },
        }
    }
    let note = frr::deferred_note(&deferred);
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{}{note}", fails.join("; ")),
            fix: "the cabling, or LLDP on the ToR port, or the uplinks the site definition lists"
                .to_string(),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!(
            "could not read the uplinks of {}",
            unreached.join("; ")
        ));
    }
    if held.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no uplink could be read{}",
            if deferred.is_empty() {
                String::new()
            } else {
                format!("; deferred: {}", deferred.join(", "))
            }
        )));
    }
    if !warns.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{}{note}", warns.join("; ")),
            fix: "state `uplinks` (port, tor, torPort) for each site controller, and cable a \
                  second uplink to a second ToR"
                .to_string(),
        });
    }
    Ok(Outcome::Pass(format!("{}{note}", held.join("; "))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::fabric::frr::fixture_section;
    use crate::fixture::Example;

    /// What lldpd 1.0.16 and iproute2 printed with two daemons across a veth pair: a ToR named
    /// `dc1-tor-01` with `ifname` port ids on `p0` and `p1`, and the link states.
    const REAL: &str = include_str!("fixtures/lldpd-linux.txt");

    fn real(heading: &str) -> String {
        fixture_section(REAL, heading)
    }

    fn two_uplinks() -> String {
        real("lldpcli show neighbors -f json0: two uplinks")
    }

    fn port(name: &str, tor: Option<&str>, tor_port: Option<&str>) -> Port {
        Port {
            name: name.to_string(),
            tor: tor.map(str::to_string),
            tor_port: tor_port.map(str::to_string),
        }
    }

    fn up() -> Vec<(String, Link)> {
        vec![("p0".to_string(), Link::Up), ("p1".to_string(), Link::Up)]
    }

    #[test]
    fn real_lldpd_output_is_read_by_interface() {
        let n = parse_neighbours(&two_uplinks()).unwrap();
        assert_eq!(
            n,
            [
                Neighbour {
                    interface: "p0".to_string(),
                    system: Some("dc1-tor-01".to_string()),
                    port_id: Some("Ethernet1_1".to_string()),
                    port_descr: Some("Ethernet1_1".to_string()),
                },
                Neighbour {
                    interface: "p1".to_string(),
                    system: Some("dc1-tor-01".to_string()),
                    port_id: Some("Ethernet1_2".to_string()),
                    port_descr: Some("Ethernet1_2".to_string()),
                },
            ]
        );
        // No neighbour at all is `{"lldp":[{}]}`: an empty list, not an error.
        assert_eq!(
            parse_neighbours(&real("lldpcli show neighbors -f json0: no neighbour")).unwrap(),
            []
        );
        assert_eq!(
            parse_neighbours("sudo: a password is required\n").unwrap_err(),
            "sudo: a password is required"
        );
    }

    #[test]
    fn real_iproute2_output_says_whether_a_link_is_up() {
        assert_eq!(parse_link(&real("ip -j link show dev eth0")), Link::Up);
        assert_eq!(
            parse_link(&real("ip -j link show dev np0")),
            Link::Down("DOWN".to_string())
        );
        assert_eq!(
            parse_link(&real("ip -j link show dev p9")),
            Link::Missing("Device \"p9\" does not exist.".to_string())
        );
        assert_eq!(
            parse_link(r#"[{"ifname":"p0","operstate":"UNKNOWN"}]"#),
            Link::Up
        );
        assert!(same_system("DC1-TOR-01.example.net", "dc1-tor-01"));
        assert!(!same_system("dc1-tor-01", "dc1-tor-010"));
    }

    /// The judge over each way an uplink can differ from the plan, on the real neighbours: both
    /// match and are named; a link that is down, a neighbour that is not there, a different ToR
    /// or port are each said; and with no ToR stated any neighbour counts.
    #[test]
    fn the_uplinks_are_judged_against_the_plan() {
        let n = parse_neighbours(&two_uplinks()).unwrap();
        let planned = vec![
            port("p0", Some("dc1-tor-01"), Some("Ethernet1_1")),
            port("p1", Some("dc1-tor-01.example.net"), Some("ethernet1_2")),
        ];
        assert_eq!(
            judge(&planned, &n, &up()),
            Ok("p0 -> dc1-tor-01 Ethernet1_1, p1 -> dc1-tor-01 Ethernet1_2".to_string())
        );
        let named = |tor, tor_port| vec![port("p0", tor, tor_port), port("p1", None, None)];
        let cases = [
            (
                "another ToR",
                judge(&named(Some("dc1-tor-02"), None), &n, &up()),
                "p0: the neighbour is dc1-tor-01 Ethernet1_1, the site definition says dc1-tor-02",
            ),
            (
                "another port",
                judge(&named(Some("dc1-tor-01"), Some("Ethernet1/9")), &n, &up()),
                "p0: the neighbour's port is Ethernet1_1, the site definition says Ethernet1/9",
            ),
            (
                "a link that is down",
                judge(
                    &planned,
                    &n,
                    &[
                        ("p0".to_string(), Link::Up),
                        ("p1".to_string(), Link::Down("DOWN".to_string())),
                    ],
                ),
                "p1: the link is DOWN",
            ),
            (
                "a neighbour that is gone",
                judge(&planned, &n[..1], &up()),
                "p1: the link is up but LLDP shows no neighbour",
            ),
            (
                "a device that is not there",
                judge(
                    &planned,
                    &n,
                    &[
                        ("p0".to_string(), Link::Up),
                        (
                            "p1".to_string(),
                            Link::Missing("Device \"p1\" does not exist.".to_string()),
                        ),
                    ],
                ),
                "p1: Device \"p1\" does not exist.",
            ),
        ];
        for (name, got, want) in cases {
            let problems = got.unwrap_err();
            assert!(problems.iter().any(|p| p == want), "{name}: {problems:?}");
        }
        assert_eq!(
            judge(&[port("p0", None, None), port("p1", None, None)], &n, &up()),
            Ok("p0 -> dc1-tor-01 Ethernet1_1, p1 -> dc1-tor-01 Ethernet1_2".to_string())
        );
    }

    /// The example with every controller's uplinks as the capture shows them: both ports on
    /// `dc1-tor-01`, ports `Ethernet1_1` and `Ethernet1_2`.
    fn matching_example() -> Example {
        let example = Example::new();
        for n in 1..=3 {
            example.splice(
                "site-def.yaml",
                &format!("{{ port: p0, tor: dc1-tor-01, torPort: Ethernet1/{n} }}"),
                "{ port: p0, tor: dc1-tor-01, torPort: Ethernet1_1 }",
            );
            example.splice(
                "site-def.yaml",
                &format!("{{ port: p1, tor: dc1-tor-02, torPort: Ethernet1/{n} }}"),
                "{ port: p1, tor: dc1-tor-01, torPort: Ethernet1_2 }",
            );
        }
        example
    }

    /// A stand-in `ssh` for every machine: the neighbours `lldp` and the link of `p0` and `p1`.
    fn site(dir: &std::path::Path, lldp: &str, link: &str) -> Runner {
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!(
                "echo '@@nico-pre:lldp@@'\ncat <<'NICO_EOF'\n{lldp}\nNICO_EOF\n\
                 for p in p0 p1; do echo \"@@nico-pre:link:$p@@\"; echo '{link}'; done\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    const UP: &str = r#"[{"ifname":"p0","operstate":"UP"}]"#;

    /// The whole check: the matching site passes; the example as it is (the ToRs differ per
    /// port) fails naming what the capture does not show; a link that is down is named; and a
    /// refused `sudo` is an error carrying its message.
    #[test]
    fn the_check_reads_every_controller() {
        let example = matching_example();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome =
                probe::with_test_runner(site(dir.path(), &two_uplinks(), UP), || run(ctx).unwrap());
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with(
                    "sc1: p0 -> dc1-tor-01 Ethernet1_1, p1 -> dc1-tor-01 Ethernet1_2; sc2:"
                ),
                "{text}"
            );
            let down = r#"[{"ifname":"p0","operstate":"DOWN"}]"#;
            let outcome = check(ctx.sd, true, &site(dir.path(), &two_uplinks(), down)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("sc1: p0: the link is DOWN; p1: the link is DOWN"),
                "{observed}"
            );

            let broken = dir.path().join("broken");
            std::fs::create_dir(&broken).unwrap();
            let err = check(
                ctx.sd,
                true,
                &site(&broken, "sudo: a password is required", UP),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("sc1: sudo: a password is required"), "{err}");
        });
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, true, &site(dir.path(), &two_uplinks(), UP)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("p1: the neighbour is dc1-tor-01 Ethernet1_2, the site definition says dc1-tor-02")
                    && observed.contains("p0: the neighbour's port is Ethernet1_1, the site definition says Ethernet1/1"),
                "{observed}"
            );
        });
    }

    /// One listed uplink and no list are warnings (the second is what the DPU has anyway); with
    /// no DPU the controller is read by its host name, and without a list its ports are
    /// unknown, so it is deferred; a port name that is not an interface name is an error.
    #[test]
    fn single_and_unstated_uplinks_warn_and_a_host_without_a_list_is_deferred() {
        let example = matching_example();
        example.splice(
            "site-def.yaml",
            "{ port: p1, tor: dc1-tor-01, torPort: Ethernet1_2 }]",
            "]",
        );
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, true, &site(dir.path(), &two_uplinks(), UP)).unwrap();
            let Outcome::Warn { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("sc1: one uplink only (p0): no path survives its loss"),
                "{observed}"
            );
        });
        let example = matching_example();
        example.splice(
            "site-def.yaml",
            "uplinks: [{ port: p0, tor: dc1-tor-01, torPort: Ethernet1_1 }, { port: p1, tor: dc1-tor-01, torPort: Ethernet1_2 }] }  # optional; what LLDP should report",
            "}",
        );
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, true, &site(dir.path(), &two_uplinks(), UP)).unwrap();
            let Outcome::Warn { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("sc1: `uplinks` is not stated, so the neighbours were counted"),
                "{observed}"
            );
            // With no DPU the unstated list cannot be defaulted: deferred, and the others pass.
            let outcome = check(ctx.sd, false, &site(dir.path(), &two_uplinks(), UP)).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with("sc2:")
                    && text.ends_with("; deferred: the uplinks of sc1 (not stated, and the host's port names are not known)"),
                "{text}"
            );
        });
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "{ port: p0, tor: dc1-tor-01, torPort: Ethernet1/1 }",
            "{ port: 'p0; reboot', tor: x }",
        );
        example.with_ctx(|ctx| {
            let err = check(ctx.sd, true, &Runner::default())
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("`p0; reboot` is not an interface name"),
                "{err}"
            );
        });
    }

    /// The reason is the line `sudo` prints about the command, not its warning about a hostname
    /// it cannot resolve; a missing `lldpcli` says what to install.
    #[test]
    fn the_reason_skips_the_sudo_hostname_warning() {
        assert_eq!(
            parse_neighbours(
                "sudo: unable to resolve host dpu3: Temporary failure in name resolution\n\
                 sudo: lldpcli: command not found\n"
            )
            .unwrap_err(),
            "sudo: lldpcli: command not found (install `lldpd` there and start it)"
        );
        assert_eq!(
            parse_neighbours(
                "sudo: unable to resolve host dpu3: Temporary failure in name resolution\n\
                 sudo: a password is required\n"
            )
            .unwrap_err(),
            "sudo: a password is required"
        );
        // Only the warning: there is no other reason to give.
        assert_eq!(
            parse_neighbours("sudo: unable to resolve host dpu3: Name or service not known\n")
                .unwrap_err(),
            "no output"
        );
    }
}
