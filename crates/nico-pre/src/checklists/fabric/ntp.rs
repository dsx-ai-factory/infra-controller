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

//! `fabric.ntp.sync`: from the probe hosts, each NTP server in `network.ntpServers` answers an SNTP
//! query with a synchronised stratum and a small offset.
//!
//! The query is a short `python3` program run on the vantage point over SSH (no NTP package has
//! to be installed there): it sends a client packet to UDP port 123 of each server and prints a
//! JSON line with the stratum, the leap indicator, the mode and the offset it computes from the
//! four timestamps. The offset is measured against the probe host's own clock, so a probe host
//! whose clock is wrong shows every server as off.

use std::time::Duration;

use eyre::eyre;
use serde::Deserialize;

use super::vantage::probe_hosts;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// The largest offset that passes, in seconds.
const OFFSET_LIMIT: f64 = 1.0;

/// The program each vantage point runs: one JSON line per server, after a second try when the
/// first packet gets no answer (one lost datagram is not a dead server). `NICO_PRE_NTP_PORT` is
/// for tests; the port is 123.
const QUERY: &str = r#"import json, os, socket, struct, sys, time
PORT = int(os.environ.get("NICO_PRE_NTP_PORT", "123"))
EPOCH = 2208988800
def stamp(sec, frac):
    return sec + frac / 4294967296.0 - EPOCH
for server in sys.argv[1:]:
    out = {"server": server}
    for attempt in range(2):
        try:
            family = socket.AF_INET6 if ":" in server else socket.AF_INET
            s = socket.socket(family, socket.SOCK_DGRAM)
            s.settimeout(2)
            t1 = time.time()
            s.sendto(b"\x1b" + 47 * b"\0", (server, PORT))
            data, _ = s.recvfrom(512)
            t4 = time.time()
            f = struct.unpack("!4B11I", data[:48])
            t2 = stamp(f[11], f[12])
            t3 = stamp(f[13], f[14])
            out.pop("error", None)
            out.update(stratum=f[1], leap=f[0] >> 6, mode=f[0] & 7, offset=((t2 - t1) + (t3 - t4)) / 2)
            break
        except socket.timeout:
            out["error"] = "no answer within 2 s"
        except Exception as e:
            out["error"] = str(e)
            break
    print(json.dumps(out))
"#;

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    check(ctx.sd, &probe::shared())
}

/// What one server answered, as the program prints it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Reply {
    server: String,
    #[serde(default)]
    stratum: Option<u8>,
    #[serde(default)]
    leap: Option<u8>,
    #[serde(default)]
    mode: Option<u8>,
    #[serde(default)]
    offset: Option<f64>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Ok { stratum: u8, offset: f64 },
    Fail(String),
}

fn judge(r: &Reply) -> Verdict {
    if let Some(why) = &r.error {
        return Verdict::Fail(why.clone());
    }
    let (Some(stratum), Some(offset)) = (r.stratum, r.offset) else {
        return Verdict::Fail("an answer without a stratum or an offset".to_string());
    };
    if r.mode != Some(4) {
        return Verdict::Fail(format!("not a server reply (mode {})", r.mode.unwrap_or(0)));
    }
    if stratum == 0 {
        return Verdict::Fail(
            "a kiss-o'-death reply (stratum 0): the server refuses this client".to_string(),
        );
    }
    if stratum >= 16 || r.leap == Some(3) {
        return Verdict::Fail(format!(
            "unsynchronised (stratum {stratum}, leap indicator {})",
            r.leap.unwrap_or(0)
        ));
    }
    if offset.abs() >= OFFSET_LIMIT {
        return Verdict::Fail(format!(
            "offset {offset:.1} s from the probe host's clock, over {OFFSET_LIMIT} s"
        ));
    }
    Verdict::Ok { stratum, offset }
}

/// Queries `servers` from `target`: one reply per server, in order.
/// The longest one server can take in [`QUERY`]: two tries, each waiting 2 seconds.
const SERVER_SECONDS: u64 = 4;
/// What the connection and the program's start can take, and the least the command is given.
const SETUP_SECONDS: u64 = 10;
const MIN_DEADLINE_SECONDS: u64 = 30;

