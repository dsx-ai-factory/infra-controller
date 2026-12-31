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

//! `fabric.dhcp.api-path`: a relayed DHCP request from a site controller reaches the NICo DHCP server,
//! and the server's Kea hook reaches the NICo API; the two are told apart.
//!
//! The first site controller sends DHCPDISCOVERs to the DHCP VIP as a relay agent would, in two steps:
//!
//! 1. One packet whose vendor class (option 60) is not valid UTF-8. The hook rejects it before it
//!    calls the API and logs "Invalid UTF-8 byte string for vendor_class", at once, with the index
//!    of the first bad byte. The packet's own index (a number of its own, the bad bytes placed
//!    after that many good ones) ties the line to the packet: a line with that index in the
//!    `nico-dhcp` pod's log shows the packet reached the DHCP server. A packet that leaves no such
//!    line is reported and goes no further.
//! 2. Once the server was reached, a few packets whose relay address (`giaddr`) is a
//!    TEST-NET address that no segment of the site definition contains. The hook calls the API, the API refuses the
//!    request ("No network segment defined for relay addresses") and the hook drops it, so nothing
//!    is allocated and no interface is created. The log line for each packet, found by its MAC,
//!    carries the API's gRPC status: a status means the API answered; a transport, TLS or timeout
//!    error, or no line within the hook's own timeouts, means the DHCP pod cannot reach the API.
//!
//! Nothing comes back to the sender; the evidence is the log, read with `kubectl` on a site
//! controller. The check is run from a site controller, so it also shows the path from it to the VIP
//! over UDP 67 (a controller that holds the VIP, or runs the DHCP pod, may send without the
//! packet leaving the node).

use std::hash::{BuildHasher, Hasher, RandomState};
use std::net::{IpAddr, Ipv4Addr};
use std::time::{SystemTime, UNIX_EPOCH};

use eyre::eyre;

use super::frr::Sections;
use super::vantage::vantages;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::{Namespace, SiteController, SiteDef};

/// The relay addresses the packets may carry, one of the documentation blocks (TEST-NET-1, -2 and
/// -3) that no segment of the site is expected to have. The first that no segment of the site
/// definition contains is used, since Core takes a segment whose prefix contains the relay address
/// and would allocate for it. The site definition is the one source: that the Core TOML agrees with
/// it is the `config` checks' business, and a segment made in Core after bootstrap, through the
/// API, is not seen.
const GIADDRS: [&str; 3] = ["192.0.2.1", "198.51.100.1", "203.0.113.1"];

/// The prefixes of the segments the site definition states.
fn segment_prefixes(sd: &SiteDef) -> Vec<ipnet::IpNet> {
    let segments = &sd.network.segments;
    let mut prefixes = vec![segments.admin.prefix];
    prefixes.extend(segments.control_plane_oob.iter().map(|s| s.prefix));
    prefixes.extend(segments.managed_host_bmc.iter().map(|s| s.prefix));
    prefixes.extend(segments.host_inband.iter().map(|s| s.prefix));
    prefixes
}

/// The relay address of the packets: the first of [`GIADDRS`] that no segment of the site
/// definition contains.
fn relay_address(sd: &SiteDef) -> Option<&'static str> {
    first_free_relay(&segment_prefixes(sd))
}

/// The first of [`GIADDRS`] that none of `prefixes` contains.
fn first_free_relay(prefixes: &[ipnet::IpNet]) -> Option<&'static str> {
    GIADDRS.iter().copied().find(|candidate| {
        candidate
            .parse::<IpAddr>()
            .is_ok_and(|address| !prefixes.iter().any(|p| p.contains(&address)))
    })
}

/// Packets per site controller in the second step, each from its own MAC.
const PER_VANTAGE: usize = 2;
/// The DHCP server port.
const PORT: &str = "67";
/// Seconds the first step waits after its packet, for the hook to log it.
const REACH_SETTLE: u64 = 3;
/// The seconds of log the read before a packet starts from. A line is the packet's own by its
/// index and the count before the packet is what a line from a run before this one is taken away
/// by.
pub(in crate::checklists) const REACH_WINDOW: u64 = 60;

/// Where the log a read counts starts. The read before a packet takes its start from the clock of
/// the site controller; the read after the packet is given that same instant, so both count the
/// same part of the log and a line cannot enter or leave the count only because the window moved.
pub(in crate::checklists) enum Since {
    /// This many seconds before now.
    Ago(u64),
    /// This instant, as the first read printed it (an RFC 3339 time).
    At(String),
}

impl Since {
    /// The shell that sets `since` to the instant.
    fn shell(&self) -> String {
        match self {
            Since::Ago(seconds) => format!(
                "since=$(date -u -d \"@$(( $(date +%s) - {seconds} ))\" +%Y-%m-%dT%H:%M:%SZ)"
            ),
            Since::At(instant) => format!("since='{instant}'"),
        }
    }
}

/// The instant a read started its log from, as it printed it, when it is a time and nothing else:
/// it goes into a shell command, so only the characters of a time are accepted.
pub(in crate::checklists) fn reach_since(sections: &Sections) -> Option<String> {
    let text = sections.get("since")?.trim();
    (text.len() >= 20
        && text
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | ':' | 'T' | 'Z' | '.')))
    .then(|| text.to_string())
}
/// The most a marker can be: the vendor class carries that many good bytes and then the bad ones,
/// and an option is 255 bytes at most.
const MARKER_MAX: u32 = 200;

const API_WAIT: u32 = 15;
/// The line the hook logs for a vendor class that is not UTF-8.
pub(in crate::checklists) const REACH_LINE: &str = "Invalid UTF-8 byte string for vendor_class";

/// The program a site controller runs: `python3 -c SENDER <server> <port> <giaddr> <mode> <mac>...`.
/// One DHCPDISCOVER per MAC, relayed (hops 1, `giaddr`, Option 82), from source port 67 when it
/// can be bound and from any port when not; `mode` `invalid-vendor:<n>` adds a vendor class of
/// `n` good bytes and then bytes that are not UTF-8, so the hook's line names index `n`. It prints
/// `sent <mac>` for each.
const SENDER: &str = r#"
import socket, struct, sys
server, port, giaddr, mode, *macs = sys.argv[1:]
kind, _, at = mode.partition(":")
def opt(c, d):
    return bytes([c, len(d)]) + d
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
try:
    s.bind(("", 67))
except OSError:
    pass
for m in macs:
    mac = bytes.fromhex(m.replace(":", ""))
    xid = int.from_bytes(mac[2:], "big")
    head = struct.pack("!BBBBIHH4s4s4s4s16s64s128s", 1, 1, 6, 1, xid, 0, 0, bytes(4), bytes(4), bytes(4), socket.inet_aton(giaddr), mac + bytes(10), bytes(64), bytes(128))
    vendor = opt(60, b"A" * int(at or 0) + b"\xff\xfe\xfd") if kind == "invalid-vendor" else b""
    body = opt(53, bytes([1])) + opt(55, bytes([1, 3, 6, 15, 42, 66, 67])) + vendor + opt(82, opt(1, b"nico-pre") + opt(2, b"nico-pre")) + bytes([255])
    s.sendto(head + bytes([99, 130, 83, 99]) + body, (server, int(port)))
    print("sent " + m)
"#;

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    check(ctx.sd, &probe::shared())
}

