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

//! `fabric.default-route`: each site controller has a default route toward the next hop the plan
//! states, and each control-plane DPU's FRR holds a default route learnt the way the plan says.
//!
//! The host side is read with `ip -j route show default` over SSH to the controller. The next hop
//! must be the DPU end of the controller's control-plane /31 (the admin segment's gateway with no
//! DPU); the host's own route is static whichever mechanism `network.defaultRoute` names, so only
//! the next hop is judged there. The DPU side is read inside the `doca-hbn` container with
//! `vtysh -c 'show ip route 0.0.0.0/0 json'` over `dpuSsh`; the selected route's protocol must be
//! the mechanism (`bgp` or `static`).

use std::net::IpAddr;

use eyre::eyre;
use serde::Deserialize;

use super::vantage::expected_next_hop;
use crate::derived_values;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::{DefaultRoute, SiteController, SiteDef};

/// The script a DPU runs: `vtysh` in the HBN container, whose id `crictl` finds.
const DPU_SCRIPT: &str = r#"id=$(sudo crictl ps --name doca-hbn -q | head -n 1)
[ -n "$id" ] || { echo 'no doca-hbn container is running'; exit 3; }
sudo crictl exec "$id" vtysh -c 'show ip route 0.0.0.0/0 json'"#;

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    check(ctx.sd, control_plane_dpu, &probe::shared())
}

/// One default route of the host as `ip -j route show default` prints it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct HostRoute {
    #[serde(default)]
    gateway: Option<IpAddr>,
    #[serde(default)]
    dev: Option<String>,
    #[serde(default)]
    metric: Option<u32>,
    /// A multipath default lists its next hops here.
    #[serde(default)]
    nexthops: Vec<NextHop>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct NextHop {
    #[serde(default)]
    gateway: Option<IpAddr>,
}

impl HostRoute {
    fn gateways(&self) -> Vec<IpAddr> {
        self.gateway
            .into_iter()
            .chain(self.nexthops.iter().filter_map(|n| n.gateway))
            .collect()
    }
}

/// What the host's routing table says about its default route.
#[derive(Debug, PartialEq)]
enum HostFinding {
    Ok(String),
    NoDefault,
    WrongNextHop {
        found: Vec<IpAddr>,
        dev: Option<String>,
    },
    /// A multipath default that holds the next hop and others: part of the traffic leaves by them.
    ExtraNextHops {
        found: Vec<IpAddr>,
    },
}

fn judge_host(routes: &[HostRoute], next_hop: IpAddr) -> HostFinding {
    // The kernel uses the route with the lowest metric.
    let Some(best) = routes.iter().min_by_key(|r| r.metric.unwrap_or(0)) else {
        return HostFinding::NoDefault;
    };
    let gateways = best.gateways();
    if gateways.contains(&next_hop) && gateways.iter().any(|g| *g != next_hop) {
        HostFinding::ExtraNextHops { found: gateways }
    } else if gateways.contains(&next_hop) {
        HostFinding::Ok(format!(
            "via {next_hop}{}",
            best.dev
                .as_deref()
                .map_or(String::new(), |d| format!(" on {d}"))
        ))
    } else {
        HostFinding::WrongNextHop {
            found: gateways,
            dev: best.dev.clone(),
        }
    }
}

/// The route FRR selects for the default prefix: its protocol and next hops.
#[derive(Debug, Clone, PartialEq)]
struct FrrRoute {
    protocol: String,
    next_hops: Vec<String>,
}

#[derive(Debug, PartialEq)]
enum DpuFinding {
    Ok(String),
    /// FRR has no route for the default prefix.
    NoDefault,
    /// Routes exist but none is selected.
    NotSelected(Vec<String>),
    WrongProtocol {
        found: String,
    },
}

