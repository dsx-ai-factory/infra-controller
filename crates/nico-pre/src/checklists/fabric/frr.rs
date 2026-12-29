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

//! Reading the control-plane DPUs for the checks that need the fabric: which DPUs there are and
//! how to reach them, FRR inside the `doca-hbn` container, and the parsers of what FRR prints.
//!
//! One SSH session per DPU carries every command a check needs: the output is cut into sections
//! by marker lines (`@@nico-pre:<label>@@`), so a check reads its DPU once.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;

use crate::derived::{self, Derived};
use crate::harness::Ctx;
use crate::probe::{Runner, Target};
use crate::sitedef::{SiteController, SiteDef};

/// Whether decision `id` holds `option`: as the site definition states it, or else as the files
/// settle it. A decision the files leave open (several options possible) holds none.
pub(super) fn decided(ctx: &Ctx, id: &str, option: &str) -> eyre::Result<bool> {
    let options = match ctx.decision(id) {
        Some(stated) => stated.to_vec(),
        None => match derived::derive_one(ctx, id)? {
            Some(Derived::Value(v)) => v,
            _ => Vec::new(),
        },
    };
    Ok(options.iter().any(|o| o.eq_ignore_ascii_case(option)))
}

/// A control-plane DPU the tool can reach.
pub(super) struct Dpu<'a> {
    pub(super) controller: &'a SiteController,
    pub(super) target: Target,
}

/// The DPUs of the site controllers: those with `dpuSsh`, and the others named for the result.
pub(super) struct Dpus<'a> {
    pub(super) read: Vec<Dpu<'a>>,
    pub(super) deferred: Vec<String>,
}

pub(super) fn dpus(sd: &SiteDef) -> Dpus<'_> {
    let mut out = Dpus {
        read: Vec::new(),
        deferred: Vec::new(),
    };
    for sc in &sd.hosts.site_controllers {
        match ssh_target(sc) {
            Some(target) => out.read.push(Dpu {
                controller: sc,
                target,
            }),
            None => out
                .deferred
                .push(format!("the DPU of {} (no dpuSsh)", sc.host_name)),
        }
    }
    out
}

pub(super) fn ssh_target(sc: &SiteController) -> Option<Target> {
    let ssh = sc.dpu_ssh.as_ref()?;
    Some(Target::Ssh(match &ssh.user {
        Some(u) => format!("{u}@{}", ssh.address),
        None => ssh.address.to_string(),
    }))
}

/// `; deferred: a, b` for a result, or nothing.
pub(super) fn deferred_note(deferred: &[String]) -> String {
    if deferred.is_empty() {
        String::new()
    } else {
        format!("; deferred: {}", deferred.join(", "))
    }
}

/// The FRR peer names of a controller's uplinks: the HBN interface of each port the site
/// definition lists, and both of the DPU's ports when it lists none.
pub(super) fn uplink_peers(sc: &SiteController) -> Vec<String> {
    match &sc.uplinks {
        Some(u) if !u.is_empty() => u.iter().map(|u| format!("{}_if", u.port)).collect(),
        _ => vec!["p0_if".to_string(), "p1_if".to_string()],
    }
}

/// The line a script prints after a command to say how it ended: `@@nico-pre-status@@ <status>
/// <first line of its stderr>`.
const STATUS_MARK: &str = "@@nico-pre-status@@ ";

/// What a script printed, cut at its marker lines, and the commands that ended with a status other
/// than 0, by label with the reason.
#[derive(Debug, Default)]
pub(in crate::checklists) struct Sections(Vec<(String, String)>, Vec<(String, String)>);

impl Sections {
    pub(super) fn parse(text: &str) -> Sections {
        let mut out: Vec<(String, String)> = Vec::new();
        let mut failures: Vec<(String, String)> = Vec::new();
        for line in text.lines() {
            if let Some(label) = line
                .strip_prefix("@@nico-pre:")
                .and_then(|l| l.strip_suffix("@@"))
            {
                out.push((label.to_string(), String::new()));
            } else if let Some(status) = line.strip_prefix(STATUS_MARK) {
                // A command's own status, kept apart from its output: a failed command is told
                // as one, whatever it printed.
                let (code, reason) = status.split_once(' ').unwrap_or((status, ""));
                if let Some((label, _)) = out.last()
                    && code.trim() != "0"
                {
                    let reason = reason.trim();
                    failures.push((
                        label.clone(),
                        if reason.is_empty() {
                            format!("exit {}", code.trim())
                        } else {
                            format!("{reason} (exit {})", code.trim())
                        },
                    ));
                }
            } else if let Some((_, body)) = out.last_mut() {
                body.push_str(line);
                body.push('\n');
            }
        }
        // A command that failed and printed nothing is its reason, so the reader of the section
        // says why and not "no output".
        for (label, reason) in &failures {
            if let Some((_, body)) = out.iter_mut().find(|(l, _)| l == label)
                && body.trim().is_empty()
            {
                *body = format!("{reason}\n");
            }
        }
        Sections(out, failures)
    }