/// How long the command may run for `servers` servers asked one after the other: each can use
/// its whole two tries, so a long list of silent servers still finishes and is reported server
/// by server, not as a timeout of the whole.
fn deadline(servers: usize) -> Duration {
    let needed = SETUP_SECONDS + SERVER_SECONDS * servers as u64;
    Duration::from_secs(needed.max(MIN_DEADLINE_SECONDS))
}

fn query(runner: &Runner, target: &Target, servers: &[String]) -> Result<Vec<Reply>, String> {
    let runner = runner.clone().with_timeout(deadline(servers.len()));
    let mut argv = vec!["python3", "-c", QUERY];
    argv.extend(servers.iter().map(String::as_str));
    let out = runner.run(target, &argv, None).map_err(|e| e.to_string())?;
    if out.status == 127 {
        return Err("`python3` is not installed there".to_string());
    }
    let text = out.stdout_text();
    let replies: Vec<Reply> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    if replies.len() != servers.len() {
        return Err(format!(
            "{} of {} servers reported ({})",
            replies.len(),
            servers.len(),
            out.stderr_text().lines().next().unwrap_or("no message")
        ));
    }
    Ok(replies)
}

fn check(sd: &SiteDef, runner: &Runner) -> eyre::Result<Outcome> {
    let servers: Vec<String> = sd
        .network
        .ntp_servers
        .iter()
        .map(|a| a.to_string())
        .collect();
    if servers.is_empty() {
        return Ok(Outcome::Skip("no network.ntpServers stated".to_string()));
    }
    let (vantages, deferred) = probe_hosts(sd);
    if vantages.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no vantage point stated: {}",
            deferred.join(", ")
        )));
    }
    let mut fails = Vec::new();
    let mut unreached = Vec::new();
    let mut strata = Vec::new();
    let mut worst = 0.0_f64;
    for v in &vantages {
        match query(runner, &v.target, &servers) {
            Err(why) => unreached.push(format!("{}: {why}", v.name)),
            Ok(replies) => {
                for r in &replies {
                    match judge(r) {
                        Verdict::Ok { stratum, offset } => {
                            strata.push(stratum);
                            worst = worst.max(offset.abs());
                        }
                        Verdict::Fail(why) => {
                            fails.push(format!("{} from {}: {why}", r.server, v.name))
                        }
                    }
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
            fix:
                "the NTP source (it must be synchronised and reachable from the probe host on UDP \
                  123), or the clock of the probe host"
                    .to_string(),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!("could not query from {}", unreached.join("; ")));
    }
    let (low, high) = (
        strata.iter().min().copied().unwrap_or(0),
        strata.iter().max().copied().unwrap_or(0),
    );
    let stratum = if low == high {
        low.to_string()
    } else {
        format!("{low} to {high}")
    };
    Ok(Outcome::Pass(format!(
        "{} servers from {} vantage points: stratum {stratum}, largest offset {:.0} ms{note}",
        servers.len(),
        vantages.len(),
        worst * 1000.0
    )))
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::fixture::Example;

    fn reply(stratum: u8, leap: u8, mode: u8, offset: f64) -> Reply {
        Reply {
            server: "10.10.0.21".to_string(),
            stratum: Some(stratum),
            leap: Some(leap),
            mode: Some(mode),
            offset: Some(offset),
            error: None,
        }
    }

    /// Each way a server can answer, as the check judges it.
    #[test]
    fn a_server_passes_or_fails_by_what_it_answers() {
        let timeout = Reply {
            server: "10.10.0.21".to_string(),
            stratum: None,
            leap: None,
            mode: None,
            offset: None,
            error: Some("no answer within 2 s".to_string()),
        };
        let cases: Vec<(&str, Reply, Option<&str>)> = vec![
            ("stratum 2, a few ms off", reply(2, 0, 4, 0.003), None),
            ("stratum 15 is synchronised", reply(15, 0, 4, 0.0), None),
            ("just under a second off", reply(2, 0, 4, -0.999), None),
            ("a second off", reply(2, 0, 4, 1.0), Some("offset 1.0 s")),
            (
                "two seconds behind",
                reply(2, 0, 4, -2.0),
                Some("offset -2.0 s"),
            ),
            (
                "stratum 16",
                reply(16, 0, 4, 0.0),
                Some("unsynchronised (stratum 16"),
            ),
            (
                "the alarm leap indicator",
                reply(3, 3, 4, 0.0),
                Some("unsynchronised"),
            ),
            (
                "a kiss-o'-death reply",
                reply(0, 0, 4, 0.0),
                Some("kiss-o'-death"),
            ),
            (
                "not a server reply",
                reply(2, 0, 3, 0.0),
                Some("not a server reply (mode 3)"),
            ),
            ("no answer", timeout, Some("no answer within 2 s")),
        ];
        for (name, r, fail) in cases {
            match (judge(&r), fail) {
                (Verdict::Ok { .. }, None) => {}
                (Verdict::Fail(why), Some(want)) => assert!(why.contains(want), "{name}: {why}"),
                (got, want) => panic!("{name}: {got:?}, wanted {want:?}"),
            }
        }
    }

    /// A one-shot SNTP responder on localhost: it answers the next packet as a server of the
    /// given stratum, leap indicator and clock offset would, and returns its port.
    fn responder(stratum: u8, leap: u8, offset: f64) -> u16 {
        responder_losing(stratum, leap, offset, 0)
    }

    /// The same, after it has let the first `lose` packets go unanswered.
    fn responder_losing(stratum: u8, leap: u8, offset: f64, lose: usize) -> u16 {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut request = [0u8; 48];
            let mut from = None;
            for _ in 0..=lose {
                match socket.recv_from(&mut request) {
                    Ok((_, f)) => from = Some(f),
                    Err(_) => return,
                }
            }
            let Some(from) = from else { return };
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs_f64()
                + offset;
            let stamp = |t: f64| {
                let ntp = t + 2_208_988_800.0;
                let (sec, frac) = (ntp.trunc() as u32, (ntp.fract() * 4_294_967_296.0) as u32);
                let mut b = [0u8; 8];
                b[..4].copy_from_slice(&sec.to_be_bytes());
                b[4..].copy_from_slice(&frac.to_be_bytes());
                b
            };
            let mut packet = [0u8; 48];
            packet[0] = (leap << 6) | (4 << 3) | 4;
            packet[1] = stratum;
            packet[24..32].copy_from_slice(&request[40..48]);
            packet[32..40].copy_from_slice(&stamp(now));
            packet[40..48].copy_from_slice(&stamp(now));
            let _ = socket.send_to(&packet, from);
        });
        port
    }

    /// Whether `python3` is here to run the query: the program is the part of the check that
    /// no fixture can stand in for.
    fn have_python() -> bool {
        std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok()
    }

    /// The real query program, run against a responder on localhost: it reads the stratum, the
    /// leap indicator and the offset, and reports a server that does not answer.
    #[test]
    fn the_query_program_reads_a_real_sntp_exchange() {
        if !have_python() {
            eprintln!("python3 is not installed here: the query program was not run");
            return;
        }
        let cases = [(2u8, 0u8, 0.0f64), (3, 0, 5.0), (16, 3, -2.0)];
        for (stratum, leap, offset) in cases {
            let port = responder(stratum, leap, offset);
            let runner = Runner::default().with_env("NICO_PRE_NTP_PORT", &port.to_string());
            let got = query(&runner, &Target::Local, &["127.0.0.1".to_string()]).unwrap();
            assert_eq!(got.len(), 1);
            let r = &got[0];
            assert_eq!(
                (r.stratum, r.leap, r.mode),
                (Some(stratum), Some(leap), Some(4)),
                "{r:?}"
            );
            assert!((r.offset.unwrap() - offset).abs() < 0.5, "{r:?}");
        }
        // One lost datagram is asked again (silence twice is the case below).
        let port = responder_losing(2, 0, 0.0, 1);
        let runner = Runner::default().with_env("NICO_PRE_NTP_PORT", &port.to_string());
        let got = query(&runner, &Target::Local, &["127.0.0.1".to_string()]).unwrap();
        assert_eq!(
            (got[0].stratum, got[0].error.as_deref()),
            (Some(2), None),
            "{:?}",
            got[0]
        );
        // Nothing listening: the program reports it and goes on.
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let runner = Runner::default().with_env("NICO_PRE_NTP_PORT", &port.to_string());
        let got = query(&runner, &Target::Local, &["127.0.0.1".to_string()]).unwrap();
        assert_eq!(
            judge(&got[0]),
            Verdict::Fail("no answer within 2 s".to_string())
        );
    }

    /// Fake `ssh` that is a probe host: it prints one JSON line per server, as the program does,
    /// from `lines`.
    fn probe_host(dir: &std::path::Path, lines: &str) -> Runner {
        let path = dir.join("ssh");
        let body =
            format!("cat <<'NICO_EOF'\n{lines}\nNICO_EOF\nprintf '\\n@nico-pre-exit=0@\\n' >&2");
        probe::write_script(&path, &body);
        Runner::default().with_ssh_program(path)
    }

    fn json(server: &str, stratum: u8, offset: f64) -> String {
        format!(
            r#"{{"server":"{server}","stratum":{stratum},"leap":0,"mode":4,"offset":{offset}}}"#
        )
    }

    /// The whole check over the example: both probe hosts query both servers; an unsynchronised
    /// one fails naming server and vantage point; a missing `python3` is an error; and a segment
    /// without a probe host is deferred.
    #[test]
    fn the_check_queries_every_server_from_each_probe_host() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let good = format!(
                "{}\n{}",
                json("10.10.0.21", 2, 0.003),
                json("10.10.0.22", 3, -0.010)
            );
            let outcome = check(ctx.sd, &probe_host(dir.path(), &good)).unwrap();
            assert_eq!(
                outcome,
                Outcome::Pass(
                    "2 servers from 2 vantage points: stratum 2 to 3, largest offset 10 ms"
                        .to_string()
                )
            );
            let outcome =
                probe::with_test_runner(probe_host(dir.path(), &good), || run(ctx).unwrap());
            assert!(matches!(outcome, Outcome::Pass(_)), "{outcome:?}");

            let bad = format!(
                "{}\n{}",
                json("10.10.0.21", 16, 0.0),
                json("10.10.0.22", 2, 2.5)
            );
            let outcome = check(ctx.sd, &probe_host(dir.path(), &bad)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains(
                    "10.10.0.21 from probeHosts.admin 10.10.60.250: unsynchronised (stratum 16"
                ),
                "{observed}"
            );
            assert!(
                observed.contains("10.10.0.22 from hosts.bmcProbeHost 10.10.250.20: offset 2.5 s"),
                "{observed}"
            );

            let path = dir.path().join("ssh");
            probe::write_script(
                &path,
                "echo 'sh: python3: not found' >&2; printf '\\n@nico-pre-exit=127@\\n' >&2",
            );
            let runner = Runner::default().with_ssh_program(path);
            let err = check(ctx.sd, &runner).unwrap_err().to_string();
            assert!(err.contains("`python3` is not installed there"), "{err}");
        });
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "  bmcProbeHost: 10.10.250.20",
            "  # no bmcProbeHost",
        );
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let good = format!(
                "{}\n{}",
                json("10.10.0.21", 2, 0.0),
                json("10.10.0.22", 2, 0.0)
            );
            let outcome = check(ctx.sd, &probe_host(dir.path(), &good)).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.contains("from 1 vantage points")
                    && text.contains("deferred: the BMC segment"),
                "{text}"
            );
        });
    }

    /// No server stated, or no probe host at all, is a skip that says which.
    #[test]
    fn nothing_to_query_or_to_query_from_is_a_skip() {
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "ntpServers: [10.10.0.21, 10.10.0.22]",
            "ntpServers: []",
        );
        example.with_ctx(|ctx| {
            let outcome = check(ctx.sd, &Runner::default()).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(w) if w.contains("no network.ntpServers")),
                "{outcome:?}"
            );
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
            let outcome = check(&sd, &Runner::default()).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(w) if w.contains("no hosts.probeHosts.admin")),
                "{outcome:?}"
            );
        });
    }
    /// The deadline grows with the list: eight silent servers take 32 seconds, which the default
    /// 30 could not hold, and a short list keeps the default.
    #[test]
    fn the_deadline_holds_every_server_its_two_tries() {
        assert_eq!(deadline(1), Duration::from_secs(30));
        assert_eq!(deadline(5), Duration::from_secs(30));
        assert_eq!(deadline(8), Duration::from_secs(42));
        for n in 1..40 {
            assert!(
                deadline(n).as_secs() > SERVER_SECONDS * n as u64,
                "{n} servers"
            );
        }
    }
}