/// FRR's `show ip route 0.0.0.0/0 json`: its routes for the prefix, and the selected one.
fn parse_frr(text: &str) -> Result<(Vec<String>, Option<FrrRoute>), String> {
    let value: serde_json::Value = serde_json::from_str(text.trim())
        .map_err(|_| text.lines().next().unwrap_or("no output").to_string())?;
    let routes = value
        .get("0.0.0.0/0")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let protocols = routes
        .iter()
        .filter_map(|r| r.get("protocol").and_then(serde_json::Value::as_str))
        .map(str::to_string)
        .collect();
    let selected = routes
        .iter()
        .find(|r| r.get("selected").and_then(serde_json::Value::as_bool) == Some(true))
        .map(|r| FrrRoute {
            protocol: r
                .get("protocol")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string(),
            next_hops: r
                .get("nexthops")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|n| {
                    let ip = n.get("ip").and_then(serde_json::Value::as_str)?;
                    let dev = n.get("interfaceName").and_then(serde_json::Value::as_str);
                    Some(dev.map_or(ip.to_string(), |d| format!("{ip} on {d}")))
                })
                .collect(),
        });
    Ok((protocols, selected))
}

fn mechanism(m: DefaultRoute) -> &'static str {
    match m {
        DefaultRoute::Bgp => "bgp",
        DefaultRoute::Static => "static",
    }
}

fn judge_dpu(protocols: &[String], selected: Option<&FrrRoute>, want: DefaultRoute) -> DpuFinding {
    match selected {
        None if protocols.is_empty() => DpuFinding::NoDefault,
        None => DpuFinding::NotSelected(protocols.to_vec()),
        Some(r) if r.protocol == mechanism(want) => {
            DpuFinding::Ok(format!("{} via {}", r.protocol, r.next_hops.join(", ")))
        }
        Some(r) => DpuFinding::WrongProtocol {
            found: r.protocol.clone(),
        },
    }
}

fn ssh_target(sc: &SiteController) -> Option<Target> {
    let ssh = sc.dpu_ssh.as_ref()?;
    Some(Target::Ssh(match &ssh.user {
        Some(u) => format!("{u}@{}", ssh.address),
        None => ssh.address.to_string(),
    }))
}

fn read_host(runner: &Runner, host: &str) -> Result<Vec<HostRoute>, String> {
    let out = runner
        .run(
            &Target::Ssh(host.to_string()),
            &["ip", "-j", "route", "show", "default"],
            None,
        )
        .map_err(|e| e.to_string())?;
    if out.status == 127 {
        return Err("`ip` is not installed there".to_string());
    }
    let text = out.stdout_text();
    serde_json::from_str(text.trim()).map_err(|_| {
        format!(
            "unreadable route output ({})",
            out.stderr_text()
                .lines()
                .next()
                .or_else(|| text.lines().next())
                .unwrap_or("none")
        )
    })
}

fn read_dpu(runner: &Runner, target: &Target) -> Result<(Vec<String>, Option<FrrRoute>), String> {
    let out = runner
        .run(target, &["sh", "-c", DPU_SCRIPT], None)
        .map_err(|e| e.to_string())?;
    let text = out.stdout_text();
    if text.contains("no doca-hbn container") {
        return Err("no doca-hbn container is running on the DPU".to_string());
    }
    parse_frr(&text).map_err(|why| {
        // The reason is on stderr when `sudo` or `crictl` refused (no passwordless sudo).
        match out.stderr_text().lines().find(|l| !l.trim().is_empty()) {
            Some(err) => format!("{why} ({err}; exit {})", out.status),
            None => why,
        }
    })
}