    /// The first command that ended with a status other than 0: its label and why.
    pub(in crate::checklists) fn first_failure(&self) -> Option<(&str, &str)> {
        self.1
            .first()
            .map(|(label, reason)| (label.as_str(), reason.as_str()))
    }

    /// Why the command under `label` failed, when it ended with a status other than 0.
    #[cfg(test)]
    pub(in crate::checklists) fn failure(&self, label: &str) -> Option<&str> {
        self.1
            .iter()
            .find(|(l, _)| l == label)
            .map(|(_, reason)| reason.as_str())
    }

    pub(in crate::checklists) fn get(&self, label: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(l, _)| l == label)
            .map(|(_, b)| b.as_str())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Every section, as its label and its text, in the order printed.
    pub(super) fn entries(&self) -> &[(String, String)] {
        &self.0
    }
}

/// The script a DPU runs for `commands` (label, the command line to run inside the HBN
/// container): `crictl` finds the container, and each command's output follows its marker. A
/// command line is shell text and carries its own quoting.
pub(super) fn hbn_script(commands: &[(&str, &str)]) -> String {
    // A listing that fails (a refused `sudo`) stops with its reason on stderr and status 4; only
    // an empty listing says no container is running.
    let mut script = String::from(
        "ps=$(sudo crictl ps --name doca-hbn -q) || exit 4\n\
         id=$(printf '%s\\n' \"$ps\" | head -n 1)\n\
         [ -n \"$id\" ] || { echo 'no doca-hbn container is running'; exit 3; }\n",
    );
    // Each command's stderr is kept apart from its output (a warning must not enter the JSON a
    // command prints) and its status and first diagnostic line follow it, so a command that
    // failed is told as one; `sudo`'s hostname warning is not the diagnostic.
    script.push_str("e=$(mktemp)\n");
    for (label, command) in commands {
        script.push_str(&format!(
            "echo '@@nico-pre:{label}@@'\nsudo crictl exec \"$id\" {command} 2>\"$e\"; st=$?\n\
             echo \"{STATUS_MARK}$st $(grep -v 'unable to resolve host' \"$e\" | head -n 1)\"\n"
        ));
    }
    script.push_str("rm -f \"$e\"\n");
    script
}

/// Runs `script` on the DPU and cuts its output into sections. An error carries the reason as
/// the DPU gave it: the first line of stderr and the exit status when `sudo` or `crictl` refused,
/// or that no HBN container runs.
pub(in crate::checklists) fn read(
    runner: &Runner,
    target: &Target,
    script: &str,
) -> Result<Sections, String> {
    let out = runner
        .run(target, &["sh", "-c", script], None)
        .map_err(|e| e.to_string())?;
    // Output cut at the runner's limit is JSON that stops half way: the read is incomplete, and
    // is said so, not handed to a parser that would call it invalid.
    if out.truncated {
        return Err(
            "the output was longer than this tool keeps, so the read is incomplete".to_string(),
        );
    }
    let text = out.stdout_text();
    if text.contains("no doca-hbn container") {
        return Err("no doca-hbn container is running on the DPU".to_string());
    }
    let sections = Sections::parse(&text);
    if sections.is_empty() {
        return Err(
            match out.stderr_text().lines().find(|l| !l.trim().is_empty()) {
                Some(err) => format!("no output ({err}; exit {})", out.status),
                None => format!("no output (exit {})", out.status),
            },
        );
    }
    Ok(sections)
}

/// The most of a routing table a read of the whole table keeps, in bytes: larger than the default
/// limit of the runner, since a large site's table is megabytes of JSON. A table beyond it is
/// reported as an incomplete read.
pub(super) const LARGE_TABLE_LIMIT: usize = 64 * 1024 * 1024;

