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

//! `fabric.mtu.path`: from a vantage point on each segment, a do-not-fragment packet the size of
//! the segment's MTU reaches the segment's gateway.
//!
//! The probe is `ping -M do -s <payload>` run on the vantage point (over SSH, or on this host).
//! The size is the smaller of the segment's `mtu` and `network.pathMtu`: a segment configured
//! below the path MTU (the BMC and OOB segments are commonly 1500 on a 9000 fabric) is judged
//! against its own MTU, not the fabric's. When the packet is dropped the check finds the largest
//! size that passes, by the MTU `ping` reports where it does and by halving where it does not.
//! A gateway that does not answer even a small probe is not measured, which is a warning, not a
//! failure: ICMP may be filtered there.

use std::net::IpAddr;

use eyre::eyre;
use ipnet::IpNet;

use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// The size of the probe that shows the gateway answers at all.
const SMALL: u32 = 128;
/// Seconds `ping` waits for the reply.
const WAIT: &str = "2";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    check(ctx.sd, &probe::shared())
}

/// A segment to probe: its gateway, the size to carry, and where to probe from, when stated.
#[derive(Debug, Clone, PartialEq)]
struct Segment {
    name: String,
    gateway: IpAddr,
    /// The segment's prefix: a probe host measures it only from an address inside it.
    prefix: IpNet,
    /// The size the segment must carry: its MTU, at most the path MTU.
    mtu: u32,
    vantage: Option<Vantage>,
    /// What is missing when there is no vantage point.
    missing: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Vantage {
    name: String,
    target: Target,
    /// The probe host's address; none for this host, which a scope takes to be on the segment.
    address: Option<IpAddr>,
}

fn vantage(name: String, address: IpAddr) -> Vantage {
    Vantage {
        name,
        target: Target::Ssh(address.to_string()),
        address: Some(address),
    }
}

fn segments(sd: &SiteDef) -> Vec<Segment> {
    let n = &sd.network;
    let scope = super::scope();
    let probes = sd.hosts.probe_hosts.as_ref();
    let bmc_probe = sd
        .hosts
        .bmc_probe_host
        .map(|a| vantage(format!("hosts.bmcProbeHost {a}"), a));
    let size = |mtu: u32| mtu.min(n.path_mtu);
    let mut out = vec![Segment {
        name: "admin".to_string(),
        gateway: n.segments.admin.gateway,
        prefix: n.segments.admin.prefix,
        mtu: size(n.segments.admin.mtu),
        vantage: match scope {
            // With a scope the tool runs on the host that has the admin segment.
            Some(_) => Some(Vantage {
                name: "this host".to_string(),
                target: Target::Local,
                address: None,
            }),
            None => probes
                .and_then(|p| p.admin)
                .map(|a| vantage(format!("probeHosts.admin {a}"), a)),
        },
        missing: "no hosts.probeHosts.admin".to_string(),
    }];
    for (suffix, s) in n.segments.control_plane_oob_labelled() {
        out.push(Segment {
            name: format!("controlPlaneOob{suffix}"),
            gateway: s.gateway,
            prefix: s.prefix,
            mtu: size(s.mtu),
            vantage: bmc_probe.clone(),
            missing: "no hosts.bmcProbeHost".to_string(),
        });
    }
    for s in &n.segments.managed_host_bmc {
        out.push(Segment {
            name: format!("managedHostBmc {}", s.switch_name),
            gateway: s.gateway,
            prefix: s.prefix,
            mtu: size(s.mtu),
            vantage: bmc_probe.clone(),
            missing: "no hosts.bmcProbeHost".to_string(),
        });
    }
    for s in &n.segments.host_inband {
        out.push(Segment {
            name: format!("hostInband {}", s.name),
            gateway: s.gateway,
            prefix: s.prefix,
            mtu: size(s.mtu),
            vantage: probes
                .and_then(|p| p.host_inband.iter().find(|h| h.name == s.name))
                .map(|h| {
                    vantage(
                        format!("probeHosts.hostInband[{}] {}", h.name, h.address),
                        h.address,
                    )
                }),
            missing: "no hosts.probeHosts.hostInband entry of that name".to_string(),
        });
    }
    // A probe host measures a segment only from inside it. A gateway pinged from another segment
    // is reached by routing, which can carry a packet the segment's own hosts could not send, so
    // that segment is left unmeasured and named.
    for seg in &mut out {
        if let Some(v) = &seg.vantage
            && let Some(address) = v.address
            && !seg.prefix.contains(&address)
        {
            seg.missing = format!("{} is not in {}", v.name, seg.prefix);
            seg.vantage = None;
        }
    }
    // Before the DPU is set up only the admin segment is reachable from this host.
    if scope == Some(super::Scope::PreDpu) {
        for seg in out.iter_mut().skip(1) {
            seg.vantage = None;
            seg.missing = "outside --scope pre-dpu".to_string();
        }
    }
    out
}

/// What one `ping` said.
#[derive(Debug, Clone, PartialEq)]
enum Answer {
    Reply,
    NoReply,
    /// The packet is larger than a link on the way carries; the MTU `ping` names, when it does.
    TooLong(Option<u32>),
    /// `ping` is not installed there.
    Missing,
    /// `ping` itself failed (a name that does not resolve, no route to the address).
    Failed(String),
}

/// What `ping -M do` (iputils) printed and its status, as an answer.
fn parse_ping(status: i32, text: &str) -> Answer {
    if status == 127 {
        return Answer::Missing;
    }
    if text.contains("message too long") || text.contains("Frag needed") {
        let hint = text.find("mtu").and_then(|at| {
            text[at + 3..]
                .trim_start_matches([' ', '=', ':'])
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|n| n.parse().ok())
        });
        return Answer::TooLong(hint);
    }
    match status {
        0 => Answer::Reply,
        1 => Answer::NoReply,
        _ => Answer::Failed(
            text.lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("ping failed")
                .to_string(),
        ),
    }
}