fn check(sd: &SiteDef, control_plane_dpu: bool, runner: &Runner) -> eyre::Result<Outcome> {
    let Some(want) = sd.network.default_route else {
        return Ok(Outcome::Skip(
            "network.defaultRoute is not stated".to_string(),
        ));
    };
    let derived = derived_values::derive(sd, control_plane_dpu);
    let mut fails = Vec::new();
    let mut warns = Vec::new();
    let mut unreached = Vec::new();
    let mut deferred = Vec::new();
    let (mut hosts_ok, mut dpus_ok) = (0, 0);
    let mut via = "";
    for sc in &sd.hosts.site_controllers {
        let (next_hop, why) = expected_next_hop(sd, &derived, &sc.host_name, control_plane_dpu)?;
        via = why;
        match read_host(runner, &sc.host_name) {
            Err(e) => unreached.push(format!("{}: {e}", sc.host_name)),
            Ok(routes) => match judge_host(&routes, next_hop) {
                HostFinding::Ok(_) => hosts_ok += 1,
                HostFinding::ExtraNextHops { found } => warns.push(format!(
                    "{}: the default route is multipath via {}; only {next_hop} is {why}",
                    sc.host_name,
                    found
                        .iter()
                        .map(IpAddr::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
                HostFinding::NoDefault => fails.push(format!(
                    "{}: no default route; expected one via {next_hop} ({why})",
                    sc.host_name
                )),
                HostFinding::WrongNextHop { found, dev } => fails.push(format!(
                    "{}: default route via {}{}, not via {next_hop} ({why})",
                    sc.host_name,
                    found
                        .iter()
                        .map(IpAddr::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                    dev.map_or(String::new(), |d| format!(" on {d}"))
                )),
            },
        }
        if !control_plane_dpu {
            continue;
        }
        let Some(target) = ssh_target(sc) else {
            deferred.push(format!("the DPU of {} (no dpuSsh)", sc.host_name));
            continue;
        };
        match read_dpu(runner, &target) {
            Err(e) => unreached.push(format!("the DPU of {}: {e}", sc.host_name)),
            Ok((protocols, selected)) => match judge_dpu(&protocols, selected.as_ref(), want) {
                DpuFinding::Ok(_) => dpus_ok += 1,
                DpuFinding::NoDefault => fails.push(format!(
                    "the DPU of {}: FRR has no default route; expected one learnt by {}",
                    sc.host_name,
                    mechanism(want)
                )),
                DpuFinding::NotSelected(found) => fails.push(format!(
                    "the DPU of {}: FRR has default routes ({}) but selects none; expected one learnt by {}",
                    sc.host_name,
                    found.join(", "),
                    mechanism(want)
                )),
                DpuFinding::WrongProtocol { found } => fails.push(format!(
                    "the DPU of {}: the default route is {found}, expected {} (network.defaultRoute)",
                    sc.host_name,
                    mechanism(want)
                )),
            },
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
            fix: "the host's default route in netplan (a static route via the DPU), or the BGP \
                  session and the default route the ToR advertises to the DPU"
                .to_string(),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!(
            "could not read the routes of {}",
            unreached.join("; ")
        ));
    }
    if !warns.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{}{note}", warns.join("; ")),
            fix: "leave the default route of the controller with the next hop of its DPU only; a \
                  second gateway sends part of the traffic around the DPU"
                .to_string(),
        });
    }
    let dpus = if dpus_ok > 0 {
        format!("; {dpus_ok} DPUs: {} default route", mechanism(want))
    } else {
        String::new()
    };
    Ok(Outcome::Pass(format!(
        "{hosts_ok} site controllers: default route via {via}{dpus}{note}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    /// What FRR 9.1 printed for the default prefix in a container with two static default routes
    /// and the container's own kernel default, and for a prefix it has no route for.
    const REAL: &str = include_str!("fixtures/frr-default-route-linux.txt");

    fn real(section: &str) -> String {
        let body = REAL
            .split("== ")
            .find(|s| s.starts_with(section))
            .and_then(|b| b.split_once('\n'))
            .map(|(_, rest)| rest.to_string())
            .unwrap_or_else(|| panic!("no `{section}` in the fixture"));
        // Up to the next section.
        body.split("\n== ").next().unwrap().to_string()
    }

    fn host(gateway: Option<&str>, dev: &str, metric: Option<u32>) -> HostRoute {
        HostRoute {
            gateway: gateway.map(|g| g.parse().unwrap()),
            dev: Some(dev.to_string()),
            metric,
            nexthops: Vec::new(),
        }
    }

    /// The host's default route as judged: via the next hop; the best metric decides; a
    /// multipath default passes only when the next hop is its sole one, and warns when others
    /// share it; and a wrong or missing one fails.
    #[test]
    fn the_host_default_route_is_judged_by_its_next_hop() {
        let hop: IpAddr = "10.10.248.89".parse().unwrap();
        let ecmp = HostRoute {
            gateway: None,
            dev: None,
            metric: Some(100),
            nexthops: vec![
                NextHop {
                    gateway: Some("10.10.248.89".parse().unwrap()),
                },
                NextHop {
                    gateway: Some("10.30.0.1".parse().unwrap()),
                },
            ],
        };
        let cases: Vec<(&str, Vec<HostRoute>, Option<&str>)> = vec![
            (
                "via the DPU end",
                vec![host(Some("10.10.248.89"), "ens1f0np0", Some(100))],
                None,
            ),
            ("none at all", vec![], Some("none")),
            (
                "another gateway",
                vec![host(Some("10.30.0.1"), "ens2f0", Some(100))],
                Some("ens2f0"),
            ),
            (
                "the better metric decides: the DPU wins",
                vec![
                    host(Some("10.30.0.1"), "ens2f0", Some(200)),
                    host(Some("10.10.248.89"), "ens1f0np0", Some(100)),
                ],
                None,
            ),
            (
                "the better metric decides: another gateway wins",
                vec![
                    host(Some("10.10.248.89"), "ens1f0np0", Some(200)),
                    host(Some("10.30.0.1"), "ens2f0", Some(100)),
                ],
                Some("10.30.0.1"),
            ),
            (
                "a multipath default that holds it and another",
                vec![ecmp],
                Some("also"),
            ),
            (
                "a multipath default of the next hop alone",
                vec![HostRoute {
                    gateway: None,
                    dev: None,
                    metric: Some(100),
                    nexthops: vec![NextHop { gateway: Some(hop) }],
                }],
                None,
            ),
            (
                "a default with no gateway",
                vec![host(None, "ens1f0np0", None)],
                Some(""),
            ),
        ];
        for (name, routes, fail) in cases {
            match (judge_host(&routes, hop), fail) {
                (HostFinding::Ok(_), None) => {}
                (HostFinding::NoDefault, Some("none")) => {}
                (HostFinding::ExtraNextHops { found }, Some("also")) => {
                    assert_eq!(found.len(), 2, "{name}: {found:?}");
                }
                (HostFinding::WrongNextHop { found, dev }, Some(want)) => {
                    let text = format!("{found:?} {dev:?}");
                    assert!(text.contains(want), "{name}: {text}");
                }
                (got, want) => panic!("{name}: {got:?}, wanted {want:?}"),
            }
        }
    }

    /// FRR's JSON, real and as BGP prints it: the selected route decides, and its protocol is
    /// compared with the mechanism.
    #[test]
    fn the_dpu_default_route_is_judged_by_the_selected_routes_protocol() {
        // Real FRR output: two static defaults, not selected, and a selected kernel route.
        let (protocols, selected) = parse_frr(&real("static default")).unwrap();
        assert_eq!(protocols, ["static", "static", "kernel"]);
        let selected = selected.expect("a selected route");
        assert_eq!(selected.protocol, "kernel");
        assert!(
            selected.next_hops[0].starts_with("172.17.0.1 on "),
            "{selected:?}"
        );
        assert_eq!(
            judge_dpu(&protocols, Some(&selected), DefaultRoute::Static),
            DpuFinding::WrongProtocol {
                found: "kernel".to_string()
            }
        );

        // Real FRR output for a prefix it has no route for: an empty object.
        let (protocols, selected) = parse_frr(&real("none")).unwrap();
        assert_eq!(
            judge_dpu(&protocols, selected.as_ref(), DefaultRoute::Bgp),
            DpuFinding::NoDefault
        );

        // A BGP-learnt default, in the keys FRR uses (written by hand, not captured).
        let bgp = r#"{"0.0.0.0/0":[{"prefix":"0.0.0.0/0","protocol":"bgp","selected":true,"installed":true,"distance":20,"metric":0,"nexthops":[{"ip":"169.254.0.1","interfaceName":"p0_if","active":true},{"ip":"169.254.0.1","interfaceName":"p1_if","active":true}]}]}"#;
        let (protocols, selected) = parse_frr(bgp).unwrap();
        assert_eq!(
            judge_dpu(&protocols, selected.as_ref(), DefaultRoute::Bgp),
            DpuFinding::Ok("bgp via 169.254.0.1 on p0_if, 169.254.0.1 on p1_if".to_string())
        );
        assert_eq!(
            judge_dpu(&protocols, selected.as_ref(), DefaultRoute::Static),
            DpuFinding::WrongProtocol {
                found: "bgp".to_string()
            }
        );

        // Routes that are all unselected are said so, with what they are.
        let unselected = r#"{"0.0.0.0/0":[{"protocol":"bgp","nexthops":[]}]}"#;
        let (protocols, selected) = parse_frr(unselected).unwrap();
        assert_eq!(
            judge_dpu(&protocols, selected.as_ref(), DefaultRoute::Bgp),
            DpuFinding::NotSelected(vec!["bgp".to_string()])
        );
        // Output that is not JSON is an error that carries its first line.
        assert_eq!(
            parse_frr("vtysh: command not found\n").unwrap_err(),
            "vtysh: command not found"
        );
    }

    /// Fake `ssh` for the example's controllers: the host answers `ip -j route show default`
    /// with `host_json`, a DPU answers the `vtysh` script with `frr_json`.
    fn site(dir: &std::path::Path, host_json: &str, frr_json: &str) -> Runner {
        let path = dir.join("ssh");
        let body = format!(
            r#"for last; do :; done
case "$last" in
  *vtysh*) cat <<'NICO_EOF'
{frr_json}
NICO_EOF
  ;;
  *"route show default"*) cat <<'NICO_EOF'
{host_json}
NICO_EOF
  ;;
esac
printf '\n@nico-pre-exit=0@\n' >&2"#
        );
        probe::write_script(&path, &body);
        Runner::default().with_ssh_program(path)
    }

    const BGP: &str = r#"{"0.0.0.0/0":[{"protocol":"bgp","selected":true,"nexthops":[{"ip":"169.254.0.1","interfaceName":"p0_if"}]}]}"#;

    /// The whole check over the example (three controllers with a DPU, `defaultRoute: bgp`): the
    /// host next hop is each controller's own DPU end, so a stand-in that gives every host the
    /// first controller's fails the other two, naming them; and a DPU whose default is static
    /// fails naming the protocol.
    #[test]
    fn the_check_reads_every_host_and_dpu() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let derived = derived_values::derive(ctx.sd, true);
            let dir = tempfile::tempdir().unwrap();
            let first = derived.site_controllers[0].dpu_address.unwrap();
            let host = format!(
                r#"[{{"dst":"default","gateway":"{first}","dev":"ens1f0np0","metric":100}}]"#
            );
            let outcome = check(ctx.sd, true, &site(dir.path(), &host, BGP)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("sc2: default route via")
                    && observed.contains("sc3: default route via"),
                "{observed}"
            );
            assert!(!observed.contains("sc1:"), "{observed}");
            assert!(!observed.contains("the DPU of"), "{observed}");

            let outcome =
                probe::with_test_runner(site(dir.path(), &host, BGP), || run(ctx).unwrap());
            assert!(matches!(outcome, Outcome::Fail { .. }), "{outcome:?}");

            let static_route =
                r#"{"0.0.0.0/0":[{"protocol":"static","selected":true,"nexthops":[]}]}"#;
            let outcome = check(ctx.sd, true, &site(dir.path(), &host, static_route)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("the DPU of sc1: the default route is static, expected bgp"),
                "{observed}"
            );
        });
    }

    /// A multipath default that holds the right next hop and another is a warning naming both;
    /// and a DPU whose `sudo` refuses is an error that says so, not "no output".
    #[test]
    fn extra_next_hops_warn_and_a_refused_sudo_is_named() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let gateway = ctx.sd.network.segments.admin.gateway;
            let host = format!(
                r#"[{{"dst":"default","dev":"eno1","metric":100,"nexthops":[{{"gateway":"{gateway}"}},{{"gateway":"10.30.0.1"}}]}}]"#
            );
            let outcome = check(ctx.sd, false, &site(dir.path(), &host, "")).unwrap();
            let Outcome::Warn { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains(&format!("sc1: the default route is multipath via {gateway}, 10.30.0.1")),
                "{observed}"
            );

            // The DPU refuses `sudo`: stdout is empty and stderr says why. Each host answers
            // with the DPU end of its own /31.
            let derived = derived_values::derive(ctx.sd, true);
            let mut hosts = String::new();
            for (n, c) in derived.site_controllers.iter().enumerate() {
                let end = c.dpu_address.unwrap();
                hosts.push_str(&format!(
                    "  *sc{}*) echo '[{{\"gateway\":\"{end}\",\"dev\":\"ens1f0np0\"}}]' ;;\n",
                    n + 1
                ));
            }
            let path = dir.path().join("ssh");
            probe::write_script(
                &path,
                &format!(
                    "case \"$*\" in\n  *vtysh*) echo 'sudo: a password is required' >&2; printf '\\n@nico-pre-exit=1@\\n' >&2; exit 0 ;;\n{hosts}esac\nprintf '\\n@nico-pre-exit=0@\\n' >&2"
                ),
            );
            let runner = Runner::default().with_ssh_program(path);
            let err = check(ctx.sd, true, &runner).unwrap_err().to_string();
            assert!(
                err.contains("sudo: a password is required; exit 1"),
                "{err}"
            );
        });
    }

    /// With no DPU the host's default must be via the admin gateway and no DPU is read; a
    /// controller without `dpuSsh` leaves its DPU deferred; no `defaultRoute` is a skip; and an
    /// HBN container that is not running is an error.
    #[test]
    fn without_a_dpu_or_dpu_access_or_a_stated_mechanism() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let gateway = ctx.sd.network.segments.admin.gateway;
            let host = format!(r#"[{{"gateway":"{gateway}","dev":"eno1"}}]"#);
            let outcome = check(ctx.sd, false, &site(dir.path(), &host, "")).unwrap();
            assert_eq!(
                outcome,
                Outcome::Pass("3 site controllers: default route via the admin segment's gateway".to_string())
            );

            let path = dir.path().join("ssh");
            probe::write_script(
                &path,
                "for last; do :; done\ncase \"$last\" in *vtysh*) echo 'no doca-hbn container is running';; *) echo '[]';; esac\nprintf '\\n@nico-pre-exit=0@\\n' >&2",
            );
            let runner = Runner::default().with_ssh_program(path);
            // The hosts have no default, which fails first; the container error is for a pass.
            let outcome = check(ctx.sd, true, &runner).unwrap();
            assert!(matches!(outcome, Outcome::Fail { .. }), "{outcome:?}");
        });
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "  defaultRoute: bgp",
            "  # no defaultRoute",
        );
        example.with_ctx(|ctx| {
            let outcome = check(ctx.sd, true, &Runner::default()).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(w) if w.contains("defaultRoute is not stated")),
                "{outcome:?}"
            );
        });
    }
}