/// Setup and per-command allowance of an HBN read. Each command is a `sudo`, and a DPU that cannot
/// resolve its own hostname makes every `sudo` wait for the failed lookup, so a read of many
/// commands needs a deadline that grows with them, not the default of one `ssh` command.
const HBN_SETUP_SECONDS: u64 = 10;
const HBN_COMMAND_SECONDS: u64 = 10;

/// The runner for a read of `commands` commands (and the `crictl` listing that finds the
/// container): its own timeout, or the time those commands need when that is longer.
fn hbn_runner(runner: &Runner, commands: usize) -> Runner {
    let needed = HBN_SETUP_SECONDS + HBN_COMMAND_SECONDS * (commands as u64 + 1);
    let timeout = runner.timeout().max(Duration::from_secs(needed));
    runner.clone().with_timeout(timeout)
}

/// `commands` run in the HBN container of the DPU.
pub(super) fn read_hbn(
    runner: &Runner,
    target: &Target,
    commands: &[(&str, &str)],
) -> Result<Sections, String> {
    let sections = read(
        &hbn_runner(runner, commands.len()),
        target,
        &hbn_script(commands),
    )?;
    // A command that ended with a status other than 0 is a read that failed, whatever it printed:
    // a body such as `{}` from a failed command must not reach a parser as an empty answer and
    // become a finding about the topology.
    if let Some((label, reason)) = sections.first_failure() {
        let printed = sections
            .get(label)
            .and_then(|b| b.lines().find(|l| !l.trim().is_empty()))
            .map(str::trim)
            .filter(|first| !reason.starts_with(first));
        return Err(match printed {
            Some(first) => format!("the command `{label}` failed: {reason}, it printed `{first}`"),
            None => format!("the command `{label}` failed: {reason}"),
        });
    }
    Ok(sections)
}

/// One BGP peer of an address family in `show bgp summary json`.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Peer {
    pub(super) name: String,
    pub(super) remote_as: Option<u32>,
    pub(super) local_as: Option<u32>,
    /// FRR's session state: `Established`, `Idle`, `Connect`, `Active`, ...
    pub(super) state: String,
    /// The prefixes received from the peer in this address family.
    pub(super) received: u64,
}

impl Peer {
    pub(super) fn established(&self) -> bool {
        self.state == "Established"
    }
}

/// `show bgp summary json`: the peers of each address family, under the name FRR gives the
/// family (`ipv4Unicast`, `ipv6Unicast`, `l2VpnEvpn`).
#[derive(Debug, Default, PartialEq)]
pub(super) struct Summary(BTreeMap<String, Vec<Peer>>);

impl Summary {
    pub(super) fn afi(&self, key: &str) -> &[Peer] {
        self.0.get(key).map_or(&[], Vec::as_slice)
    }