/// `count` distinct MACs, locally administered (`02:...`) so no vendor owns them.
pub(in crate::checklists) fn random_macs(count: usize) -> Vec<String> {
    let state = RandomState::new();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    (0..count)
        .map(|i| {
            let mut h = state.build_hasher();
            h.write_usize(i);
            h.write_u128(nanos);
            let v = h.finish().to_be_bytes();
            format!(
                "02:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                v[3], v[4], v[5], v[6], v[7]
            )
        })
        .collect()
}

/// `count` markers for the packets of the first step: the index at which the vendor class of a
/// packet turns bad, which the hook's line repeats. They are distinct as far as there are
/// distinct ones ([`MARKER_MAX`]); beyond that they are used again in turn, which is sound since
/// each packet is read by the count of its marker before and after it, one packet at a time.
pub(in crate::checklists) fn random_markers(count: usize) -> Vec<u32> {
    let state = RandomState::new();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut markers: Vec<u32> = Vec::new();
    let mut i = 0;
    while markers.len() < count.min(MARKER_MAX as usize) {
        let mut h = state.build_hasher();
        h.write_usize(i);
        h.write_u128(nanos);
        let marker = u32::try_from(h.finish() % u64::from(MARKER_MAX)).unwrap_or(0) + 1;
        if !markers.contains(&marker) {
            markers.push(marker);
        }
        i += 1;
    }
    let distinct = markers.clone();
    markers.extend(
        distinct
            .iter()
            .cycle()
            .take(count.saturating_sub(distinct.len())),
    );
    markers
}

/// The script a site controller runs for the first step: the DHCP pods of `namespace`, then the
/// number of "not
/// UTF-8" lines with index `marker` they logged since `since`. With `settle`
/// it first waits for the hook to log the packet just sent; without it, it only lists the pods. A
/// pod whose logs cannot be read is not counted as having none: the `logs` section carries the
/// failure.
pub(in crate::checklists) fn reach_script(
    namespace: &Namespace,
    settle: bool,
    since: &Since,
    marker: u32,
) -> String {
    let wait = if settle {
        format!("sleep {REACH_SETTLE}\n")
    } else {
        String::new()
    };
    let since = since.shell();
    format!(
        "{since}\n\
         {wait}out=$(kubectl -n {namespace} get pods -o name 2>&1); st=$?\n\
         echo '@@nico-pre:pods@@'; printf '%s\\nstatus=%s\\n' \"$out\" \"$st\"\n\
         echo '@@nico-pre:since@@'; echo \"$since\"\n\
         [ \"$st\" = 0 ] || exit 0\n\
         n=0; fail=0; why=\n\
         for p in $(printf '%s\\n' \"$out\" | grep -E 'nico-dhcp|carbide-dhcp'); do\n\
         l=$(kubectl -n {namespace} logs \"$p\" --since-time=\"$since\" 2>&1); ls=$?\n\
         if [ \"$ls\" != 0 ]; then fail=$ls; why=$(printf '%s' \"$l\" | head -n 1); continue; fi\n\
         c=$(printf '%s\\n' \"$l\" | grep -c -E '{REACH_LINE}.*from index {marker}([^0-9]|$)')\n\
         n=$((n+c))\n\
         done\n\
         echo '@@nico-pre:reach@@'; echo \"$n\"\n\
         echo '@@nico-pre:logs@@'; printf '%s\\nstatus=%s\\n' \"$why\" \"$fail\"\n"
    )
}

/// The script a site controller runs for the second step, once the packets are sent: it polls
/// until every MAC has an error line or [`API_WAIT`] seconds have passed, then prints the logs of
/// the DHCP pods of `namespace` cut to the lines that name one of the MACs, each pod under a
/// `@@nico-pre:` line.
fn log_script(namespace: &Namespace, macs: &[String]) -> String {
    let pattern = macs.join("|");
    let expected = macs.len();
    format!(
        "out=$(kubectl -n {namespace} get pods -o name 2>&1); st=$?\n\
         echo '@@nico-pre:pods@@'; printf '%s\\nstatus=%s\\n' \"$out\" \"$st\"\n\
         [ \"$st\" = 0 ] || exit 0\n\
         pods=$(printf '%s\\n' \"$out\" | grep -E 'nico-dhcp|carbide-dhcp')\n\
         i=0\n\
         while [ $i -lt {API_WAIT} ]; do\n\
         n=0\n\
         for p in $pods; do\n\
         c=$(kubectl -n {namespace} logs \"$p\" --since=5m 2>&1 | grep -i -E '{pattern}' | grep -c 'machine discovery')\n\
         n=$((n+c))\n\
         done\n\
         [ \"$n\" -ge {expected} ] && break\n\
         i=$((i+1)); sleep 1\n\
         done\n\
         fail=0; why=\n\
         for p in $pods; do\n\
         echo \"@@nico-pre:log:$p@@\"\n\
         l=$(kubectl -n {namespace} logs \"$p\" --since=5m 2>&1); ls=$?\n\
         if [ \"$ls\" != 0 ]; then fail=$ls; why=$(printf '%s' \"$l\" | head -n 1); continue; fi\n\
         printf '%s\\n' \"$l\" | grep -i -E '{pattern}'\n\
         done\n\
         echo '@@nico-pre:logs@@'; printf '%s\\nstatus=%s\\n' \"$why\" \"$fail\"\n"
    )
}

/// What the hook's log line for one packet says about the API.
#[derive(Debug, Clone, PartialEq)]
enum Answer {
    /// The API answered with a gRPC status (any status that is not a failure to get through).
    Answered { code: String, message: String },
    /// The hook could not get an answer: a transport, TLS, timeout or authentication error.
    Failed(String),
}

/// gRPC status codes that say the request did not get through to the API's handler.
const NOT_THROUGH: [&str; 4] = [
    "Unavailable",
    "DeadlineExceeded",
    "Unauthenticated",
    "PermissionDenied",
];

/// The part of `text` after `start`, up to `end`.
fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let rest = text.split_once(start)?.1;
    Some(rest.split_once(end).map_or(rest, |(v, _)| v))
}

/// Reads one log line that names a packet's MAC. Only the hook's "Error getting info back from the
/// machine discovery" line says what the API did; any other line is not an answer.
fn judge_line(line: &str) -> Option<Answer> {
    if !line.contains("Error getting info back from the machine discovery") {
        return None;
    }
    let err = between(line, " err=", " api_url=").unwrap_or("").trim();
    match between(line, "Status { code: ", ",") {
        Some(code) if !NOT_THROUGH.contains(&code) => Some(Answer::Answered {
            code: code.to_string(),
            message: between(line, "message: \"", "\"").unwrap_or("").to_string(),
        }),
        Some(code) => Some(Answer::Failed(format!(
            "the API's status was {code}: {}",
            between(line, "message: \"", "\"").unwrap_or(err)
        ))),
        None => Some(Answer::Failed(err.to_string())),
    }
}

/// The answer for one MAC from the sections of the DHCP pods' logs: the pod and the answer.
fn find_answer<'a>(sections: &'a Sections, mac: &str) -> Option<(&'a str, Answer)> {
    sections
        .entries()
        .iter()
        .filter_map(|(label, text)| Some((label.strip_prefix("log:")?, text)))
        .find_map(|(pod, text)| {
            text.lines()
                .filter(|l| l.to_ascii_lowercase().contains(mac))
                .find_map(judge_line)
                .map(|a| (pod, a))
        })
}

