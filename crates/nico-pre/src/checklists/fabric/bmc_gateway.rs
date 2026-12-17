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

//! `fabric.bmc-segments.gateway`: each site controller reaches the gateway of every managed-host
//! BMC segment.
//!
//! The gateway of a `managedHostBmc` segment is where the segment's DHCP relay runs, and where
//! NICo's replies to the BMCs go first. A site controller sends it echo requests over its own
//! path (the DPU, the ToR and the overlay), so a gateway that answers shows the path to that
//! segment works from the control plane, with nothing placed in the segment and nothing changed
//! in the network. Run over SSH to each controller's `hostName`: one script with a `ping` per
//! gateway.
//!
//! A gateway that does not answer and says nothing is a warning, not a failure: ICMP may be
//! filtered there. A route that is missing, or a router that answers "unreachable", is a failure.

use std::net::IpAddr;
use std::time::Duration;

use eyre::eyre;

use super::frr;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// Echo requests per gateway; one reply is enough.
const COUNT: &str = "3";
/// Seconds `ping` waits for each reply.
const WAIT: &str = "2";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    check(ctx.sd, &probe::shared())
}

/// Seconds of one gateway's probe: every echo request waits for its reply when the gateway is
/// silent, and the script runs the gateways one after the other.
const PER_GATEWAY_SECONDS: u64 = (COUNT_N * WAIT_N) + 2;
const COUNT_N: u64 = 3;
const WAIT_N: u64 = 2;

/// The runner for a script that pings `gateways` gateways one after the other: its own timeout,
/// or the time that many silent gateways need when that is longer, so silence ends as a warning
/// and not as a read that ran out of time. With `remote` (the script runs over `ssh`) the time
/// `ssh` may take to connect is added, since the deadline of the runner encloses it.
pub(in crate::checklists) fn with_budget(runner: &Runner, gateways: usize, remote: bool) -> Runner {
    let connect = if remote {
        runner.connect_timeout()
    } else {
        Duration::ZERO
    };
    let needed = connect + Duration::from_secs(10 + PER_GATEWAY_SECONDS * gateways as u64);
    runner.clone().with_timeout(runner.timeout().max(needed))
}

/// The route target the site states for the managed-node BMC networks, as the fix of a check
/// names it: the stated number, never a fixed one.
pub(in crate::checklists) fn managed_node_bmc_target(sd: &SiteDef) -> String {
    sd.network
        .fnn
        .as_ref()
        .and_then(|f| f.route_targets.get("managedNodeBmc"))
        .map_or("the managed-node BMC route target".to_string(), |t| {
            format!("route target {t}")
        })
}

/// A gateway to ping, and the segment it serves.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::checklists) struct Gateway {
    pub(in crate::checklists) segment: String,
    pub(in crate::checklists) address: IpAddr,
}

pub(in crate::checklists) fn gateways(sd: &SiteDef) -> Vec<Gateway> {
    sd.network
        .segments
        .managed_host_bmc
        .iter()
        .map(|s| Gateway {
            segment: format!("managedHostBmc {}", s.switch_name),
            address: s.gateway,
        })
        .collect()
}

/// The script a controller runs: a `ping` per gateway, each output under its marker and followed
/// by the status. The addresses are parsed, so nothing but an address reaches the shell.
pub(in crate::checklists) fn script(gateways: &[Gateway]) -> String {
    let mut s = String::new();
    for g in gateways {
        let six = if g.address.is_ipv6() { " -6" } else { "" };
        s.push_str(&format!(
            "echo '@@nico-pre:gw:{0}@@'\nping{six} -c {COUNT} -W {WAIT} {0} 2>&1\necho \"exit=$?\"\n",
            g.address
        ));
    }
    s
}

/// What one `ping` said.
#[derive(Debug, PartialEq)]
pub(in crate::checklists) enum Reach {
    Answers,
    /// No reply and no message: lost, or filtered.
    Silent,
    /// No route, or a router on the way said the network or host is unreachable.
    Unreachable(String),
    /// `ping` is not installed there.
    Missing,
    Failed(String),
}

pub(in crate::checklists) fn parse(text: &str) -> Reach {
    let status: Option<i32> = text
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("exit="))
        .and_then(|n| n.parse().ok());
    let first =
        |pred: fn(&str) -> bool| text.lines().find(|l| pred(l)).map(|l| l.trim().to_string());
    match status {
        Some(0) => Reach::Answers,
        Some(127) => Reach::Missing,
        Some(s) => {
            if let Some(line) = first(|l| l.to_ascii_lowercase().contains("unreachable")) {
                Reach::Unreachable(line)
            } else if s == 1 {
                Reach::Silent
            } else {
                Reach::Failed(
                    text.lines()
                        .find(|l| !l.trim().is_empty() && !l.starts_with("exit="))
                        .unwrap_or("ping failed")
                        .trim()
                        .to_string(),
                )
            }
        }
        None => Reach::Failed(
            text.lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("no output")
                .trim()
                .to_string(),
        ),
    }
}