/// The IP header and ICMP header a payload adds, by family.
fn headers(gateway: IpAddr) -> u32 {
    if gateway.is_ipv6() { 48 } else { 28 }
}

fn ping(runner: &Runner, target: &Target, gateway: IpAddr, mtu: u32) -> Result<Answer, String> {
    let payload = mtu.saturating_sub(headers(gateway)).to_string();
    let gateway_text = gateway.to_string();
    let mut argv = vec!["ping"];
    if gateway.is_ipv6() {
        argv.push("-6");
    }
    argv.extend([
        "-M",
        "do",
        "-c",
        "1",
        "-W",
        WAIT,
        "-s",
        &payload,
        &gateway_text,
    ]);
    let out = runner.run(target, &argv, None).map_err(|e| e.to_string())?;
    let text = format!("{}{}", out.stdout_text(), out.stderr_text());
    Ok(parse_ping(out.status, &text))
}

#[derive(Debug, PartialEq)]
enum Measured {
    /// The full size passes.
    Passes,
    /// The full size is dropped; this is the largest that passed.
    Largest(u32),
    /// The gateway does not answer even a small probe: nothing to say about the MTU.
    NoBaseline,
}

/// How many times the full size and the small probe are tried, and a size of the search: one
/// lost packet is not a drop, so a silence is asked again before it counts.
const TRIES_FULL: u32 = 3;
const TRIES_STEP: u32 = 2;

/// Asks `mtu` until something other than silence comes back, at most `tries` times.
fn ask_again(
    ask: &mut dyn FnMut(u32) -> Result<Answer, String>,
    mtu: u32,
    tries: u32,
) -> Result<Answer, String> {
    let mut answer = ask(mtu)?;
    for _ in 1..tries {
        if answer != Answer::NoReply {
            break;
        }
        answer = ask(mtu)?;
    }
    Ok(answer)
}