/// One site controller's packets of the second step.
struct Sent {
    vantage: String,
    macs: Vec<String>,
}

/// What a site controller's send said: the MACs it delivered, or why it could not send.
fn send(
    runner: &Runner,
    target: &Target,
    vip: &str,
    giaddr: &str,
    mode: &str,
    macs: &[String],
) -> Result<Vec<String>, String> {
    let mut argv: Vec<&str> = vec!["python3", "-c", SENDER, vip, PORT, giaddr, mode];
    argv.extend(macs.iter().map(String::as_str));
    let out = runner.run(target, &argv, None).map_err(|e| e.to_string())?;
    if out.status == 127 {
        return Err("`python3` is not installed there".to_string());
    }
    let text = out.stdout_text();
    let delivered: Vec<String> = macs
        .iter()
        .filter(|m| text.lines().any(|l| l.trim() == format!("sent {m}")))
        .cloned()
        .collect();
    if delivered.len() != macs.len() {
        let why = out
            .stderr_text()
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no output")
            .to_string();
        return Err(format!("could not send the packets ({why})"));
    }
    Ok(delivered)
}

/// Runs `script` on the first site controller that can list the pods; the controller's name and
/// what it printed. A controller that cannot is passed over, and none that can is an error.
pub(in crate::checklists) fn read_logs<'a>(
    runner: &Runner,
    controllers: &'a [SiteController],
    script: &str,
) -> Result<(&'a str, Sections), String> {
    let mut unread = Vec::new();
    for sc in controllers {
        let target = Target::Ssh(sc.host_name.clone());
        match super::kube::read(runner, &target, script) {
            Ok(sections) => match super::kube::value(&sections, "pods") {
                Ok(_) => match logs_unreadable(&sections) {
                    None => return Ok((sc.host_name.as_str(), sections)),
                    Some(e) => unread.push(format!(
                        "{}: cannot read the DHCP pods' logs with kubectl: {e}",
                        sc.host_name
                    )),
                },
                Err(e) => unread.push(format!(
                    "{}: cannot list the pods with kubectl: {e}",
                    sc.host_name
                )),
            },
            Err(e) => unread.push(format!("{}: {e}", sc.host_name)),
        }
    }
    Err(format!(
        "could not read the DHCP pods' logs from {}",
        unread.join("; ")
    ))
}

/// Why the DHCP pods' logs could not be read, when a `logs` section says a read failed: a
/// controller denied `pods/log` finds no line in them, and that says nothing about the packet.
fn logs_unreadable(sections: &Sections) -> Option<String> {
    // Both scripts end with the footer: without it the output was cut (or the script stopped),
    // and what is left is partial evidence, so another controller is tried.
    if sections.get("logs").is_none() {
        return Some("the read is incomplete: its status line is missing".to_string());
    }
    super::kube::value(sections, "logs").err()
}

/// The number of "not UTF-8" lines and the number of DHCP pods a reach read found.
pub(in crate::checklists) fn reach_count(sections: &Sections) -> (u64, usize) {
    let count = sections
        .get("reach")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let pods = super::kube::value(sections, "pods").map_or(0, |v| {
        v.lines()
            .filter(|l| l.contains("nico-dhcp") || l.contains("carbide-dhcp"))
            .count()
    });
    (count, pods)
}

fn check(sd: &SiteDef, runner: &Runner) -> eyre::Result<Outcome> {
    let vip = sd.network.service_vips.dhcp;
    let IpAddr::V4(vip) = vip else {
        return Ok(Outcome::Skip(
            "serviceVips.dhcp is an IPv6 address: only DHCPv4 is probed".to_string(),
        ));
    };
    let controllers = &sd.hosts.site_controllers;
    if controllers.is_empty() {
        return Ok(Outcome::Skip("no site controller stated".to_string()));
    }
    let namespace = &sd.site.namespace;
    let (vantages, deferred) = vantages(sd);
    if vantages.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no vantage point stated: {}",
            deferred.join(", ")
        )));
    }
    let vip_text = vip.to_string();
    let Some(giaddr) = relay_address(sd) else {
        return Err(eyre!(
            "every relay address the probe may use (192.0.2.1, 198.51.100.1, 203.0.113.1) is inside \
             a segment of the site definition, and an address would be allocated for it: nothing \
             was sent"
        ));
    };

    // First step: one packet per site controller the hook rejects at once, each with a marker of
    // its own; a line with the marker in the log shows it reached the server. The first read only
    // finds the pods.
    let markers = random_markers(vantages.len());
    let (from, first) = read_logs(
        runner,
        controllers,
        &reach_script(namespace, false, &Since::Ago(REACH_WINDOW), 0),
    )
    .map_err(|e| eyre!(e))?;
    let (_, pods) = reach_count(&first);
    if pods == 0 {
        return Ok(Outcome::Fail {
            observed: format!("no nico-dhcp pod in {namespace} (read from {from})"),
            fix: "deploy Core (`setup.sh` phase 6) and run this again with the DHCP server up"
                .to_string(),
        });
    }
    let mut cannot_send = Vec::new();
    let mut not_reached: Vec<String> = Vec::new();
    let mut reached = Vec::new();
    for (v, marker) in vantages.iter().zip(&markers) {
        // The count of the marker before the packet: a line a run before this one left with the
        // same marker, still within the window, is not this packet's.
        let (_, before) = read_logs(
            runner,
            controllers,
            &reach_script(namespace, false, &Since::Ago(REACH_WINDOW), *marker),
        )
        .map_err(|e| eyre!(e))?;
        let (seen, _) = reach_count(&before);
        // The read after the packet starts its log where this one did.
        let Some(since) = reach_since(&before) else {
            return Err(eyre!(
                "the read before the packet did not say where its log starts"
            ));
        };
        let mac = random_macs(1);
        if let Err(e) = send(
            runner,
            &v.target,
            &vip_text,
            giaddr,
            &format!("invalid-vendor:{marker}"),
            &mac,
        ) {
            cannot_send.push(format!("{}: {e}", v.name));
            continue;
        }
        let (_, after) = read_logs(
            runner,
            controllers,
            &reach_script(namespace, true, &Since::At(since), *marker),
        )
        .map_err(|e| eyre!(e))?;
        let (count, _) = reach_count(&after);
        if count > seen {
            reached.push(v);
        } else {
            not_reached.push(v.name.clone());
        }
    }
    if !cannot_send.is_empty() {
        return Err(eyre!("could not send from {}", cannot_send.join("; ")));
    }

    // Second step, for the site controllers that reached the server: packets the API refuses.
    let mut sent: Vec<Sent> = Vec::new();
    for v in reached {
        let macs = random_macs(PER_VANTAGE);
        match send(runner, &v.target, &vip_text, giaddr, "plain", &macs) {
            Ok(delivered) => sent.push(Sent {
                vantage: v.name.clone(),
                macs: delivered,
            }),
            Err(e) => cannot_send.push(format!("{}: {e}", v.name)),
        }
    }
    if !cannot_send.is_empty() {
        return Err(eyre!("could not send from {}", cannot_send.join("; ")));
    }
    let sections = if sent.is_empty() {
        Sections::default()
    } else {
        let all: Vec<String> = sent.iter().flat_map(|s| s.macs.clone()).collect();
        read_logs(runner, controllers, &log_script(namespace, &all))
            .map_err(|e| eyre!(e))?
            .1
    };
    Ok(judge(&sent, &not_reached, &sections, vip, from))
}

