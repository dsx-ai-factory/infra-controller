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

//! `stage.dhcp.relay-path`: a DHCP request that reaches the gateway of a managed-host segment as a
//! routed packet is forwarded to the NICo DHCP server.
//!
//! The check sends from this host, one client-style DHCPDISCOVER to the gateway of each
//! `managedHostBmc` segment: hops 0, no relay address, no Option 82, and a vendor class (option 60)
//! that is not valid UTF-8. A gateway that forwards it as a relay sends it on to the DHCP server,
//! whose hook rejects it before it calls the API and logs "Invalid UTF-8 byte string for
//! vendor_class" with the index of the first bad byte; nothing is allocated and no interface is
//! created. Each packet's vendor class turns bad at an index of its own, so a line with that index
//! in the `nico-dhcp` pod's log shows that this packet arrived, whatever else the server logged.
//!
//! What the check needs from the site is its contract: the gateway of each managed-host segment is
//! reachable from the host this tool runs on and forwards a DHCP request that arrives as a routed
//! packet to the DHCP server. A packet that leaves no line is not a failure of the DHCP server: the
//! gateway may not forward routed requests, or its path to the server may be broken, and the check
//! cannot tell the two apart. The path is reported as not validated.
//!
//! Nothing is sent back to the sender, so the check says nothing about the path from the DHCP
//! server back to the gateway.

use std::net::{IpAddr, Ipv4Addr};

use eyre::eyre;

use crate::checklists::fabric::dhcp_api_path::{
    REACH_LINE, REACH_WINDOW, Since, random_macs, random_markers, reach_count, reach_script,
    reach_since, read_logs,
};
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::{Namespace, SiteDef};

/// The DHCP server port.
const PORT: &str = "67";

/// The program the sending host runs: `python3 -c SENDER <gateway> <port> <marker> <mac>...`. One
/// DHCPDISCOVER per MAC as a client sends it (hops 0, relay address 0, no Option 82) with a vendor
/// class of `marker` good bytes and then bytes that are not UTF-8, so the hook's line names index
/// `marker`, from source port 68 when it can be bound and from any port when not. It prints
/// `sent <mac>` for each.
const SENDER: &str = r#"
import socket, struct, sys
gateway, port, marker, *macs = sys.argv[1:]
def opt(c, d):
    return bytes([c, len(d)]) + d
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
try:
    s.bind(("", 68))
except OSError:
    pass
for m in macs:
    mac = bytes.fromhex(m.replace(":", ""))
    xid = int.from_bytes(mac[2:], "big")
    head = struct.pack("!BBBBIHH4s4s4s4s16s64s128s", 1, 1, 6, 0, xid, 0, 0, bytes(4), bytes(4), bytes(4), bytes(4), mac + bytes(10), bytes(64), bytes(128))
    body = opt(53, bytes([1])) + opt(55, bytes([1, 3, 6, 15, 42, 66, 67])) + opt(60, b"A" * int(marker) + b"\xff\xfe\xfd") + bytes([255])
    s.sendto(head + bytes([99, 130, 83, 99]) + body, (gateway, int(port)))
    print("sent " + m)
"#;

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    check(ctx.sd, &probe::shared(), &Target::Local)
}

/// The gateway of one managed-host segment.
struct Gateway {
    /// How the result names it: the segment and the address.
    label: String,
    address: Ipv4Addr,
}

/// Sends one packet with `mac` to `gateway` from `sender`.
fn send(
    runner: &Runner,
    sender: &Target,
    gateway: Ipv4Addr,
    marker: u32,
    mac: &str,
) -> Result<(), String> {
    let gateway = gateway.to_string();
    let marker = marker.to_string();
    let argv: Vec<&str> = vec!["python3", "-c", SENDER, &gateway, PORT, &marker, mac];
    let out = runner.run(sender, &argv, None).map_err(|e| e.to_string())?;
    if out.status == 127 {
        return Err("`python3` is not installed there".to_string());
    }
    if !out
        .stdout_text()
        .lines()
        .any(|l| l.trim() == format!("sent {mac}"))
    {
        let why = out
            .stderr_text()
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no output")
            .to_string();
        return Err(format!("could not send the packet ({why})"));
    }
    Ok(())
}

