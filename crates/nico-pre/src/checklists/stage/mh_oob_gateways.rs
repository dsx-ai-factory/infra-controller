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

//! `stage.reach.mh-oob-gateways`: the host `nico-pre` runs on reaches the gateway of every
//! managed-host OOB segment.
//!
//! The BMC and the DPU OOB port of a managed host are in a `managedHostBmc` segment, and their
//! DHCP requests and NICo's replies pass its gateway. This host sends the gateway echo requests
//! over its own path, so a gateway that answers shows the staging host can reach the segment; it
//! shows nothing about the path from a host inside it. The controllers' view of the same gateways
//! is `fabric.bmc-segments.gateway`.
//!
//! A gateway that does not answer and says nothing is a warning, not a failure: ICMP may be
//! filtered there. A route that is missing, or a router that answers "unreachable", is a failure.

use eyre::eyre;

use crate::checklists::fabric::bmc_gateway::{Reach, gateways, parse, script, with_budget};
use crate::checklists::fabric::frr;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    check(ctx.sd, &probe::shared(), &Target::Local)
}

/// The check, run on `target`: this host in production, a stand-in `ssh` in the tests.
fn check(sd: &SiteDef, runner: &Runner, target: &Target) -> eyre::Result<Outcome> {
    let gws = gateways(sd);
    if gws.is_empty() {
        return Ok(Outcome::Skip(
            "no managedHostBmc segment is stated".to_string(),
        ));
    }
    // One deadline for every ping in the script, which runs them one after the other.
    let runner = &with_budget(runner, gws.len(), !matches!(target, Target::Local));
    let sections = frr::read(runner, target, &script(&gws))
        .map_err(|e| eyre!("could not ping the managed-host OOB gateways from this host: {e}"))?;
    let (mut fails, mut warns, mut errors) = (Vec::new(), Vec::new(), Vec::new());
    for g in &gws {
        let text = sections
            .get(&format!("gw:{}", g.address))
            .unwrap_or_default();
        let name = format!("{} ({})", g.address, g.segment);
        match parse(text) {
            Reach::Answers => {}
            Reach::Silent => warns.push(format!(
                "no answer from {name}, which says nothing: ICMP may be filtered there"
            )),
            Reach::Unreachable(why) => fails.push(format!("cannot reach {name}: {why}")),
            Reach::Missing => return Err(eyre!("`ping` is not installed on this host")),
            // A ping that errored does not erase what the others showed: it is said with them.
            Reach::Failed(why) => errors.push(format!("could not ping {name}: {why}")),
        }
    }
    if !fails.is_empty() {
        fails.extend(errors);
        return Ok(Outcome::Fail {
            observed: fails.join("; "),
            fix: "this host's route toward the segment, or the ToR's advertisement of its prefix"
                .to_string(),
        });
    }
    if !errors.is_empty() {
        return Err(eyre!(
            "could not ping the managed-host OOB gateways from this host: {}",
            errors.join("; ")
        ));
    }
    if !warns.is_empty() {
        return Ok(Outcome::Warn {
            observed: warns.join("; "),
            fix: "allow echo from this host on the segment's gateway, or check the path another \
                  way (`fabric.bmc-segments.gateway` pings it from the site controllers)"
                .to_string(),
        });
    }
    Ok(Outcome::Pass(format!(
        "this host reaches the gateway of every managed-host OOB segment ({} gateways)",
        gws.len()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    /// A stand-in `ssh` that is this host: each of the example's two gateways prints its marker and
    /// `answer`.
    fn host(dir: &std::path::Path, answer: &str) -> Runner {
        let path = dir.join("ssh");
        let mut body = String::new();
        for gw in ["10.10.250.1", "10.10.250.129"] {
            body.push_str(&format!("echo '@@nico-pre:gw:{gw}@@'; {answer}\n"));
        }
        body.push_str("printf '\\n@nico-pre-exit=0@\\n' >&2");
        probe::write_script(&path, &body);
        Runner::default().with_ssh_program(path)
    }

    fn target() -> Target {
        Target::Ssh("stage".to_string())
    }

    /// Every gateway answers: a pass naming how many; a silent one warns; an unreachable one
    /// fails naming the gateway and what ping said; no `ping` is an error; a site with no
    /// managed-host segment skips.
    #[test]
    fn the_check_pings_every_gateway_from_this_host() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let ok = host(dir.path(), "echo '64 bytes from gw: icmp_seq=1'; echo 'exit=0'");
            let outcome = check(ctx.sd, &ok, &target()).unwrap();
            let Outcome::Pass(text) = &outcome else { panic!("{outcome:?}") };
            assert!(text.contains("2 gateways"), "{text}");

            let silent = host(dir.path(), "echo 'exit=1'");
            let outcome = check(ctx.sd, &silent, &target()).unwrap();
            let Outcome::Warn { observed, .. } = &outcome else { panic!("{outcome:?}") };
            assert!(observed.contains("no answer from 10.10.250.1 (managedHostBmc dc1-m01-ipmitor-01)"), "{observed}");

            let down = host(dir.path(), "echo 'ping: connect: Network unreachable'; echo 'exit=2'");
            let outcome = check(ctx.sd, &down, &target()).unwrap();
            let Outcome::Fail { observed, fix } = &outcome else { panic!("{outcome:?}") };
            assert!(observed.contains("cannot reach 10.10.250.129 (managedHostBmc dc1-m02-ipmitor-01): ping: connect: Network unreachable"), "{observed}");
            assert!(fix.contains("route"), "{fix}");

            let none = host(dir.path(), "echo 'sh: ping: not found'; echo 'exit=127'");
            let err = check(ctx.sd, &none, &target()).unwrap_err().to_string();
            assert!(err.contains("`ping` is not installed on this host"), "{err}");
        });
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "      - { switchName: dc1-m01-ipmitor-01, prefix: 10.10.250.0/25, gateway: 10.10.250.1, mtu: 1500 }\n      - { switchName: dc1-m02-ipmitor-01, prefix: 10.10.250.128/25, gateway: 10.10.250.129, mtu: 1500 }\n",
            "",
        );
        example.with_ctx(|ctx| {
            let outcome = check(ctx.sd, &Runner::default(), &target());
            assert!(matches!(outcome, Ok(Outcome::Skip(_))), "{outcome:?}");
        });
    }

    /// A gateway that is confirmed unreachable stays in the result when another ping errors, and
    /// the later error is named with its gateway; with nothing confirmed the error stands alone.
    #[test]
    fn a_later_ping_error_keeps_the_confirmed_failure() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ssh");
            probe::write_script(
                &path,
                "echo '@@nico-pre:gw:10.10.250.1@@'; echo 'connect: Network is unreachable'; echo 'exit=2'\n\
                 echo '@@nico-pre:gw:10.10.250.129@@'; echo 'ping: socket: Operation not permitted'; echo 'exit=2'\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2",
            );
            let runner = Runner::default().with_ssh_program(path);
            let outcome = check(ctx.sd, &runner, &target()).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("cannot reach 10.10.250.1")
                    && observed.contains("could not ping 10.10.250.129"),
                "{observed}"
            );

            let alone = dir.path().join("ssh-alone");
            probe::write_script(
                &alone,
                "echo '@@nico-pre:gw:10.10.250.1@@'; echo '64 bytes'; echo 'exit=0'\n\
                 echo '@@nico-pre:gw:10.10.250.129@@'; echo 'ping: socket: Operation not permitted'; echo 'exit=2'\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2",
            );
            let runner = Runner::default().with_ssh_program(alone);
            let err = check(ctx.sd, &runner, &target()).unwrap_err().to_string();
            assert!(err.contains("could not ping 10.10.250.129"), "{err}");
        });
    }
}