/// Probes the full size, and when it is dropped finds the largest size that passes.
/// `ask(mtu)` sends one probe of that packet size.
fn measure(
    mtu: u32,
    ask: &mut dyn FnMut(u32) -> Result<Answer, String>,
) -> Result<Measured, String> {
    let top = ask_again(ask, mtu, TRIES_FULL)?;
    if top == Answer::Reply {
        return Ok(Measured::Passes);
    }
    if top == Answer::Missing {
        return Err("`ping` is not installed there".to_string());
    }
    let small = SMALL.min(mtu);
    match ask_again(ask, small, TRIES_FULL)? {
        Answer::Reply => {}
        Answer::Missing => return Err("`ping` is not installed there".to_string()),
        // `ping` could not send either probe (an option it lacks, no route): that is not a
        // gateway that stays silent.
        Answer::Failed(why) if matches!(top, Answer::Failed(_)) => {
            return Err(format!("`ping` could not run the probe: {why}"));
        }
        _ => return Ok(Measured::NoBaseline),
    }
    let (mut passes, mut drops) = (small, mtu);
    // The MTU a router or the local link names is where the search starts, but it speaks for one
    // hop: a later hop can carry less, so it is probed before it is reported as passing.
    if let Answer::TooLong(Some(hint)) = top
        && hint >= small
        && hint < mtu
    {
        match ask_again(ask, hint, TRIES_STEP)? {
            Answer::Reply => return Ok(Measured::Largest(hint)),
            Answer::Missing => return Err("`ping` is not installed there".to_string()),
            _ => drops = hint,
        }
    }
    while drops - passes > 1 {
        let mid = passes + (drops - passes) / 2;
        match ask_again(ask, mid, TRIES_STEP)? {
            Answer::Reply => passes = mid,
            Answer::Missing => return Err("`ping` is not installed there".to_string()),
            _ => drops = mid,
        }
    }
    Ok(Measured::Largest(passes))
}