fn check(sd: &SiteDef, runner: &Runner, sender: &Target) -> eyre::Result<Outcome> {
    let IpAddr::V4(vip) = sd.network.service_vips.dhcp else {
        return Ok(Outcome::Skip(
            "serviceVips.dhcp is an IPv6 address: only DHCPv4 is probed".to_string(),
        ));
    };
    let controllers = &sd.hosts.site_controllers;
    if controllers.is_empty() {
        return Ok(Outcome::Skip("no site controller stated".to_string()));
    }
    let namespace = &sd.site.namespace;
    let gateways: Vec<Gateway> = sd
        .network
        .segments
        .managed_host_bmc
        .iter()
        .filter_map(|s| match s.gateway {
            IpAddr::V4(address) => Some(Gateway {
                label: format!("managedHostBmc[{}] {address}", s.switch_name),
                address,
            }),
            IpAddr::V6(_) => None,
        })
        .collect();
    if gateways.is_empty() {
        return Ok(Outcome::Skip(
            "no managedHostBmc segment with an IPv4 gateway stated".to_string(),
        ));
    }

    // The first read finds the pods. Each packet carries a marker of its own, and a line with it
    // in the log shows that packet arrived.
    let markers = random_markers(gateways.len());
    let (from, first) = read_logs(
        runner,
        controllers,
        &reach_script(namespace, false, &Since::Ago(REACH_WINDOW), 0),
    )
    .map_err(|e| eyre!(e))?;
    let (_, pods) = reach_count(&first);
    if pods == 0 {
        return Ok(no_dhcp_pod(namespace, from));
    }
    let mut forwarded = Vec::new();
    let mut silent = Vec::new();
    for (gateway, marker) in gateways.iter().zip(&markers) {
        // The count of the marker before the packet: a line a run before this one left with the
        // same marker, still within the window, is not this packet's.
        let (_, before) = read_logs(
            runner,
            controllers,
            &reach_script(namespace, false, &Since::Ago(REACH_WINDOW), *marker),
        )
        .map_err(|e| eyre!(e))?;
        let (seen, pods) = reach_count(&before);
        // The read after the packet starts its log where this one did.
        let Some(since) = reach_since(&before) else {
            return Err(eyre!(
                "the read before the packet did not say where its log starts"
            ));
        };
        // The pods can go while the gateways are probed: a packet sent to a server that is not
        // there says nothing about the gateway, and is not a silent gateway.
        if pods == 0 {
            return Ok(no_dhcp_pod(namespace, from));
        }
        let mac = random_macs(1).remove(0);
        send(runner, sender, gateway.address, *marker, &mac)
            .map_err(|e| eyre!("could not send to {}: {e}", gateway.label))?;
        let (_, after) = read_logs(
            runner,
            controllers,
            &reach_script(namespace, true, &Since::At(since), *marker),
        )
        .map_err(|e| eyre!(e))?;
        let (count, pods) = reach_count(&after);
        if pods == 0 {
            return Ok(no_dhcp_pod(namespace, from));
        }
        if count > seen {
            forwarded.push(gateway);
        } else {
            silent.push(gateway);
        }
    }
    Ok(judge(&forwarded, &silent, vip, from))
}

/// The result when no `nico-dhcp` pod exists in `namespace`, at the first read or later.
fn no_dhcp_pod(namespace: &Namespace, from: &str) -> Outcome {
    Outcome::Fail {
        observed: format!("no nico-dhcp pod in {namespace} (read from {from})"),
        fix: "deploy Core (`setup.sh` phase 6) and run this again with the DHCP server up"
            .to_string(),
    }
}