    #[cfg(test)]
    pub(super) fn families(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no output")
        .trim()
        .to_string()
}

fn as_number(v: Option<&Value>) -> Option<u32> {
    v.and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

/// An error is the first line of what was not JSON, so the reason a command refused (`vtysh`
/// missing, no BGP running) reaches the result.
pub(super) fn parse_summary(text: &str) -> Result<Summary, String> {
    let value: Value = serde_json::from_str(text.trim()).map_err(|_| first_line(text))?;
    let Some(object) = value.as_object() else {
        return Err(first_line(text));
    };
    let mut out = BTreeMap::new();
    for (family, body) in object {
        let Some(peers) = body.get("peers").and_then(Value::as_object) else {
            continue;
        };
        out.insert(
            family.clone(),
            peers
                .iter()
                .map(|(name, p)| Peer {
                    name: name.clone(),
                    remote_as: as_number(p.get("remoteAs")),
                    local_as: as_number(p.get("localAs")),
                    state: p
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string(),
                    received: p.get("pfxRcd").and_then(Value::as_u64).unwrap_or(0),
                })
                .collect(),
        );
    }
    Ok(Summary(out))
}

/// One neighbour in `show bgp neighbors json`.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Neighbor {
    pub(super) name: String,
    pub(super) state: String,
    /// Whether the session has a password (TCP MD5) in force; FRR does not print the password.
    pub(super) authenticated: bool,
}

pub(super) fn parse_neighbors(text: &str) -> Result<Vec<Neighbor>, String> {
    let value: Value = serde_json::from_str(text.trim()).map_err(|_| first_line(text))?;
    let Some(object) = value.as_object() else {
        return Err(first_line(text));
    };
    Ok(object
        .iter()
        .filter(|(_, n)| n.is_object())
        .map(|(name, n)| Neighbor {
            name: name.clone(),
            state: n
                .get("bgpState")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            authenticated: n
                .get("authenticationEnabled")
                .is_some_and(|a| a.as_u64().is_some_and(|n| n > 0) || a.as_bool() == Some(true)),
        })
        .collect())
}

/// One section of a fixture file, up to the next `== ` heading; `heading` is the start of its
/// own heading line.
#[cfg(test)]
pub(super) fn fixture_section(file: &str, heading: &str) -> String {
    let body = file
        .split("\n== ")
        .map(|s| s.strip_prefix("== ").unwrap_or(s))
        .find(|s| s.starts_with(heading))
        .and_then(|s| s.split_once('\n'))
        .map(|(_, rest)| rest.to_string())
        .unwrap_or_else(|| panic!("no `{heading}` in the fixture"));
    body.trim_end().to_string()
}

/// What FRR 9.1 printed on a DPU-like peer: unnumbered sessions, with a password, and the ways
/// a session fails (captured in two containers, the peer's interface `eth0`).
#[cfg(test)]
pub(super) const REAL: &str = include_str!("fixtures/frr-bgp-linux.txt");

/// A section of the real capture.
#[cfg(test)]
pub(super) fn real(heading: &str) -> String {
    fixture_section(REAL, heading)
}

/// The real peer `eth0` of a summary, copied under each of `names` in every address family: the
/// capture has one peer, a DPU has two uplinks.
#[cfg(test)]
pub(super) fn summary_with_peers(summary: &str, names: &[&str]) -> String {
    let mut value: Value = serde_json::from_str(summary).unwrap();
    for family in value.as_object_mut().unwrap().values_mut() {
        if let Some(peers) = family.get_mut("peers").and_then(Value::as_object_mut) {
            let peer = peers["eth0"].clone();
            peers.clear();
            for n in names {
                peers.insert((*n).to_string(), peer.clone());
            }
        }
    }
    value.to_string()
}

/// The same for `show bgp neighbors json`.
#[cfg(test)]
pub(super) fn neighbors_with_names(neighbors: &str, names: &[&str]) -> String {
    let mut value: Value = serde_json::from_str(neighbors).unwrap();
    let object = value.as_object_mut().unwrap();
    let neighbor = object["eth0"].clone();
    object.clear();
    for n in names {
        object.insert((*n).to_string(), neighbor.clone());
    }
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;
    use crate::probe;

    /// FRR keys an unnumbered peer by its interface and an address family by its own name; the
    /// ASNs, the state and the prefixes received come through, and a session that is not
    /// Established is named by its state.
    #[test]
    fn the_summary_of_real_frr_is_read_by_family_and_peer() {
        let up = parse_summary(&real("summary: unnumbered")).unwrap();
        assert_eq!(
            up.families().collect::<Vec<_>>(),
            ["ipv4Unicast", "l2VpnEvpn"]
        );
        assert_eq!(
            up.afi("ipv4Unicast"),
            [Peer {
                name: "eth0".to_string(),
                remote_as: Some(65034),
                local_as: Some(4244766861),
                state: "Established".to_string(),
                received: 1,
            }]
        );
        assert!(up.afi("l2VpnEvpn")[0].established());
        assert!(up.afi("ipv6Unicast").is_empty());

        let wrong = parse_summary(&real("summary: a password that differs")).unwrap();
        assert_eq!(wrong.afi("ipv4Unicast")[0].state, "Connect");
        let gone = parse_summary(&real("summary: the leaf gone")).unwrap();
        assert_eq!(gone.afi("ipv4Unicast")[0].state, "Active");

        // Not JSON: the first line is the reason; no BGP at all is no family.
        assert_eq!(
            parse_summary("\nvtysh: command not found\n").unwrap_err(),
            "vtysh: command not found"
        );
        assert_eq!(parse_summary("{}").unwrap(), Summary::default());
    }

    /// The neighbours of real FRR: a password shows as in force without being read, whether
    /// the session is up or stuck, and its absence shows too.
    #[test]
    fn neighbours_say_whether_a_password_is_in_force() {
        let cases = [
            (
                "neighbors: Established, password in force",
                "Established",
                true,
            ),
            ("neighbors: a password that differs", "Connect", true),
            ("neighbors: no password on this side", "Connect", false),
            (
                "neighbors: Established with no password",
                "Established",
                false,
            ),
            ("neighbors: the leaf gone", "Active", false),
        ];
        for (heading, state, auth) in cases {
            let n = parse_neighbors(&real(heading)).unwrap();
            assert_eq!(
                n,
                [Neighbor {
                    name: "eth0".to_string(),
                    state: state.to_string(),
                    authenticated: auth
                }],
                "{heading}"
            );
        }
        assert_eq!(parse_neighbors("{}").unwrap(), []);
        assert_eq!(
            parse_neighbors("% No BGP neighbors found\n").unwrap_err(),
            "% No BGP neighbors found"
        );
    }

    #[test]
    fn sections_are_cut_at_their_markers() {
        let s = Sections::parse(
            "noise\n@@nico-pre:a@@\n{\"x\":1}\n@@nico-pre:link:p0@@\nline 1\nline 2\n",
        );
        assert_eq!(s.get("a"), Some("{\"x\":1}\n"));
        assert_eq!(s.get("link:p0"), Some("line 1\nline 2\n"));
        assert_eq!(s.get("missing"), None);
        assert!(Sections::parse("no markers\n").is_empty());
    }

    /// The uplink peers are the HBN interfaces of the listed ports, and p0 and p1 when none are.
    #[test]
    fn uplink_peers_follow_the_listed_ports() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            assert_eq!(
                uplink_peers(&ctx.sd.hosts.site_controllers[0]),
                ["p0_if", "p1_if"]
            );
        });
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "uplinks: [{ port: p0, tor: dc1-tor-01, torPort: Ethernet1/1 }, { port: p1, tor: dc1-tor-02, torPort: Ethernet1/1 }] }",
            "uplinks: [{ port: p1, tor: dc1-tor-02, torPort: Ethernet1/1 }] }",
        );
        example.with_ctx(|ctx| {
            assert_eq!(uplink_peers(&ctx.sd.hosts.site_controllers[0]), ["p1_if"]);
            let d = dpus(ctx.sd);
            assert_eq!(d.read.len(), 3);
            assert!(d.deferred.is_empty());
        });
        assert_eq!(deferred_note(&[]), "");
        assert_eq!(
            deferred_note(&["a".to_string(), "b".to_string()]),
            "; deferred: a, b"
        );
    }

    /// A DPU's answer: the sections, the container missing, and a refused `sudo` named with
    /// its reason and exit status.
    #[test]
    fn a_dpu_that_cannot_be_read_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ssh");
        let target = Target::Ssh("dpu".to_string());
        let run = |body: &str| {
            probe::write_script(&path, body);
            let runner = Runner::default().with_ssh_program(path.clone());
            read_hbn(
                &runner,
                &target,
                &[("a", "vtysh -c 'show bgp summary json'")],
            )
        };
        let ok =
            run("echo '@@nico-pre:a@@'; echo '{}'\nprintf '\\n@nico-pre-exit=0@\\n' >&2").unwrap();
        assert_eq!(ok.get("a"), Some("{}\n"));
        assert_eq!(
            run("echo 'no doca-hbn container is running'\nprintf '\\n@nico-pre-exit=3@\\n' >&2")
                .unwrap_err(),
            "no doca-hbn container is running on the DPU"
        );
        assert_eq!(
            run("echo 'sudo: a password is required' >&2\nprintf '\\n@nico-pre-exit=1@\\n' >&2")
                .unwrap_err(),
            "no output (sudo: a password is required; exit 1)"
        );
        // The script as written, with a stand-in `sudo`: a failed listing is not "no container".
        let run_script = |sudo: &str| {
            let d = tempfile::tempdir().unwrap();
            probe::write_script(&d.path().join("sudo"), sudo);
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(hbn_script(&[("a", "vtysh -c 'x'")]))
                .env("PATH", format!("{}:/usr/bin:/bin", d.path().display()))
                .output()
                .unwrap();
            (
                out.status.code().unwrap(),
                String::from_utf8_lossy(&out.stdout).trim().to_string(),
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            )
        };
        assert_eq!(
            run_script("echo 'sudo: a password is required' >&2\nexit 1"),
            (4, String::new(), "sudo: a password is required".to_string())
        );
        assert_eq!(
            run_script("exit 0"),
            (
                3,
                "no doca-hbn container is running".to_string(),
                String::new()
            )
        );
        // The script runs each command in the container found by `crictl`.
        let script = hbn_script(&[("a", "vtysh -c 'x'"), ("b", "vtysh -c 'y'")]);
        assert!(
            script.contains("sudo crictl ps --name doca-hbn"),
            "{script}"
        );
        assert!(
            script.contains(
                "echo '@@nico-pre:b@@'\nsudo crictl exec \"$id\" vtysh -c 'y' 2>\"$e\"; st=$?\n"
            ),
            "{script}"
        );
        assert!(script.contains("@@nico-pre-status@@ $st"), "{script}");
    }

    /// A read whose output was cut at the runner's limit is an incomplete read, said as that.
    #[test]
    fn a_cut_output_is_an_incomplete_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ssh");
        probe::write_script(
            &path,
            "echo '@@nico-pre:a@@'; echo '{\"a\": \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}'\n\
             printf '\\n@nico-pre-exit=0@\\n' >&2",
        );
        let small = Runner::default().with_ssh_program(path).with_max_output(16);
        let err = read(&small, &Target::Ssh("dpu".to_string()), "true").unwrap_err();
        assert!(err.contains("the read is incomplete"), "{err}");
    }

    /// A command's own status is kept apart from its output: a failed command is told as one with
    /// the first line of its stderr (the hostname warning of `sudo` is not that line), whatever it
    /// printed; one that failed and printed nothing reads as its reason, not as no output.
    #[test]
    fn a_failed_command_is_told_as_one() {
        let text = "@@nico-pre:a@@\n{}\n@@nico-pre-status@@ 1 % VRF x not found\n\
                    @@nico-pre:b@@\n@@nico-pre-status@@ 1 sudo: a password is required\n\
                    @@nico-pre:c@@\n{\"k\":1}\n@@nico-pre-status@@ 0 \n";
        let sections = Sections::parse(text);
        assert_eq!(sections.failure("a"), Some("% VRF x not found (exit 1)"));
        assert_eq!(sections.get("a"), Some("{}\n"));
        assert_eq!(
            sections.failure("b"),
            Some("sudo: a password is required (exit 1)")
        );
        assert_eq!(
            sections.get("b"),
            Some("sudo: a password is required (exit 1)\n")
        );
        assert_eq!(sections.failure("c"), None);
        assert_eq!(sections.get("c"), Some("{\"k\":1}\n"));

        // The script as written, over a stand-in `sudo`: the warning stays out of the output.
        let run = |exec: &str| {
            let d = tempfile::tempdir().unwrap();
            probe::write_script(
                &d.path().join("sudo"),
                &format!("case \"$*\" in *'crictl ps'*) echo abc;; *'crictl exec'*) {exec};; esac"),
            );
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(hbn_script(&[("a", "vtysh -c 'x'")]))
                .env("PATH", format!("{}:/usr/bin:/bin", d.path().display()))
                .output()
                .unwrap();
            Sections::parse(&String::from_utf8_lossy(&out.stdout))
        };
        let ok = run("echo 'sudo: unable to resolve host dpu1' >&2; echo '{\"a\":1}'");
        assert_eq!(ok.get("a"), Some("{\"a\":1}\n"));
        assert_eq!(ok.failure("a"), None);
        let failed = run(
            "echo 'sudo: unable to resolve host dpu1' >&2; echo 'sudo: a password is required' >&2; exit 1",
        );
        assert_eq!(
            failed.failure("a"),
            Some("sudo: a password is required (exit 1)")
        );
    }

    /// A read of many commands is given the time they need, a longer deadline of the runner is
    /// kept, and the default is not enough for the BMC segments of a large site.
    #[test]
    fn an_hbn_read_is_given_the_time_its_commands_need() {
        let default = Runner::default();
        let many = hbn_runner(&default, 8).timeout();
        assert!(many > default.timeout(), "{many:?}");
        assert!(many > hbn_runner(&default, 1).timeout());
        assert_eq!(
            hbn_runner(&default, 1).timeout(),
            default.timeout(),
            "one command fits the default"
        );
        let long = default.with_timeout(Duration::from_secs(600));
        assert_eq!(hbn_runner(&long, 8).timeout(), Duration::from_secs(600));
    }
}