fn check(sd: &SiteDef, runner: &Runner) -> eyre::Result<Outcome> {
    let gws = gateways(sd);
    if gws.is_empty() {
        return Ok(Outcome::Skip(
            "no managedHostBmc segment is stated".to_string(),
        ));
    }
    if sd.hosts.site_controllers.is_empty() {
        return Ok(Outcome::Skip(
            "no site controller is stated, so no gateway was pinged".to_string(),
        ));
    }
    let script = script(&gws);
    let runner = &with_budget(runner, gws.len(), true);
    let (mut fails, mut warns, mut unreached) = (Vec::new(), Vec::new(), Vec::new());
    let mut controllers = 0;
    for sc in &sd.hosts.site_controllers {
        controllers += 1;
        let sections = match frr::read(runner, &Target::Ssh(sc.host_name.clone()), &script) {
            Ok(s) => s,
            Err(e) => {
                unreached.push(format!("{}: {e}", sc.host_name));
                continue;
            }
        };
        for g in &gws {
            let text = sections
                .get(&format!("gw:{}", g.address))
                .unwrap_or_default();
            let name = format!("{} ({})", g.address, g.segment);
            match parse(text) {
                Reach::Answers => {}
                Reach::Silent => warns.push(format!(
                    "{}: no answer from {name}, which says nothing: ICMP may be filtered there",
                    sc.host_name
                )),
                Reach::Unreachable(why) => {
                    fails.push(format!("{}: cannot reach {name}: {why}", sc.host_name));
                }
                Reach::Missing => {
                    unreached.push(format!("{}: `ping` is not installed there", sc.host_name))
                }
                Reach::Failed(why) => unreached.push(format!("{}: {why}", sc.host_name)),
            }
        }
    }
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: fails.join("; "),
            fix: format!(
                "the controller's route toward the segment: the DPU's import of the BMC networks \
                 ({} with the SMN on the DPU) and the ToR's advertisement of the prefix",
                managed_node_bmc_target(sd)
            ),
        });
    }
    if !unreached.is_empty() {
        unreached.dedup();
        return Err(eyre!(
            "could not ping the BMC segment gateways from {}",
            unreached.join("; ")
        ));
    }
    if !warns.is_empty() {
        return Ok(Outcome::Warn {
            observed: warns.join("; "),
            fix: "allow echo from the controllers on the segment's gateway, or check the path \
                  another way (`fabric.bmc-segments.routes` reads the DPU's routes)"
                .to_string(),
        });
    }
    Ok(Outcome::Pass(format!(
        "{controllers} site controllers reach the gateway of every managed-host BMC segment ({} gateways)",
        gws.len()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::fabric::frr::fixture_section;
    use crate::fixture::Example;

    /// What iputils `ping` 20240905 printed for a gateway that answers, one that is silent, an
    /// address nobody holds on the link, and no route at all (captured in containers), each
    /// followed by its status.
    const REAL: &str = include_str!("fixtures/ping-reach-linux.txt");

    fn real(heading: &str) -> String {
        fixture_section(REAL, heading)
    }

    /// Real `ping` output read: replies are an answer; a silent gateway and an address nobody
    /// holds say nothing; no route is unreachable, with ping's own words; no `ping` and an
    /// unreadable output are not guessed at.
    #[test]
    fn real_ping_output_is_read() {
        assert_eq!(parse(&real("a gateway that answers")), Reach::Answers);
        assert_eq!(parse(&real("a gateway that is silent")), Reach::Silent);
        assert_eq!(parse(&real("an address on the link")), Reach::Silent);
        assert_eq!(
            parse(&real("no route to the gateway")),
            Reach::Unreachable("ping: connect: Network unreachable".to_string())
        );
        // A router on the way saying so (the wording iputils prints; written by hand).
        assert_eq!(
            parse(
                "PING 10.10.250.1 (10.10.250.1) 56(84) bytes of data.\nFrom 10.10.248.89 icmp_seq=1 Destination Net Unreachable\n\n--- 10.10.250.1 ping statistics ---\n3 packets transmitted, 0 received, +3 errors, 100% packet loss, time 2003ms\nexit=1\n"
            ),
            Reach::Unreachable(
                "From 10.10.248.89 icmp_seq=1 Destination Net Unreachable".to_string()
            )
        );
        // Replies win over an unreachable line that came before them.
        assert_eq!(
            parse(
                "From 10.10.248.89 icmp_seq=1 Destination Host Unreachable\n64 bytes from 10.10.250.1: icmp_seq=2 ttl=63\nexit=0\n"
            ),
            Reach::Answers
        );
        assert_eq!(parse("sh: ping: not found\nexit=127\n"), Reach::Missing);
        assert_eq!(
            parse("ping: bad address\nexit=2\n"),
            Reach::Failed("ping: bad address".to_string())
        );
        assert_eq!(parse(""), Reach::Failed("no output".to_string()));
    }

    /// One `ping` per gateway under its own marker, and nothing in the script but addresses.
    #[test]
    fn the_script_pings_each_gateway() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let gws = gateways(ctx.sd);
            assert_eq!(
                gws.iter().map(|g| g.address.to_string()).collect::<Vec<_>>(),
                ["10.10.250.1", "10.10.250.129"]
            );
            let s = script(&gws);
            assert!(
                s.contains("echo '@@nico-pre:gw:10.10.250.129@@'\nping -c 3 -W 2 10.10.250.129 2>&1\necho \"exit=$?\"\n"),
                "{s}"
            );
            let v6 = script(&[Gateway {
                segment: "x".to_string(),
                address: "fd00:1::1".parse().unwrap(),
            }]);
            assert!(v6.contains("ping -6 -c 3 -W 2 fd00:1::1"), "{v6}");
        });
    }

    /// A stand-in `ssh`: every controller prints `first` for the first gateway and `second` for
    /// the second, each as `ping` printed it.
    fn site(dir: &std::path::Path, first: &str, second: &str) -> Runner {
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!(
                "echo '@@nico-pre:gw:10.10.250.1@@'\ncat <<'NICO_EOF'\n{first}\nNICO_EOF\necho '@@nico-pre:gw:10.10.250.129@@'\ncat <<'NICO_EOF'\n{second}\nNICO_EOF\nprintf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example: gateways that answer pass for the three controllers; a
    /// silent one is a warning that says why; a missing route fails naming the controller and the
    /// segment; a controller without `ping` is an error.
    #[test]
    fn the_check_pings_every_gateway_from_every_controller() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let up = real("a gateway that answers");
            let silent = real("a gateway that is silent");
            let none = real("no route to the gateway");

            let outcome = check(ctx.sd, &site(dir.path(), &up, &up)).unwrap();
            assert_eq!(
                outcome,
                Outcome::Pass(
                    "3 site controllers reach the gateway of every managed-host BMC segment (2 gateways)"
                        .to_string()
                )
            );

            let outcome = check(ctx.sd, &site(dir.path(), &up, &silent)).unwrap();
            let Outcome::Warn { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.starts_with("sc1: no answer from 10.10.250.129 (managedHostBmc dc1-m02-ipmitor-01)")
                    && observed.contains("ICMP may be filtered"),
                "{observed}"
            );

            let outcome = check(ctx.sd, &site(dir.path(), &none, &up)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.starts_with("sc1: cannot reach 10.10.250.1 (managedHostBmc dc1-m01-ipmitor-01): ping: connect: Network unreachable"),
                "{observed}"
            );

            let missing = "sh: ping: not found\nexit=127";
            let err = check(ctx.sd, &site(dir.path(), missing, &up))
                .unwrap_err()
                .to_string();
            assert!(err.contains("sc1: `ping` is not installed there"), "{err}");

            let outcome = probe::with_test_runner(site(dir.path(), &up, &up), || run(ctx).unwrap());
            assert!(matches!(outcome, Outcome::Pass(_)), "{outcome:?}");
        });
    }
    /// With no site controller stated nothing was pinged: a skip, not a pass.
    #[test]
    fn no_site_controller_is_a_skip_not_a_pass() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let mut sd = crate::sitedef::load(ctx.site_def_path).unwrap();
            sd.hosts.site_controllers.clear();
            let outcome = check(&sd, &Runner::default()).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(w) if w.contains("no site controller is stated")),
                "{outcome:?}"
            );
        });
    }

    /// The deadline of a read that pings many gateways grows with them, a longer one of the runner
    /// is kept, and the per-gateway figures are the script's own.
    #[test]
    fn the_deadline_grows_with_the_gateways() {
        assert_eq!(COUNT.parse::<u64>().unwrap(), COUNT_N);
        assert_eq!(WAIT.parse::<u64>().unwrap(), WAIT_N);
        let default = Runner::default();
        // Sixteen silent gateways take about 16 x 6 s: over the default deadline of 30 s.
        let many = with_budget(&default, 16, false).timeout();
        assert!(many >= Duration::from_secs(16 * 6), "{many:?}");
        assert!(many > default.timeout());
        let long = default.with_timeout(Duration::from_secs(1000));
        assert_eq!(
            with_budget(&long, 16, true).timeout(),
            Duration::from_secs(1000)
        );
        // Over `ssh` the time to connect is added: two gateways and a connection that takes up to
        // 60 s need more than the 30 s of the default deadline.
        let slow = Runner::default().with_connect_timeout_secs(60);
        assert!(
            with_budget(&slow, 2, true).timeout() >= Duration::from_secs(60 + 12),
            "{:?}",
            with_budget(&slow, 2, true).timeout()
        );
        assert!(with_budget(&slow, 2, false).timeout() < Duration::from_secs(60));
    }
}