/// Judges the gateways whose packet left a new line (`forwarded`) and the ones whose packet left
/// none (`silent`).
fn judge(forwarded: &[&Gateway], silent: &[&Gateway], vip: Ipv4Addr, from: &str) -> Outcome {
    if silent.is_empty() {
        return Outcome::Pass(format!(
            "{} gateways forwarded a routed DHCP request to a NICo DHCP pod ({}); the address a gateway relays to is not seen, the configured one is {vip}; logs read from {from}",
            forwarded.len(),
            forwarded
                .iter()
                .map(|g| g.label.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let names = silent
        .iter()
        .map(|g| g.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Outcome::Warn {
        observed: format!(
            "not validated for {names}: a routed DHCP request sent to {} left no \"{REACH_LINE}\" line with its own index in the nico-dhcp log, so this may be a false negative: the gateway may not act on routed requests, or its path to the DHCP server at {vip} is broken; the check cannot tell which ({} of {} gateways forwarded it)",
            if silent.len() == 1 {
                "that gateway"
            } else {
                "each of them"
            },
            forwarded.len(),
            forwarded.len() + silent.len()
        ),
        fix: format!(
            "make the gateway of each managed-host segment forward a DHCP request that arrives as a routed packet to the DHCP server at {vip}, with its own address as the relay address; the path from a gateway to the server can otherwise be checked only from a host in the segment"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    /// What a read of the "not UTF-8" count prints in the stand-in `ssh`.
    #[derive(Clone, Copy, PartialEq)]
    enum Forwards {
        /// Every packet leaves a new line.
        All,
        /// None does.
        None,
        /// Only the first packet does.
        First,
        /// None does, and a line with each marker is there already.
        Stale,
    }

    /// The stand-in `ssh`: the sending host and the site controllers in one script. The state
    /// directory records the gateway of each send, in order, and the count of lines.
    struct Stand<'a> {
        forwards: Forwards,
        /// The DHCP pods' names, one per line.
        pods: &'a str,
        /// The exit status of the sender.
        sender_exit: i32,
    }

    impl Default for Stand<'_> {
        fn default() -> Self {
            Stand {
                forwards: Forwards::All,
                pods: "pod/nico-dhcp-68b588d8dc-7gkt2",
                sender_exit: 0,
            }
        }
    }

    impl Stand<'_> {
        /// Builds the stand-in in a fresh state directory under `dir`: the runner and the
        /// directory.
        fn build(&self, dir: &std::path::Path) -> (Runner, std::path::PathBuf) {
            static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let state = dir.join(format!(
                "state{}",
                N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&state).unwrap();
            let path = dir.join("ssh");
            let forwards = match self.forwards {
                Forwards::All => "all",
                Forwards::None => "none",
                Forwards::First => "first",
                Forwards::Stale => "stale",
            };
            probe::write_script(
                &path,
                &format!(
                    "D='{state}'\n\
                     case \"$*\" in\n\
                     \x20 *kubectl*)\n\
                     \x20   n=0\n\
                     \x20   case '{forwards}' in stale) n=1;; esac\n\
                     \x20   case \"$*\" in\n\
                     \x20     *'sleep 3'*)\n\
                     \x20       calls=$(( $(cat \"$D/calls\" 2>/dev/null || echo 0) + 1 )); echo $calls > \"$D/calls\"\n\
                     \x20       echo \"$*\" | grep -o -E 'from index [0-9]+' | grep -o -E '[0-9]+' | head -1 >> \"$D/read_markers\"\n\
                     \x20       case '{forwards}' in\n\
                     \x20         all) n=1;;\n\
                     \x20         first) [ \"$calls\" = 1 ] && n=1;;\n\
                     \x20       esac;;\n\
                     \x20   esac\n\
                     \x20   echo '@@nico-pre:pods@@'; printf '%s\\nstatus=0\\n' '{pods}'\n\
                     \x20   echo '@@nico-pre:since@@'; echo '2026-12-16T10:00:00Z'\n\
                     \x20   echo '@@nico-pre:reach@@'; echo $n\n\
                     \x20   echo '@@nico-pre:logs@@'; echo 'status=0';;\n\
                     \x20 *python3*)\n\
                     \x20   echo \"$*\" | tr -d \"'\" | grep -o -E '10\\.10\\.250\\.[0-9]+ 67 [0-9]+ 02:' | cut -d' ' -f1 >> \"$D/gateways\"\n\
                     \x20   echo \"$*\" | tr -d \"'\" | grep -o -E '10\\.10\\.250\\.[0-9]+ 67 [0-9]+ 02:' | cut -d' ' -f3 >> \"$D/sent_markers\"\n\
                     \x20   echo \"$*\" | grep -o -E '02(:[0-9a-f]{{2}}){{5}}' | while read m; do echo \"sent $m\"; done\n\
                     \x20   printf '\\n@nico-pre-exit={exit}@\\n' >&2\n\
                     \x20   exit 0;;\n\
                     esac\n\
                     printf '\\n@nico-pre-exit=0@\\n' >&2",
                    state = state.display(),
                    pods = self.pods,
                    exit = self.sender_exit,
                ),
            );
            (Runner::default().with_ssh_program(path), state)
        }
    }

    /// The gateways the stand-in saw packets sent to, in order.
    fn gateways(state: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(state.join("gateways"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The program run here against a local socket: one DISCOVER per MAC as a client sends it
    /// (hops 0, relay and client addresses zero, the MAC in the hardware address, no Option 82),
    /// the vendor class that is not UTF-8, `sent <mac>` printed for each. Skipped where `python3`
    /// is not.
    #[test]
    fn the_sender_builds_client_discovers() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let port = socket.local_addr().unwrap().port().to_string();
        let macs = ["02:aa:bb:cc:dd:ee", "02:11:22:33:44:55"];
        let out = std::process::Command::new("python3")
            .args(["-c", SENDER, "127.0.0.1", &port, "9"])
            .args(macs)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "sent 02:aa:bb:cc:dd:ee\nsent 02:11:22:33:44:55\n",
            "{}",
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
                (1, 1, 6, 0),
                "op, htype, hlen, hops"
            );
            assert_eq!(&d[12..16], &[0, 0, 0, 0], "ciaddr");
            assert_eq!(&d[24..28], &[0, 0, 0, 0], "giaddr");
            assert_eq!(&d[28..34], &want[..], "chaddr");
            assert_eq!(&d[236..240], &[99, 130, 83, 99], "magic cookie");
            assert_eq!(&d[240..243], &[53, 1, 1], "DHCPDISCOVER");
            let opts = &d[240..];
            let mut vendor = vec![60u8, 12];
            vendor.extend([b'A'; 9]);
            vendor.extend([0xff, 0xfe, 0xfd]);
            assert!(opts.windows(vendor.len()).any(|w| w == vendor));
            // The option codes in order, up to the end option: no Option 82, which a relay adds
            // and the sender does not.
            let mut codes = Vec::new();
            let mut i = 0;
            while opts[i] != 255 {
                codes.push(opts[i]);
                i += 2 + usize::from(opts[i + 1]);
            }
            assert_eq!(codes, [53, 55, 60]);
        }
    }

    /// The whole check over the example, which has two managed-host segments. Every packet leaves
    /// a new line: a pass naming both gateways, sent in the order of the site definition. No
    /// packet leaves one: a warning that names both and says the path is not validated. Only the
    /// first does: a warning that names the second alone. No DHCP pod is a failure; a sender
    /// without `python3` is an error, not a pass.
    #[test]
    fn the_check_sends_one_packet_to_each_gateway() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let sender = Target::Ssh("sender".to_string());
            let run = |stand: Stand| {
                let (runner, state) = stand.build(dir.path());
                (check(ctx.sd, &runner, &sender), state)
            };

            let (outcome, state) = run(Stand::default());
            let outcome = outcome.unwrap();
            let Outcome::Pass(text) = outcome else {
                panic!("not a pass: {outcome:?}")
            };
            assert_eq!(
                text,
                "2 gateways forwarded a routed DHCP request to a NICo DHCP pod (managedHostBmc[dc1-m01-ipmitor-01] 10.10.250.1, managedHostBmc[dc1-m02-ipmitor-01] 10.10.250.129); the address a gateway relays to is not seen, the configured one is 10.10.126.194; logs read from sc1"
            );
            assert_eq!(gateways(&state), ["10.10.250.1", "10.10.250.129"]);

            for (forwards, names, count) in [
                (
                    Forwards::None,
                    "managedHostBmc[dc1-m01-ipmitor-01] 10.10.250.1, managedHostBmc[dc1-m02-ipmitor-01] 10.10.250.129",
                    "0 of 2",
                ),
                (
                    Forwards::First,
                    "managedHostBmc[dc1-m02-ipmitor-01] 10.10.250.129",
                    "1 of 2",
                ),
                // A line with the packet's marker that was there before it is not the packet's.
                (
                    Forwards::Stale,
                    "managedHostBmc[dc1-m01-ipmitor-01] 10.10.250.1, managedHostBmc[dc1-m02-ipmitor-01] 10.10.250.129",
                    "0 of 2",
                ),
            ] {
                let (outcome, _) = run(Stand {
                    forwards,
                    ..Stand::default()
                });
                let Outcome::Warn { observed, fix } = outcome.unwrap() else {
                    panic!("not a warning")
                };
                assert!(
                    observed.starts_with(&format!("not validated for {names}: "))
                        && observed.contains("left no \"Invalid UTF-8 byte string for vendor_class\" line with its own index")
                        && observed.contains("this may be a false negative")
                        && observed.contains("the gateway may not act on routed requests")
                        && observed.contains("or its path to the DHCP server at 10.10.126.194 is broken")
                        && observed.contains("the check cannot tell which")
                        && observed.ends_with(&format!("({count} gateways forwarded it)")),
                    "{observed}"
                );
                assert!(fix.contains("arrives as a routed packet"), "{fix}");
            }

            let (outcome, state) = run(Stand {
                pods: "",
                ..Stand::default()
            });
            let Outcome::Fail { observed, .. } = outcome.unwrap() else {
                panic!("not a failure")
            };
            assert_eq!(observed, "no nico-dhcp pod in nico-system (read from sc1)");
            assert!(gateways(&state).is_empty(), "nothing is sent without a pod");

            let (outcome, _) = run(Stand {
                sender_exit: 127,
                ..Stand::default()
            });
            let err = outcome.unwrap_err().to_string();
            assert!(
                err.starts_with("could not send to managedHostBmc[dc1-m01-ipmitor-01] 10.10.250.1: `python3` is not installed there"),
                "{err}"
            );
        });
    }

    /// Each packet is counted by the marker it carries: the marker a read counts is the one its
    /// packet was sent with, one per gateway, and a line with another marker is not counted.
    #[test]
    fn each_packet_is_counted_by_its_own_marker() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let (runner, state) = Stand::default().build(dir.path());
            check(ctx.sd, &runner, &Target::Ssh("sender".to_string())).unwrap();
            let read = |name: &str| {
                std::fs::read_to_string(state.join(name))
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            };
            let (sent, counted) = (read("sent_markers"), read("read_markers"));
            assert_eq!(sent.len(), 2, "{sent:?}");
            assert_ne!(sent[0], sent[1]);
            assert_eq!(sent, counted);
        });
    }

    /// A site definition that names another namespace: the check reads the DHCP pods there, and a
    /// missing pod is reported in it.
    #[test]
    fn another_namespace_is_read() {
        let example = Example::new();
        crate::fixture::with_namespace(&example, "tenant-nico");
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let (runner, commands) = crate::fixture::recording_ssh(dir.path(), "@@nico-pre:pods@@\nstatus=0\n@@nico-pre:since@@\n2026-12-16T09:59:00Z\n@@nico-pre:reach@@\n0\n@@nico-pre:logs@@\n\nstatus=0");
            let sender = Target::Ssh("sender".to_string());
            let Outcome::Fail { observed, .. } = check(ctx.sd, &runner, &sender).unwrap() else {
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