fn check(sd: &SiteDef, runner: &Runner) -> eyre::Result<Outcome> {
    let mut passed = 0;
    let mut deferred = Vec::new();
    let mut fails = Vec::new();
    let mut warns = Vec::new();
    let mut unreached = Vec::new();
    let mut sizes = std::collections::BTreeSet::new();
    for seg in segments(sd) {
        let Some(v) = &seg.vantage else {
            deferred.push(format!("{} ({})", seg.name, seg.missing));
            continue;
        };
        let measured = measure(seg.mtu, &mut |mtu| {
            ping(runner, &v.target, seg.gateway, mtu)
        });
        match measured {
            Err(why) => unreached.push(format!("{} from {}: {why}", seg.name, v.name)),
            Ok(Measured::Passes) => {
                passed += 1;
                sizes.insert(seg.mtu);
            }
            Ok(Measured::Largest(n)) => fails.push(format!(
                "{} from {}: a {}-byte do-not-fragment packet to {} is dropped, {n} passes",
                seg.name, v.name, seg.mtu, seg.gateway
            )),
            Ok(Measured::NoBaseline) => warns.push(format!(
                "{} from {}: not measured, {} does not answer even a {SMALL}-byte probe (ICMP may be \
                 filtered there)",
                seg.name, v.name, seg.gateway
            )),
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
            fix: "the switch or interface MTU on the path to the gateway".to_string(),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!("could not probe {}", unreached.join("; ")));
    }
    if !warns.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{}{note}", warns.join("; ")),
            fix: "allow ICMP echo to the gateway from the probe host, or name a probe host that \
                  reaches it"
                .to_string(),
        });
    }
    if passed == 0 {
        return Ok(Outcome::Skip(format!(
            "no segment has a vantage point stated: {}",
            deferred.join(", ")
        )));
    }
    let sizes = sizes
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Outcome::Pass(format!(
        "{passed} segments: each carries its MTU ({sizes}){note}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    /// What `ping -M do` of iputils 20240117 printed on a Linux host (captured in a container):
    /// a reply, and the local link refusing a packet larger than its MTU.
    const REAL: &str = include_str!("fixtures/ping-iputils-linux.txt");

    fn real(section: &str) -> (i32, String) {
        let body = REAL
            .split("== ")
            .find(|s| s.starts_with(section))
            .and_then(|b| b.split_once('\n'))
            .map(|(_, rest)| rest)
            .unwrap_or_else(|| panic!("no `{section}` in the fixture"));
        let status = body
            .lines()
            .find_map(|l| l.strip_prefix("status="))
            .and_then(|n| n.parse().ok())
            .expect("a status line");
        (status, body.to_string())
    }

    /// `ping` output and status read as an answer: the real captures, and the forms iputils
    /// prints when a router answers "fragmentation needed" or nothing answers.
    #[test]
    fn ping_output_is_read_as_an_answer() {
        let cases: Vec<(&str, i32, String, Answer)> = vec![
            {
                let (s, t) = real("reply");
                ("a reply", s, t, Answer::Reply)
            },
            {
                let (s, t) = real("local too long");
                ("the local link refuses", s, t, Answer::TooLong(Some(1400)))
            },
            {
                let (s, t) = real("bad name");
                (
                    "a name that does not resolve",
                    s,
                    t,
                    Answer::Failed("ping: nonexistent.invalid: Name does not resolve".into()),
                )
            },
            {
                let (s, t) = real("v6 unreachable");
                (
                    "no route",
                    s,
                    t,
                    Answer::Failed("ping: connect: Network unreachable".into()),
                )
            },
            (
                "a router says fragmentation is needed",
                1,
                "From 10.0.0.1 icmp_seq=1 Frag needed and DF set (mtu = 1500)\n".to_string(),
                Answer::TooLong(Some(1500)),
            ),
            (
                "a router says it without a size",
                1,
                "From 10.0.0.1 icmp_seq=1 Frag needed and DF set\n".to_string(),
                Answer::TooLong(None),
            ),
            (
                "nothing answers",
                1,
                "1 packets transmitted, 0 received, 100% packet loss, time 0ms\n".to_string(),
                Answer::NoReply,
            ),
            (
                "ping is not installed",
                127,
                "sh: ping: not found\n".to_string(),
                Answer::Missing,
            ),
        ];
        for (name, status, text, want) in cases {
            assert_eq!(parse_ping(status, &text), want, "{name}");
        }
    }

    /// A path that carries `limit` bytes and drops anything larger, answering the way `ping`
    /// does where `hint` says whether a router names its MTU.
    fn path(limit: u32, hint: bool, asked: &mut Vec<u32>, mtu: u32) -> Result<Answer, String> {
        asked.push(mtu);
        Ok(if mtu <= limit {
            Answer::Reply
        } else if hint {
            Answer::TooLong(Some(limit))
        } else {
            Answer::NoReply
        })
    }

    /// The search over a path: the full size passes at once; a drop is searched down to the largest
    /// size that passes, or taken from the MTU the router names; a gateway that answers nothing is
    /// not measured; and a missing `ping` is an error.
    #[test]
    fn the_search_finds_the_largest_size_that_passes() {
        struct Case {
            name: &'static str,
            mtu: u32,
            limit: u32,
            hint: bool,
            want: Result<Measured, String>,
            most_probes: usize,
        }
        let cases = [
            Case {
                name: "the full size passes",
                mtu: 9000,
                limit: 9000,
                hint: false,
                want: Ok(Measured::Passes),
                most_probes: 1,
            },
            Case {
                name: "a larger path passes too",
                mtu: 1500,
                limit: 9000,
                hint: false,
                want: Ok(Measured::Passes),
                most_probes: 1,
            },
            Case {
                name: "a drop is searched down",
                mtu: 9000,
                limit: 1500,
                hint: false,
                want: Ok(Measured::Largest(1500)),
                most_probes: 40,
            },
            Case {
                name: "a named MTU is confirmed with one probe, not searched for",
                mtu: 9000,
                limit: 1500,
                hint: true,
                want: Ok(Measured::Largest(1500)),
                most_probes: 3,
            },
            Case {
                name: "one byte below the full size",
                mtu: 9000,
                limit: 8999,
                hint: false,
                want: Ok(Measured::Largest(8999)),
                most_probes: 40,
            },
            Case {
                name: "only the small probe passes",
                mtu: 9000,
                limit: 128,
                hint: false,
                want: Ok(Measured::Largest(128)),
                most_probes: 40,
            },
            Case {
                name: "a gateway that answers nothing is not measured",
                mtu: 9000,
                limit: 0,
                hint: false,
                want: Ok(Measured::NoBaseline),
                most_probes: 6,
            },
        ];
        for c in cases {
            let mut asked = Vec::new();
            let got = measure(c.mtu, &mut |mtu| path(c.limit, c.hint, &mut asked, mtu));
            assert_eq!(got, c.want, "{}", c.name);
            assert!(
                asked.len() <= c.most_probes,
                "{}: {} probes {asked:?}",
                c.name,
                asked.len()
            );
        }
        let missing = measure(9000, &mut |_| Ok(Answer::Missing));
        assert!(missing.unwrap_err().contains("not installed"));

        // One lost packet is not a drop: a path that carries 9000 but loses the first echo of
        // the full size, and one that loses a step of the search, are read as they are.
        let mut lost_first = true;
        let got = measure(9000, &mut |mtu| {
            if mtu == 9000 && std::mem::take(&mut lost_first) {
                return Ok(Answer::NoReply);
            }
            Ok(Answer::Reply)
        });
        assert_eq!(got, Ok(Measured::Passes));
        let mut lost_step = true;
        let got = measure(9000, &mut |mtu| {
            if mtu > 1500 {
                if mtu == 4564 && std::mem::take(&mut lost_step) {
                    return Ok(Answer::NoReply);
                }
                return Ok(if mtu <= 5314 {
                    Answer::Reply
                } else {
                    Answer::NoReply
                });
            }
            Ok(Answer::Reply)
        });
        assert_eq!(got, Ok(Measured::Largest(5314)));

        // `ping` that cannot run at all is an error naming why, not a silent gateway; one that
        // fails only for the full size (no route to one size) is not.
        let failed = |why: &str| Answer::Failed(why.to_string());
        let got = measure(9000, &mut |_| Ok(failed("ping: invalid option -- 'M'")));
        assert_eq!(
            got,
            Err("`ping` could not run the probe: ping: invalid option -- 'M'".to_string())
        );
        let got = measure(9000, &mut |mtu| {
            Ok(if mtu == 9000 {
                failed("ping: sendmsg: Message too long")
            } else {
                Answer::NoReply
            })
        });
        assert_eq!(got, Ok(Measured::NoBaseline));
    }

    /// Each segment is probed at its own MTU, at most the path MTU, from the vantage point its
    /// kind has; one without a vantage point says what is missing.
    #[test]
    fn segments_carry_their_own_mtu_and_name_what_is_missing() {
        let lines = |example: &Example| {
            example.with_ctx(|ctx| {
                segments(ctx.sd)
                    .iter()
                    .map(|s| {
                        format!(
                            "{} {} {} {}",
                            s.name,
                            s.gateway,
                            s.mtu,
                            s.vantage
                                .as_ref()
                                .map_or(s.missing.to_string(), |v| v.name.clone())
                        )
                    })
                    .collect::<Vec<_>>()
            })
        };
        let example = Example::new();
        assert_eq!(
            lines(&example),
            [
                "admin 10.10.60.1 9000 probeHosts.admin 10.10.60.250",
                "controlPlaneOob 10.10.248.62 1500 hosts.bmcProbeHost 10.10.250.20 is not in 10.10.248.48/28",
                "managedHostBmc dc1-m01-ipmitor-01 10.10.250.1 1500 hosts.bmcProbeHost 10.10.250.20",
                "managedHostBmc dc1-m02-ipmitor-01 10.10.250.129 1500 hosts.bmcProbeHost 10.10.250.20 is not in 10.10.250.128/25",
                "hostInband rack1 10.10.72.1 9000 probeHosts.hostInband[rack1] 10.10.72.250",
            ]
        );
        // Without a BMC probe host the OOB and BMC segments say what they lack.
        example.splice(
            "site-def.yaml",
            "  bmcProbeHost: 10.10.250.20",
            "  # no bmcProbeHost",
        );
        let missing: Vec<String> = lines(&example)
            .into_iter()
            .filter(|l| l.ends_with("no hosts.bmcProbeHost"))
            .collect();
        assert_eq!(missing.len(), 3, "{missing:?}");
        // A segment configured above the path MTU is probed at the path MTU.
        let example = Example::new();
        example.splice("site-def.yaml", "pathMtu: 9000", "pathMtu: 8000");
        example.with_ctx(|ctx| {
            let got = segments(ctx.sd);
            assert_eq!((got[0].mtu, got[1].mtu), (8000, 1500));
        });
    }

    /// With a scope the admin segment is probed from this host; with `pre-dpu` the others are not
    /// probed and say which scope leaves them out.
    #[test]
    fn a_scope_probes_the_admin_segment_from_this_host() {
        use crate::checklists::fabric::{Scope, with_test_scope};
        let example = Example::new();
        example.with_ctx(|ctx| {
            let services = with_test_scope(Some(Scope::Services), || segments(ctx.sd));
            assert_eq!(
                services[0]
                    .vantage
                    .as_ref()
                    .map(|v| (&v.name[..], v.target == Target::Local)),
                Some(("this host", true))
            );
            // The BMC probe host stays in `services`, for the segment it is in.
            assert!(
                services[2].vantage.is_some(),
                "the BMC probe host stays in `services`"
            );

            let pre = with_test_scope(Some(Scope::PreDpu), || segments(ctx.sd));
            assert!(pre[0].vantage.is_some());
            for s in &pre[1..] {
                assert!(
                    s.vantage.is_none() && s.missing == "outside --scope pre-dpu",
                    "{}",
                    s.name
                );
            }
        });
    }

    /// Fake `ssh` that is the probe host: it runs `ping` as a link carrying `limit` bytes does,
    /// answering in the iputils form, and reports success the way the remote shell does.
    fn probe_host(dir: &std::path::Path, limit: u32) -> Runner {
        let path = dir.join("ssh");
        let body = format!(
            r#"for last; do :; done
size=$(printf '%s' "$last" | sed -n 's/.* -s \([0-9][0-9]*\) .*/\1/p')
total=$((size + 28))
if [ "$total" -gt {limit} ]; then
  echo "ping: local error: message too long, mtu={limit}"
  echo "1 packets transmitted, 0 received, +1 errors, 100% packet loss"
  status=1
else
  echo "$total bytes from 10.10.60.1: icmp_seq=1 ttl=64 time=0.1 ms"
  status=0
fi
printf '\n@nico-pre-exit=%s@\n' "$status" >&2"#
        );
        probe::write_script(&path, &body);
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example site: every segment is probed over SSH from its vantage
    /// point at its own MTU; a link that carries less than a segment's MTU fails naming the
    /// segment and the size that passes; and without a BMC probe host the BMC segments are
    /// deferred in the result of the others.
    #[test]
    fn the_check_probes_each_segment_and_defers_the_rest() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            // A link that carries everything the segments ask for.
            let runner = probe_host(dir.path(), 9000);
            let outcome = check(ctx.sd, &runner).unwrap();
            // The BMC probe host is in one BMC segment: the other two are named, not measured.
            assert_eq!(
                outcome,
                Outcome::Pass(
                    "3 segments: each carries its MTU (1500, 9000); deferred: controlPlaneOob \
                     (hosts.bmcProbeHost 10.10.250.20 is not in 10.10.248.48/28), managedHostBmc \
                     dc1-m02-ipmitor-01 (hosts.bmcProbeHost 10.10.250.20 is not in 10.10.250.128/25)"
                        .to_string()
                )
            );

            // A link that carries 1500: the 9000-byte segments fail, each naming what passes, and
            // the 1500-byte ones do not.
            let runner = probe_host(dir.path(), 1500);
            let outcome = probe::with_test_runner(runner, || run(ctx).unwrap());
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}");
            };
            assert!(
                observed.contains("admin from probeHosts.admin 10.10.60.250: a 9000-byte do-not-fragment packet to 10.10.60.1 is dropped, 1500 passes"),
                "{observed}"
            );
            assert!(observed.contains("hostInband rack1"), "{observed}");
            assert!(
                !observed.contains("controlPlaneOob from"),
                "a 1500-byte segment is not a failure: {observed}"
            );
        });

        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "  bmcProbeHost: 10.10.250.20",
            "  # no bmcProbeHost",
        );
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, &probe_host(dir.path(), 9000)).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}");
            };
            assert!(text.starts_with("2 segments:"), "{text}");
            assert!(
                text.contains("deferred: controlPlaneOob (no hosts.bmcProbeHost), managedHostBmc dc1-m01-ipmitor-01 (no hosts.bmcProbeHost)"),
                "{text}"
            );
        });
    }

    /// With no vantage point stated for any segment the check is skipped and says why; a probe
    /// host that cannot run `ping` is an error, not a pass.
    #[test]
    fn nothing_to_probe_from_is_a_skip_and_a_missing_ping_is_an_error() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            // Without probeHosts and bmcProbeHost the example has no vantage point at all.
            let mut text = std::fs::read_to_string(ctx.site_def_path)
                .unwrap()
                .replacen("  bmcProbeHost: 10.10.250.20", "  # no bmcProbeHost", 1);
            let start = text
                .find("  probeHosts:")
                .expect("the example has probeHosts");
            let end = start + text[start..].find("  siteControllers:").unwrap();
            text.replace_range(start..end, "");
            let sd = crate::sitedef::parse(&text).expect("parses without probeHosts");
            let outcome = check(&sd, &Runner::default()).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(why) if why.contains("no hosts.probeHosts.admin")),
                "{outcome:?}"
            );

            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ssh");
            probe::write_script(
                &path,
                "echo 'sh: ping: not found' >&2; printf '\\n@nico-pre-exit=127@\\n' >&2",
            );
            let runner = Runner::default().with_ssh_program(path);
            let err = check(ctx.sd, &runner).unwrap_err().to_string();
            assert!(err.contains("`ping` is not installed there"), "{err}");
        });
    }
    /// A named MTU speaks for one hop: when a later hop carries less, the named size is not
    /// reported as passing, and the search goes on below it.
    #[test]
    fn a_named_mtu_that_a_later_hop_does_not_carry_is_not_reported() {
        let mut asked = Vec::new();
        let got = measure(9000, &mut |mtu| {
            asked.push(mtu);
            Ok(if mtu > 1500 {
                // The local link names 1500.
                Answer::TooLong(Some(1500))
            } else if mtu > 1400 {
                // A router further on drops anything above 1400, and says nothing.
                Answer::NoReply
            } else {
                Answer::Reply
            })
        });
        assert_eq!(got, Ok(Measured::Largest(1400)), "{asked:?}");
        assert!(
            asked.contains(&1500),
            "the named size was probed: {asked:?}"
        );
    }

    /// A probe host measures only the segment whose prefix holds its address: the others it could
    /// only reach by routing are named and left unmeasured.
    #[test]
    fn a_probe_host_measures_only_the_segment_it_is_in() {
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "  bmcProbeHost: 10.10.250.20",
            "  bmcProbeHost: 10.10.250.140",
        );
        example.with_ctx(|ctx| {
            let got: Vec<(String, bool)> = segments(ctx.sd)
                .into_iter()
                .map(|s| (s.name, s.vantage.is_some()))
                .collect();
            assert_eq!(
                got,
                [
                    ("admin".to_string(), true),
                    ("controlPlaneOob".to_string(), false),
                    ("managedHostBmc dc1-m01-ipmitor-01".to_string(), false),
                    ("managedHostBmc dc1-m02-ipmitor-01".to_string(), true),
                    ("hostInband rack1".to_string(), true),
                ]
            );
            let m01 = &segments(ctx.sd)[2];
            assert_eq!(
                m01.missing,
                "hosts.bmcProbeHost 10.10.250.140 is not in 10.10.250.0/25"
            );
        });
    }
}