/// Judges the two steps: the site controllers whose first packet left no line (`not_reached`), and what
/// the DHCP pods' logs say about the packets `sent` by the others.
fn judge(
    sent: &[Sent],
    not_reached: &[String],
    sections: &Sections,
    vip: Ipv4Addr,
    from: &str,
) -> Outcome {
    let all: usize = sent.iter().map(|s| s.macs.len()).sum();
    let mut fails: Vec<String> = not_reached
        .iter()
        .map(|v| {
            format!(
                "{v}: its packet never reached the DHCP server (no \"{REACH_LINE}\" line with its own index in the nico-dhcp log) sent to {vip}:{PORT}"
            )
        })
        .collect();
    let mut warns = Vec::new();
    let mut answered = Vec::new();
    for s in sent {
        let mut missing = Vec::new();
        for mac in &s.macs {
            match find_answer(sections, mac) {
                Some((pod, Answer::Answered { code, message })) => {
                    answered.push(format!("{pod}: {code} {message}"));
                }
                Some((pod, Answer::Failed(why))) => {
                    fails.push(format!(
                        "{}: the DHCP server received the packet ({mac}) but its hook could not reach the API on {pod}: {why}",
                        s.vantage
                    ));
                }
                None => missing.push(mac.clone()),
            }
        }
        if missing.len() == s.macs.len() {
            // The first packet shows only its own delivery: two lost datagrams look the same as a
            // hook that is stuck on the API, so the API is not blamed without a line from the hook.
            warns.push(format!(
                "{}: the first packet reached the DHCP server, but neither second-step packet ({}) left a line in the nico-dhcp log within {API_WAIT} seconds: the packets were lost or the hook is slow to answer, which this run cannot tell apart",
                s.vantage,
                missing.join(", ")
            ));
        } else if !missing.is_empty() {
            warns.push(format!(
                "{}: one packet ({}) has no answer from the API in the nico-dhcp log",
                s.vantage,
                missing.join(", ")
            ));
        }
    }
    if !fails.is_empty() {
        return Outcome::Fail {
            observed: fails.join("; "),
            fix: format!(
                "for a packet that never arrived: the route from that site controller to {vip} and UDP 67 (`fabric.vip.return-path`), and that nico-dhcp is running; \
                 for a hook that cannot reach the API: the nico-dhcp pod's DNS, route, network policy or certificate toward nico-api"
            ),
        };
    }
    if !warns.is_empty() {
        return Outcome::Warn {
            observed: warns.join("; "),
            fix: "run it again; if it repeats, read the nico-dhcp pod's log for the hook's lines and check its route to nico-api".to_string(),
        };
    }
    answered.sort();
    answered.dedup();
    Outcome::Pass(format!(
        "{all} packets from {} vantage point{} reached the DHCP server at {vip} and its hook reached the API ({}); logs read from {from}",
        sent.len(),
        if sent.len() == 1 { "" } else { "s" },
        answered.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::fabric::frr::fixture_section;
    use crate::fixture::Example;

    /// What the hook logged on nvex-lab (`nico-dhcp`, Kea with the NICo hook): a request with a
    /// vendor class that is not UTF-8, and one whose relay address the API has no segment for,
    /// each with the line `LOG_CARBIDE_PKT4_RECV` after it. Copied from the pod's log.
    const REAL: &str = include_str!("fixtures/nico-dhcp-log-linux.txt");

    fn real(heading: &str) -> String {
        fixture_section(REAL, heading)
    }

    /// The real lines read: a gRPC status from the API is an answer, with its code and message;
    /// the invalid-vendor-class line and the callout line say nothing about the API.
    #[test]
    fn real_log_lines_are_read() {
        let text = real("api refused the relay address");
        let answers: Vec<Answer> = text.lines().filter_map(judge_line).collect();
        assert_eq!(
            answers,
            [Answer::Answered {
                code: "Internal".to_string(),
                message:
                    "Internal error: No network segment defined for relay addresses: [192.0.2.1]"
                        .to_string()
            }]
        );
        assert!(
            real("invalid vendor class")
                .lines()
                .all(|l| judge_line(l).is_none())
        );
    }

    /// Lines for a hook that cannot get through (written by hand: no such failure was captured):
    /// an error that is no gRPC status, and statuses that say the request did not reach the
    /// handler, are failures; any other status is an answer.
    #[test]
    fn a_hook_that_cannot_get_through_is_a_failure() {
        let line = |err: &str| {
            format!(
                "2026-12-10 22:29:08.865 ERROR [kea-dhcp4.carbide-rust/8.1] LOG_CARBIDE_GENERIC Carbide: crates/dhcp/src/discovery.rs:487:dhcp::discovery - Error getting info back from the machine discovery: mac=02:AA:BB:CC:DD:EE addr=192.0.2.1 err={err} api_url=https://nico-api.nico-system.svc.cluster.local:1079"
            )
        };
        let transport = judge_line(&line(
            "unable to discover machine via Carbide: transport error",
        ));
        assert_eq!(
            transport,
            Some(Answer::Failed(
                "unable to discover machine via Carbide: transport error".to_string()
            ))
        );
        assert_eq!(
            NOT_THROUGH,
            [
                "Unavailable",
                "DeadlineExceeded",
                "Unauthenticated",
                "PermissionDenied"
            ]
        );
        for code in NOT_THROUGH {
            let l = line(&format!(
                "unable to discover machine via Carbide: Status {{ code: {code}, message: \"x y\", metadata: MetadataMap {{ headers: {{}} }} }}"
            ));
            assert!(
                matches!(judge_line(&l), Some(Answer::Failed(w)) if w.contains(code) && w.contains("x y")),
                "{code}"
            );
        }
        let ok = line(
            "unable to discover machine via Carbide: Status { code: NotFound, message: \"no\", metadata: MetadataMap { headers: {} } }",
        );
        assert!(
            matches!(judge_line(&ok), Some(Answer::Answered { code, .. }) if code == "NotFound")
        );
    }

    /// The MACs are distinct, locally administered unicast, in the form the log prints (the log
    /// upper-cases them, which the match ignores).
    #[test]
    fn the_macs_are_distinct_and_locally_administered() {
        let macs = random_macs(6);
        let mut unique = macs.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 6, "{macs:?}");
        for m in &macs {
            assert!(
                m.len() == 17
                    && m.starts_with("02:")
                    && m.chars()
                        .all(|c| c == ':' || c.is_ascii_digit() || ('a'..='f').contains(&c)),
                "{m}"
            );
        }
        let again = random_macs(6);
        assert!(
            macs.iter().all(|m| !again.contains(m)),
            "{macs:?} {again:?}"
        );
    }

    /// The scripts hold what the check means: the namespace, the pod pattern, the count of the
    /// "not UTF-8" lines over two minutes (with a pause only after the packet), and the poll of
    /// the second step with its limit and the MACs it greps for.
    #[test]
    fn the_scripts_are_what_the_check_means() {
        let namespace = Namespace::default();
        let before = reach_script(&namespace, false, &Since::Ago(60), 7);
        let after = reach_script(
            &namespace,
            true,
            &Since::At("2026-12-16T10:00:00Z".to_string()),
            7,
        );
        // The read before the packet starts its log 60 seconds back, by the controller's clock; the
        // read after it is given that instant, so both count the same part of the log. The log
        // read keeps its status apart from the count.
        assert!(
            before.contains("since=$(date -u -d \"@$(( $(date +%s) - 60 ))\"")
                && before.contains("--since-time=\"$since\""),
            "{before}"
        );
        assert!(
            after.starts_with("since='2026-12-16T10:00:00Z'\n")
                && after.contains("--since-time=\"$since\""),
            "{after}"
        );
        // The instant the first read printed is read back only when it is a time: it goes into a
        // shell command.
        let printed =
            |text: &str| reach_since(&Sections::parse(&format!("@@nico-pre:since@@\n{text}\n")));
        assert_eq!(
            printed("2026-12-16T09:59:00Z").as_deref(),
            Some("2026-12-16T09:59:00Z")
        );
        assert_eq!(printed("2026-12-16T09:59:00Z'; rm -rf /; '"), None);
        assert_eq!(printed("soon"), None);
        assert_eq!(reach_since(&Sections::default()), None);
        for want in [
            "kubectl -n nico-system get pods -o name",
            "grep -E 'nico-dhcp|carbide-dhcp'",
            "grep -c -E 'Invalid UTF-8 byte string for vendor_class.*from index 7([^0-9]|$)'",
            "if [ \"$ls\" != 0 ]; then fail=$ls;",
            "echo '@@nico-pre:reach@@'; echo \"$n\"",
            "echo '@@nico-pre:logs@@'",
        ] {
            assert!(before.contains(want), "{want}: {before}");
            assert!(after.contains(want), "{want}: {after}");
        }
        assert!(!before.contains("sleep"), "{before}");
        assert!(after.contains("\nsleep 3\n"), "{after}");

        let s = log_script(
            &namespace,
            &[
                "02:aa:bb:cc:dd:ee".to_string(),
                "02:11:22:33:44:55".to_string(),
            ],
        );
        for want in [
            "kubectl -n nico-system get pods -o name",
            "grep -E 'nico-dhcp|carbide-dhcp'",
            "while [ $i -lt 15 ]",
            "[ \"$n\" -ge 2 ] && break",
            "kubectl -n nico-system logs \"$p\" --since=5m 2>&1 | grep -i -E '02:aa:bb:cc:dd:ee|02:11:22:33:44:55' | grep -c 'machine discovery'",
            "l=$(kubectl -n nico-system logs \"$p\" --since=5m 2>&1); ls=$?",
            "printf '%s\\n' \"$l\" | grep -i -E '02:aa:bb:cc:dd:ee|02:11:22:33:44:55'\n",
            "echo '@@nico-pre:logs@@'",
        ] {
            assert!(s.contains(want), "{want}: {s}");
        }
    }

    /// The program run here against a local socket: one DISCOVER per MAC, relayed with the relay
    /// address and Option 82, `sent <mac>` printed for each; the mode `invalid-vendor` adds a
    /// vendor class that is not UTF-8 and the mode `plain` does not. Skipped where `python3` is not.
    #[test]
    fn the_sender_builds_relayed_discovers() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        for mode in ["plain", "invalid-vendor:5"] {
            let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let port = socket.local_addr().unwrap().port().to_string();
            let macs = ["02:aa:bb:cc:dd:ee", "02:11:22:33:44:55"];
            let out = std::process::Command::new("python3")
                .args(["-c", SENDER, "127.0.0.1", &port, GIADDRS[0], mode])
                .args(macs)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            assert_eq!(
                text,
                "sent 02:aa:bb:cc:dd:ee\nsent 02:11:22:33:44:55\n",
                "{mode}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            for mac in macs {
                let mut buf = [0u8; 600];
                let n = socket.recv(&mut buf).unwrap();
                let d = &buf[..n];
                let want: Vec<u8> = mac
                    .split(':')
                    .map(|b| u8::from_str_radix(b, 16).unwrap())
                    .collect();
                assert_eq!(
                    (d[0], d[1], d[2], d[3]),
                    (1, 1, 6, 1),
                    "op, htype, hlen, hops"
                );
                assert_eq!(&d[24..28], &[192, 0, 2, 1], "giaddr");
                assert_eq!(&d[28..34], &want[..], "chaddr");
                assert_eq!(&d[236..240], &[99, 130, 83, 99], "magic cookie");
                assert_eq!(&d[240..243], &[53, 1, 1], "DHCPDISCOVER");
                let opts = &d[240..];
                // The vendor class that is not UTF-8, only in that mode: five good bytes and then
                // the bad ones, so the hook's line names index 5.
                let vendor = [60u8, 8, b'A', b'A', b'A', b'A', b'A', 0xff, 0xfe, 0xfd];
                assert_eq!(
                    opts.windows(vendor.len()).any(|w| w == vendor),
                    mode.starts_with("invalid-vendor"),
                    "{mode}"
                );
                // Option 82 with circuit id and remote id, then the end option.
                let tail = [
                    82u8, 20, 1, 8, b'n', b'i', b'c', b'o', b'-', b'p', b'r', b'e', 2, 8, b'n',
                    b'i', b'c', b'o', b'-', b'p', b'r', b'e', 255,
                ];
                assert!(opts.ends_with(&tail), "{opts:?}");
            }
        }
    }

    /// What a read of the "not UTF-8" count prints in the stand-in `ssh`.
    #[derive(Clone, Copy, PartialEq)]
    enum Reach {
        /// Every packet of the first step leaves a new line.
        Always,
        /// None does.
        Never,
        /// None does, and a line with the marker is there already: a run before this one left it.
        Stale,
    }

    /// The stand-in `ssh` for the whole check, as a builder.
    struct Stand<'a> {
        /// What the sender prints, when not `sent <mac>` for each MAC it was given.
        python_out: Option<&'a str>,
        /// The exit status of the sender.
        python_exit: i32,
        /// The sender prints only the first MAC it was given.
        one_mac: bool,
        /// What `sc1` prints for any `kubectl` read.
        sc1_out: Option<&'a str>,
        /// The DHCP pods' names, one per line.
        pods: &'a str,
        /// The log line printed for each MAC in the second step (`@MAC@` is the MAC upper-cased,
        /// as the log prints it); empty prints none.
        log_line: &'a str,
        reach: Reach,
    }

    impl Default for Stand<'_> {
        fn default() -> Self {
            Stand {
                python_out: None,
                python_exit: 0,
                one_mac: false,
                sc1_out: None,
                pods: "pod/nico-dhcp-68b588d8dc-7gkt2",
                log_line: REFUSED,
                reach: Reach::Always,
            }
        }
    }

    impl Stand<'_> {
        /// Builds the stand-in in a fresh state directory under `dir`, and returns the runner
        /// with the directory, where `modes` lists the mode of each send, in order.
        fn build(&self, dir: &std::path::Path) -> (Runner, std::path::PathBuf) {
            static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let state = dir.join(format!(
                "state{}",
                N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&state).unwrap();
            let path = dir.join("ssh");
            let macs = "grep -o -E '02(:[0-9a-f]{2}){5}' | sort -u";
            let python = match self.python_out {
                Some(o) => format!("cat <<'NICO_EOF'\n{o}\nNICO_EOF"),
                None if self.one_mac => format!(
                    "echo \"$*\" | {macs} | head -1 | while read m; do echo \"sent $m\"; done"
                ),
                None => format!("echo \"$*\" | {macs} | while read m; do echo \"sent $m\"; done"),
            };
            let sc1 = self.sc1_out.map_or(String::new(), |o| {
                format!("  *sc1*kubectl*) cat <<'NICO_EOF'\n{o}\nNICO_EOF\n;;\n")
            });
            let reach = match self.reach {
                Reach::Always => "always",
                Reach::Never => "never",
                Reach::Stale => "stale",
            };
            probe::write_script(
                &path,
                &format!(
                    "D='{state}'\n\
                     case \"$*\" in\n\
                     {sc1}  *kubectl*)\n\
                     \x20   case \"$*\" in\n\
                     \x20     *nico-pre:reach*)\n\
                     \x20       n=0\n\
                     \x20       case '{reach}' in stale) n=1;; esac\n\
                     \x20       case \"$*\" in\n\
                     \x20         *'sleep 3'*)\n\
                     \x20           echo \"$*\" | grep -o -E 'from index [0-9]+' | grep -o -E '[0-9]+' | head -1 >> \"$D/read_markers\"\n\
                     \x20           case '{reach}' in\n\
                     \x20             always) n=1;;\n\
                     \x20           esac;;\n\
                     \x20       esac\n\
                     \x20       echo '@@nico-pre:pods@@'; printf '%s\\nstatus=0\\n' '{pods}'\n\
                     \x20       echo '@@nico-pre:since@@'; echo '2026-12-16T10:00:00Z'\n\
                     \x20       echo '@@nico-pre:reach@@'; echo $n\n\
                     \x20       echo '@@nico-pre:logs@@'; echo 'status=0';;\n\
                     \x20     *)\n\
                     \x20       macs=$(echo \"$*\" | {macs})\n\
                     \x20       echo '@@nico-pre:pods@@'; printf '%s\\nstatus=0\\n' '{pods}'\n\
                     \x20       for p in {pods}; do\n\
                     \x20         echo \"@@nico-pre:log:$p@@\"\n\
                     \x20         for m in $macs; do M=$(echo \"$m\" | tr a-f A-F); sed \"s/@MAC@/$M/\" <<'NICO_EOF'\n\
                     {log_line}\n\
                     NICO_EOF\n\
                     \x20         done\n\
                     \x20       done\n\
                     \x20       echo '@@nico-pre:logs@@'; echo 'status=0';;\n\
                     \x20   esac;;\n\
                     \x20 *python3*)\n\
                     \x20   echo \"$*\" | tr -d \"'\" | grep -o -E '(invalid-vendor(:[0-9]+)?|plain) 02:' | head -1 | cut -d' ' -f1 | sed 's/:[0-9]*$//' >> \"$D/modes\"\n\
                     \x20   echo \"$*\" | tr -d \"'\" | grep -o -E 'invalid-vendor:[0-9]+' | cut -d: -f2 >> \"$D/sent_markers\"\n\
                     \x20   echo \"$*\" | tr -d \"'\" | grep -o -E '[0-9.]+ (invalid-vendor(:[0-9]+)?|plain) 02:' | head -1 | cut -d' ' -f1 >> \"$D/giaddrs\"\n\
                     \x20   {python}\n\
                     \x20   printf '\\n@nico-pre-exit={exit}@\\n' >&2\n\
                     \x20   exit 0;;\n\
                     esac\n\
                     printf '\\n@nico-pre-exit=0@\\n' >&2",
                    state = state.display(),
                    pods = self.pods,
                    log_line = self.log_line,
                    exit = self.python_exit,
                ),
            );
            (Runner::default().with_ssh_program(path), state)
        }
    }

    /// The relay addresses of the sends the stand-in saw, in order.
    fn giaddrs(state: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(state.join("giaddrs"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The modes of the sends the stand-in saw, in order.
    fn modes(state: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(state.join("modes"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    const REFUSED: &str = "2026-12-10 22:29:08.865 ERROR [kea-dhcp4.carbide-rust/8.132602258047488] LOG_CARBIDE_GENERIC Carbide: crates/dhcp/src/discovery.rs:487:dhcp::discovery - Error getting info back from the machine discovery: mac=@MAC@ addr=192.0.2.1 err=unable to discover machine via Carbide: Status { code: Internal, message: \"Internal error: No network segment defined for relay addresses: [192.0.2.1]\", metadata: MetadataMap { headers: {} }, source: None } api_url=https://nico-api.nico-system.svc.cluster.local:1079";
    const TRANSPORT: &str = "2026-12-10 22:29:08.865 ERROR [kea-dhcp4.carbide-rust/8.132602258047488] LOG_CARBIDE_GENERIC Carbide: crates/dhcp/src/discovery.rs:487:dhcp::discovery - Error getting info back from the machine discovery: mac=@MAC@ addr=192.0.2.1 err=unable to discover machine via Carbide: transport error api_url=https://nico-api.nico-system.svc.cluster.local:1079";

    /// The whole check over the example, in its two steps. Every site controller's first packet leaves
    /// a new line and every second-step packet an API status: a pass, with the first step sent
    /// before the second. A transport error fails naming the site controller and the pod. No new line
    /// after the first packet fails naming the site controller and skips its second step. A first
    /// packet seen but no API line fails as an API the hook cannot reach. No DHCP pod fails; a
    /// controller that cannot run `kubectl` is passed over for the next; none that can, a probe
    /// host that sends too few packets, and one without `python3` are errors.
    #[test]
    fn the_check_runs_both_steps_from_the_site_controller() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let run = |stand: Stand| {
                let (runner, state) = stand.build(dir.path());
                (check(ctx.sd, &runner), state)
            };

            let (outcome, state) = run(Stand::default());
            let outcome = outcome.unwrap();
            let Outcome::Pass(text) = outcome else {
                panic!("not a pass: {outcome:?}")
            };
            assert_eq!(
                text,
                "2 packets from 1 vantage point reached the DHCP server at 10.10.126.194 and its hook reached the API (pod/nico-dhcp-68b588d8dc-7gkt2: Internal Internal error: No network segment defined for relay addresses: [192.0.2.1]); logs read from sc1"
            );
            // The first step reaches every site controller before the second step starts.
            assert_eq!(modes(&state), ["invalid-vendor", "plain"]);
            assert_eq!(giaddrs(&state), ["192.0.2.1", "192.0.2.1"]);

            // The API cannot be reached: the DHCP server logged the packets, with a transport error.
            let (outcome, _) = run(Stand {
                log_line: TRANSPORT,
                ..Stand::default()
            });
            let Outcome::Fail { observed, fix } = outcome.unwrap() else {
                panic!("not a failure")
            };
            assert!(
                observed.starts_with("site controller sc1: the DHCP server received the packet (02:")
                    && observed.contains("its hook could not reach the API on pod/nico-dhcp-68b588d8dc-7gkt2: unable to discover machine via Carbide: transport error"),
                "{observed}"
            );
            assert!(fix.contains("toward nico-api"), "{fix}");

            // The first packet was seen, no line for the second step: two lost datagrams look
            // the same as a hook stuck on the API, so this is no evidence, a warning, and the
            // API is not blamed.
            let (outcome, state) = run(Stand {
                log_line: "",
                ..Stand::default()
            });
            let Outcome::Warn { observed, .. } = outcome.unwrap() else {
                panic!("not a warning")
            };
            assert!(
                observed.starts_with("site controller sc1: the first packet reached the DHCP server, but neither second-step packet (02:")
                    && observed.contains("which this run cannot tell apart")
                    && !observed.contains("cannot reach the API"),
                "{observed}"
            );
            assert_eq!(modes(&state).len(), 2);

            // No packet reached the server: the site controller is named, and no second step runs.
            let (outcome, state) = run(Stand {
                reach: Reach::Never,
                ..Stand::default()
            });
            let Outcome::Fail { observed, fix } = outcome.unwrap() else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                "site controller sc1: its packet never reached the DHCP server (no \"Invalid UTF-8 byte string for vendor_class\" line with its own index in the nico-dhcp log) sent to 10.10.126.194:67"
            );
            assert!(fix.contains("and UDP 67"), "{fix}");
            assert_eq!(modes(&state), ["invalid-vendor"]);

            // A line with the marker that was there before the packet is not evidence of it.
            let (outcome, _) = run(Stand {
                reach: Reach::Stale,
                ..Stand::default()
            });
            let Outcome::Fail { observed, .. } = outcome.unwrap() else {
                panic!("a stale line passed")
            };
            assert!(observed.contains("never reached the DHCP server"), "{observed}");

            // No DHCP pod at all.
            let (outcome, _) = run(Stand {
                pods: "",
                ..Stand::default()
            });
            let Outcome::Fail { observed, .. } = outcome.unwrap() else {
                panic!("not a failure")
            };
            assert!(observed.starts_with("no nico-dhcp pod in nico-system"), "{observed}");

            // `sc1` lists the pods but its output stops before the log status line (it was cut):
            // that is partial evidence, and `sc2` is asked.
            let (outcome, _) = run(Stand {
                sc1_out: Some("@@nico-pre:pods@@\npod/nico-dhcp-x\nstatus=0\n@@nico-pre:reach@@\n0"),
                ..Stand::default()
            });
            let Outcome::Pass(text) = outcome.unwrap() else {
                panic!("not a pass")
            };
            assert!(text.contains("logs read from sc2"), "{text}");

            // `sc1` cannot list the pods, or prints nothing: `sc2` is asked and named.
            for sc1 in [
                "@@nico-pre:pods@@\nsh: 1: kubectl: not found\nstatus=127",
                "",
                // `sc1` lists the pods but is denied their logs: that is not a pod with no lines.
                "@@nico-pre:pods@@\npod/nico-dhcp-x\nstatus=0\n@@nico-pre:reach@@\n0\n@@nico-pre:logs@@\nError from server (Forbidden): pods \"nico-dhcp-x\" is forbidden: cannot get resource \"pods/log\"\nstatus=1",
            ] {
                let (outcome, _) = run(Stand {
                    sc1_out: Some(sc1),
                    ..Stand::default()
                });
                let outcome = outcome.unwrap();
            let Outcome::Pass(text) = outcome else {
                panic!("not a pass: {outcome:?}")
            };
                assert!(text.ends_with("logs read from sc2"), "{text}");
            }

            // A site controller that sends only one of its two packets is an error.
            let (outcome, _) = run(Stand {
                one_mac: true,
                ..Stand::default()
            });
            let err = outcome.unwrap_err().to_string();
            assert!(err.contains("could not send the packets"), "{err}");

            // A site controller without `python3`.
            let (outcome, _) = run(Stand {
                python_out: Some("sh: 1: python3: not found"),
                python_exit: 127,
                ..Stand::default()
            });
            let err = outcome.unwrap_err().to_string();
            assert!(err.contains("`python3` is not installed there"), "{err}");

            // No controller can run `kubectl`: an error, not a pass.
            let broken = "@@nico-pre:pods@@\nsh: 1: kubectl: not found\nstatus=127";
            let (outcome, _) = run(Stand {
                sc1_out: Some(broken),
                pods: "",
                ..Stand::default()
            });
            // `sc1` fails and the others list no pod: a failure, not an error.
            assert!(matches!(outcome.unwrap(), Outcome::Fail { .. }));
            let script = "case \"$*\" in\n  *kubectl*) printf '@@nico-pre:pods@@\\nsh: 1: kubectl: not found\\nstatus=127\\n' ;;\nesac\nprintf '\\n@nico-pre-exit=0@\\n' >&2";
            probe::write_script(&dir.path().join("ssh"), script);
            let err = check(
                ctx.sd,
                &Runner::default().with_ssh_program(dir.path().join("ssh")),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("sc1: cannot list the pods with kubectl: sh: 1: kubectl: not found")
                    && err.contains("sc3:"),
                "{err}"
            );
        });
    }

    /// The judgment over the two steps: both packets answered passes, one missing warns, both
    /// missing fails as an API the hook cannot reach, a failed API fails naming the pod, a probe
    /// host whose first packet was not seen fails naming it, and no pod fails.
    #[test]
    fn the_judgment_follows_the_log() {
        let sent = |vantage: &str, a: &str, b: &str| Sent {
            vantage: vantage.to_string(),
            macs: vec![a.to_string(), b.to_string()],
        };
        let sections = |lines: &[(&str, &str)]| {
            let mut text = String::from("@@nico-pre:pods@@\npod/nico-dhcp-x\nstatus=0\n");
            for (pod, log) in lines {
                text.push_str(&format!("@@nico-pre:log:{pod}@@\n{log}\n"));
            }
            Sections::parse(&text)
        };
        let line = |mac: &str, err: &str| {
            format!(
                "2026-12-10 22:29:08.865 ERROR [kea-dhcp4.carbide-rust/8.1] LOG_CARBIDE_GENERIC Carbide: crates/dhcp/src/discovery.rs:487:dhcp::discovery - Error getting info back from the machine discovery: mac={} addr=192.0.2.1 err={err} api_url=https://nico-api:1079",
                mac.to_ascii_uppercase()
            )
        };
        let refused = "unable to discover machine via Carbide: Status { code: Internal, message: \"No network segment\", metadata: MetadataMap { headers: {} } }";
        let vip: Ipv4Addr = "10.10.126.194".parse().unwrap();
        let (a, b, c, d) = (
            "02:00:00:00:00:01",
            "02:00:00:00:00:02",
            "02:00:00:00:00:03",
            "02:00:00:00:00:04",
        );
        let both = [sent("admin", a, b), sent("bmc", c, d)];
        let all_logged = format!(
            "{}\n{}\n{}\n{}",
            line(a, refused),
            line(b, refused),
            line(c, refused),
            line(d, refused)
        );
        let one_pod = |log: &str| sections(&[("pod/nico-dhcp-x", log)]);

        let out = judge(&both, &[], &one_pod(&all_logged), vip, "sc1");
        assert_eq!(
            out,
            Outcome::Pass("4 packets from 2 vantage points reached the DHCP server at 10.10.126.194 and its hook reached the API (pod/nico-dhcp-x: Internal No network segment); logs read from sc1".to_string())
        );

        // The site controller's second packet has no answer: a lost datagram is possible.
        let partial = format!(
            "{}\n{}\n{}",
            line(a, refused),
            line(b, refused),
            line(c, refused)
        );
        let out = judge(&both, &[], &one_pod(&partial), vip, "sc1");
        assert!(
            matches!(&out, Outcome::Warn { observed, .. } if observed == "bmc: one packet (02:00:00:00:00:04) has no answer from the API in the nico-dhcp log"),
            "{out:?}"
        );

        // Neither packet of the site controller has an answer: no evidence either way, so a
        // warning that does not blame the API.
        let some = format!("{}\n{}", line(a, refused), line(b, refused));
        let out = judge(&both, &[], &one_pod(&some), vip, "sc1");
        assert!(
            matches!(&out, Outcome::Warn { observed, .. } if observed == "bmc: the first packet reached the DHCP server, but neither second-step packet (02:00:00:00:00:03, 02:00:00:00:00:04) left a line in the nico-dhcp log within 15 seconds: the packets were lost or the hook is slow to answer, which this run cannot tell apart"),
            "{out:?}"
        );

        // Two pods: a packet counts when either logged it.
        let out = judge(
            &both,
            &[],
            &sections(&[
                (
                    "pod/nico-dhcp-x",
                    &format!("{}\n{}", line(a, refused), line(b, refused)),
                ),
                (
                    "pod/nico-dhcp-y",
                    &format!("{}\n{}", line(c, refused), line(d, refused)),
                ),
            ]),
            vip,
            "sc1",
        );
        assert!(matches!(out, Outcome::Pass(_)), "{out:?}");

        // A hook that logged the packet but got no answer from the API.
        let transport = "unable to discover machine via Carbide: transport error";
        let bad = format!("{}\n{}", line(c, transport), line(d, refused));
        let ok = format!("{}\n{}", line(a, refused), line(b, refused));
        let out = judge(&both, &[], &one_pod(&format!("{ok}\n{bad}")), vip, "sc1");
        assert!(
            matches!(&out, Outcome::Fail { observed, .. } if observed == "bmc: the DHCP server received the packet (02:00:00:00:00:03) but its hook could not reach the API on pod/nico-dhcp-x: unable to discover machine via Carbide: transport error"),
            "{out:?}"
        );

        // A site controller whose first packet was not seen: named first, the other judged as usual.
        let admin_only = [sent("admin", a, b)];
        let out = judge(
            &admin_only,
            &["bmc".to_string()],
            &one_pod(&format!("{}\n{}", line(a, refused), line(b, refused))),
            vip,
            "sc1",
        );
        assert!(
            matches!(&out, Outcome::Fail { observed, .. } if observed == "bmc: its packet never reached the DHCP server (no \"Invalid UTF-8 byte string for vendor_class\" line with its own index in the nico-dhcp log) sent to 10.10.126.194:67"),
            "{out:?}"
        );

        // No second step at all: nothing sent, every site controller unseen.
        let out = judge(
            &[],
            &["admin".to_string(), "bmc".to_string()],
            &Sections::default(),
            vip,
            "sc1",
        );
        assert!(
            matches!(&out, Outcome::Fail { observed, .. } if observed.starts_with("admin: its packet never reached") && observed.contains("; bmc: its packet never reached")),
            "{out:?}"
        );
    }

    /// The markers are distinct and fit in the vendor class, and the one a packet is sent with is
    /// the one its read counts: a line another packet left does not count for this one.
    #[test]
    fn each_packet_is_read_by_its_own_marker() {
        let markers = random_markers(50);
        let mut distinct = markers.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), 50);
        assert!(markers.iter().all(|m| (1..=MARKER_MAX).contains(m)));
        // More packets than markers: the markers come round again, and nothing waits for more.
        let many = random_markers(450);
        assert_eq!(many.len(), 450);
        assert_eq!(many[..200], many[200..400]);

        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let (runner, state) = Stand::default().build(dir.path());
            check(ctx.sd, &runner).unwrap();
            let read = |name: &str| {
                std::fs::read_to_string(state.join(name))
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            };
            let (sent, counted) = (read("sent_markers"), read("read_markers"));
            // One vantage: the first site controller.
            assert_eq!(sent.len(), 1, "{sent:?}");
            assert_eq!(
                sent, counted,
                "the read counts the marker its packet carried"
            );
        });
    }

    fn nets(list: &[&str]) -> Vec<ipnet::IpNet> {
        list.iter().map(|n| n.parse().unwrap()).collect()
    }

    /// The relay address is the first TEST-NET address no segment contains: the next block when a
    /// segment holds the first, none when they all do.
    #[test]
    fn the_relay_address_is_one_no_segment_contains() {
        assert_eq!(
            first_free_relay(&nets(&["10.10.250.0/25"])),
            Some("192.0.2.1")
        );
        assert_eq!(
            first_free_relay(&nets(&["10.0.0.0/8", "192.0.2.0/24"])),
            Some("198.51.100.1")
        );
        assert_eq!(
            first_free_relay(&nets(&[
                "192.0.2.0/24",
                "198.51.100.0/24",
                "203.0.113.128/25"
            ])),
            Some("203.0.113.1")
        );
        assert_eq!(
            first_free_relay(&nets(&["192.0.0.0/8", "198.0.0.0/8", "203.0.0.0/8"])),
            None
        );

        let example = Example::new();
        example.with_ctx(|ctx| assert_eq!(relay_address(ctx.sd), Some("192.0.2.1")));
    }

    /// A site definition that names another namespace: every `kubectl -n` of both steps' scripts
    /// uses it, the check reads the pods there, and a missing pod is reported in it.
    #[test]
    fn another_namespace_is_read() {
        let namespace = Namespace::try_from("tenant-nico".to_string()).unwrap();
        for script in [
            reach_script(&namespace, false, &Since::Ago(60), 7),
            reach_script(
                &namespace,
                true,
                &Since::At("2026-12-16T10:00:00Z".to_string()),
                7,
            ),
            log_script(&namespace, &["02:aa:bb:cc:dd:ee".to_string()]),
        ] {
            let namespaces = crate::fixture::kubectl_namespaces(&script);
            assert!(
                namespaces.len() >= 2 && namespaces.iter().all(|n| *n == "tenant-nico"),
                "{namespaces:?}: {script}"
            );
        }

        let example = Example::new();
        crate::fixture::with_namespace(&example, "tenant-nico");
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let (runner, commands) = crate::fixture::recording_ssh(dir.path(), "@@nico-pre:pods@@\nstatus=0\n@@nico-pre:since@@\n2026-12-16T09:59:00Z\n@@nico-pre:reach@@\n0\n@@nico-pre:logs@@\n\nstatus=0");
            let Outcome::Fail { observed, .. } = check(ctx.sd, &runner).unwrap() else {
                panic!("not a failure")
            };
            assert!(
                observed.starts_with("no nico-dhcp pod in tenant-nico "),
                "{observed}"
            );
            let scripts = std::fs::read_to_string(commands).unwrap();
            let namespaces = crate::fixture::kubectl_namespaces(&scripts);
            assert!(
                !namespaces.is_empty() && namespaces.iter().all(|n| *n == "tenant-nico"),
                "{namespaces:?}: {scripts}"
            );
        });
    }
}
