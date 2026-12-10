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

//! `nico-pre-fabric`: the fabric from a site controller and its DPU, against the datacenter worksheet.

mod default_route;
mod dns;
mod mtu;
mod ntp;
mod return_path;
mod vantage;

use std::sync::OnceLock;

use crate::check::{Row, Status};
use crate::harness::{self, Check, Ctx};

/// Which checks can run before the fabric is up, as `--scope` selects them. The others are
/// reported as deferred, naming the scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Scope {
    /// DNS, NTP and the DHCP relay, from this host (the staging host) and the BMC probe host,
    /// before any site controller is on the fabric.
    Services,
    /// What can run from a site controller's installed OS before its DPU is set up: the MTU,
    /// DNS and NTP checks on the admin segment.
    PreDpu,
}

impl Scope {
    fn name(self) -> &'static str {
        match self {
            Scope::Services => "services",
            Scope::PreDpu => "pre-dpu",
        }
    }

    /// The checks of the scope.
    fn checks(self) -> &'static [&'static str] {
        match self {
            Scope::Services => &[
                "fabric.dns.resolution",
                "fabric.ntp.sync",
                "fabric.dhcp.relay",
            ],
            Scope::PreDpu => &[
                "fabric.mtu.path",
                "fabric.dns.resolution",
                "fabric.ntp.sync",
            ],
        }
    }
}

static SCOPE: OnceLock<Option<Scope>> = OnceLock::new();

/// Sets the scope of this run, from the command line. Set once, before the checklist runs.
pub(crate) fn configure_scope(scope: Option<Scope>) {
    let _ = SCOPE.set(scope);
}

/// The scope of this run: the checks that use a probe host read it to run from this host.
fn scope() -> Option<Scope> {
    #[cfg(test)]
    if let Some(scope) = TEST_SCOPE.with(|slot| slot.get()) {
        return scope;
    }
    SCOPE.get().copied().flatten()
}

#[cfg(test)]
thread_local! {
    static TEST_SCOPE: std::cell::Cell<Option<Option<Scope>>> = const { std::cell::Cell::new(None) };
}

/// Runs `f` with `scope` as this run's scope on this thread.
#[cfg(test)]
fn with_test_scope<T>(scope: Option<Scope>, f: impl FnOnce() -> T) -> T {
    /// Clears the override when `f` returns or panics, so a failed test leaves nothing behind.
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_SCOPE.with(|slot| slot.set(None));
        }
    }
    TEST_SCOPE.with(|slot| slot.set(Some(scope)));
    let _reset = Reset;
    f()
}

/// Runs the fabric table. With a scope the checks outside it are reported as deferred,
/// and one named in `--only` that the scope leaves out is an error that says so.
pub(super) fn run(ctx: &Ctx, only: &[String], skip: &[String]) -> Vec<Row> {
    let Some(scope) = scope() else {
        return harness::run(CHECKS, ctx, only, skip);
    };
    let outside = |id: &str| !scope.checks().contains(&id);
    let known = |id: &str| CHECKS.iter().any(|c| c.id == id);
    let mut rows: Vec<Row> = only
        .iter()
        .filter(|id| known(id) && outside(id))
        .map(|id| {
            Row::error(
                id.clone(),
                "a check inside the --scope of this run",
                format!("outside --scope {}", scope.name()),
            )
            .with_fix("run it without --scope, or name a check of the scope (`nico-pre checks` lists the ids)")
        })
        .collect();
    let inside: Vec<Check> = CHECKS
        .iter()
        .filter(|c| !outside(c.id))
        .map(|c| Check {
            id: c.id,
            expected: c.expected,
            detail: c.detail,
            run: c.run,
        })
        .collect();
    // `--only` ids that name a check outside the scope are answered above; what is left selects
    // among the checks inside. Nothing left of a non-empty list selects nothing.
    let only_inside: Vec<String> = only
        .iter()
        .filter(|id| !known(id) || !outside(id))
        .cloned()
        .collect();
    // A `--skip` of a check outside the scope only removes its deferred result below; the harness
    // would take it for an id that names no check.
    let skip_inside: Vec<String> = skip
        .iter()
        .filter(|id| !known(id) || !outside(id))
        .cloned()
        .collect();
    if only.is_empty() || !only_inside.is_empty() {
        rows.extend(harness::run(&inside, ctx, &only_inside, &skip_inside));
    }
    if only.is_empty() {
        rows.extend(
            CHECKS
                .iter()
                .filter(|c| outside(c.id) && !skip.iter().any(|s| s == c.id))
                .map(|c| {
                    Row::new(
                        c.id,
                        Status::Skip,
                        c.expected,
                        format!("deferred: outside --scope {}", scope.name()),
                    )
                }),
        );
    }
    rows
}

pub(crate) const CHECKS: &[Check] = &[
    Check {
        id: "fabric.bgp.sessions",
        expected: "BGP sessions to the ToRs established with the expected ASNs",
        detail: "Reads: on the controller's DPU, over `siteControllers[].dpuSsh` or locally from \
                 media on the controller: FRR `show bgp summary json` for both uplinks and both \
                 address families; the ASN layout (the controller's ASN by `nodeId`, the ToR ASN \
                 from `datacenterAsn` or `torPeers`).\n\
                 Pass: a session Established on each uplink for IPv4 and for IPv6 where \
                 configured, with the local and remote ASNs the layout states; observed `sc1: 2 \
                 uplinks, 2 AFIs Established, local 4244766861, remote 65034`.\n\
                 Fail: a session not Established, or a different ASN; observed names uplink, \
                 state and ASNs; fix: the ToR config or the ASN layout.\n\
                 Skip: when `no DPU` and the host runs no FRR (MetalLB peers then; see \
                 `platform.metallb.ready`); a controller without `dpuSsh` when not run from \
                 media, reported as deferred.\n\
                 Test: fixture JSON from `show bgp summary json`; cases: both Established passes; \
                 one Idle fails; a remote ASN differing fails naming both; `no DPU` skips.",
        run: None,
    },
    Check {
        id: "fabric.mtu.path",
        expected: "a do-not-fragment packet the size of its MTU reaches the gateway of every segment",
        detail: "Reads: every segment's gateway and `mtu` (admin, each `controlPlaneOob`, each \
                 `managedHostBmc`, each `hostInband`) and `network.pathMtu`; `ping -M do -s \
                 <payload> -c 1` (tried up to three times before a silence counts as a drop) over SSH from a vantage point on the segment's side: \
                 `hosts.probeHosts.admin` for admin, `hosts.probeHosts.hostInband[]` by name for \
                 a hostInband segment, `hosts.bmcProbeHost` for the OOB and BMC segments. The \
                 size is the segment's `mtu`, at most `pathMtu`: a segment configured below the \
                 path MTU (the BMC and OOB segments are commonly 1500 on a 9000 fabric) is \
                 judged against its own.\n\
                 Pass: the packet is answered on every segment with a vantage point; observed \
                 `2 segments: each carries its MTU (9000); deferred: controlPlaneOob (no \
                 hosts.bmcProbeHost)`.\n\
                 Warn: a gateway that does not answer even a 128-byte probe, which says nothing \
                 about the MTU (ICMP may be filtered there); fix: allow echo from the probe \
                 host.\n\
                 Fail: the packet is dropped and a smaller one passes; observed names the \
                 segment, the vantage point and the largest size that passed, found from the \
                 MTU `ping` reports (probed before it is reported as passing, since a later hop can \
                 carry less) or by halving; fix: the switch or interface MTU on the path.\n\
                 Skip: when no segment has a vantage point stated; a segment without one is \
                 listed as deferred in the others' result. A probe host measures only the \
                 segment whose prefix holds its address: a gateway pinged from another \
                 segment is reached by routing, which can carry a packet the segment's own \
                 hosts could not send, so that segment is deferred, naming the host and the \
                 prefix. A probe host without `ping`, or whose \
                 `ping` cannot send the probe at all (no `-M`, no route), is an error, not a \
                 pass.\n\
                 Test: the search over a modelled path (passes at once; a drop is searched down \
                 or taken from the reported MTU; a silent gateway is not measured; a lost packet \
                 at the full size or in a step is not a drop; a `ping` that cannot run is an \
                 error); `ping` \
                 output captured from a Linux host; the whole check over a stand-in `ssh` whose \
                 link carries 9000 and then 1500 bytes.",
        run: Some(mtu::run),
    },
    Check {
        id: "fabric.evpn.route-targets",
        expected: "the route targets of the table are imported and exported as stated",
        detail: "Reads: with SMN on the control-plane DPU, over `dpuSsh` or from media: FRR `show \
                 bgp l2vpn evpn route json` and the rendered startup configuration on the DPU; \
                 `network.fnn.routeTargets` and the three EVPN route targets (managedNodeBmc, \
                 siteController, adminNetwork).\n\
                 Pass: the rendered configuration active and every route target of the table \
                 imported and exported as stated, with routes received for the three; observed `3 \
                 RTs received; 4 imports, 4 exports as stated`.\n\
                 Fail: a route target missing from import or export, or no routes received for \
                 one; observed names the RT and the direction; fix: the ToR or the site yaml.\n\
                 Skip: when `smn` is `SMN on the ToR` or `No SMN`.\n\
                 Test: fixture FRR JSON and a rendered configuration; cases: all present passes; \
                 one RT absent from import fails naming it; no routes for `adminNetwork` fails; \
                 SMN on the ToR skips.",
        run: None,
    },
    Check {
        id: "fabric.uplinks.lldp",
        expected: "both uplinks up with LLDP neighbours on the expected ToRs",
        detail: "Reads: on the DPU over `dpuSsh` or from media (the host itself without a DPU): \
                 `lldpcli show neighbors -f json`; `siteControllers[].uplinks` (port, tor, \
                 torPort) for the expected neighbours.\n\
                 Pass: both uplinks up with an LLDP neighbour on each, matching the expected ToR \
                 when named; observed `sc1: p0 -> dc1-tor-01 Ethernet1/1, p1 -> dc1-tor-02 \
                 Ethernet1/1`.\n\
                 Warn: a single uplink by design (one neighbour); `uplinks` absent, so only the \
                 neighbour count is checked.\n\
                 Fail: an uplink down or without a neighbour; observed names the port; fix: \
                 cabling or LLDP on the ToR.\n\
                 Skip: never.\n\
                 Test: fixture `lldpcli` JSON; cases: two neighbours passes; one missing fails; a \
                 wrong ToR fails naming both; a single uplink warns.",
        run: None,
    },
    Check {
        id: "fabric.evpn.peering",
        expected: "EVPN peering per the decision: a session to each ToR with type 5 routes, or each route server answering over multiple hops",
        detail: "Reads: the `evpn-overlay-peering` decision; on the DPU over `dpuSsh` or from \
                 media, FRR `show bgp l2vpn evpn summary json` and the type 5 route count; the \
                 route servers from the TOML.\n\
                 Pass: `ToR peering`: an EVPN session Established to each ToR with type 5 routes \
                 received; `Route servers`: each route server Established over multiple hops, at least \
                 two servers; observed per peer.\n\
                 Fail: a peer not Established, zero type 5 routes, fewer than two route servers; \
                 fix: the peer config.\n\
                 Skip: when `no DPU` without an overlay.\n\
                 Test: fixture JSON per option; cases: `ToR peering` with both ToRs Established \
                 passes; one Idle fails; `Route servers` with two servers passes; one server fails \
                 naming the count.",
        run: None,
    },
    Check {
        id: "fabric.loopback.filter",
        expected: "the loopback filter rejects a test prefix outside the allowed set",
        detail: "Reads: on the DPU over `dpuSsh` or from media, the FRR prefix lists and route \
                 maps applied to the uplink sessions; `forgeDpuLoopbackPrefix` and the allowed \
                 set; a test prefix outside it.\n\
                 Pass: the filter rejects the test prefix and permits the loopback prefix (a dry \
                 evaluation of the route map, or a test static advertised and checked with \
                 `advertised-routes`); observed `test prefix 192.0.2.0/24 rejected; loopback /26 \
                 permitted`.\n\
                 Fail: the test prefix permitted, or the loopback prefix rejected; fix: the \
                 prefix list.\n\
                 Skip: when `no DPU`.\n\
                 Test: fixture prefix lists; cases: the correct list passes; a permit-any list \
                 fails; the loopback prefix missing from the list fails naming it.",
        run: None,
    },
    Check {
        id: "fabric.default-route",
        expected: "each site controller has a default route via the next hop the plan states and each control-plane DPU's FRR a default route learnt the way the plan says",
        detail: "Reads: `network.defaultRoute` (`bgp` or `static`); on each site controller over \
                 SSH to its `hostName`: `ip -j route show default`; on each control-plane DPU \
                 over `dpuSsh`, inside the `doca-hbn` container found with `crictl`: `vtysh -c \
                 'show ip route 0.0.0.0/0 json'` (the DPU's user needs `sudo` for `crictl`). \
                 The host's next hop must be the DPU end of its control-plane /31 \
                 (`forgeControlPlanePrefix`), or with `no DPU` the admin segment's gateway; the \
                 host's own route is static whichever mechanism is stated, so only the next hop \
                 is judged there. On the DPU the protocol of the route FRR selects must be the \
                 mechanism.\n\
                 Pass: every host's lowest-metric default (or a multipath default holding it) \
                 goes via that next hop and every DPU selects a default of the stated protocol; \
                 observed `3 site controllers: default route via the DPU end of its \
                 control-plane /31; 3 DPUs: bgp default route`.\n\
                 Fail: a host without a default route or with one via another next hop (named \
                 with its interface); a DPU whose FRR has no default route, has routes but \
                 selects none, or selects one of another protocol (named); fix: the host's \
                 default route in netplan, or the BGP session and the default route the ToR \
                 advertises to the DPU.\n\
                 Warn: a multipath default that holds the next hop and others; fix: leave the \
                 DPU's next hop only.\n\
                 Skip: when `defaultRoute` is not stated or no site controller is. A controller \
                 without `dpuSsh` has its DPU listed as deferred, and with `no DPU` no DPU is read. A controller or DPU \
                 that cannot be read (no `ip`, no running `doca-hbn` container, unreadable \
                 output, a refused `sudo`, which is told from an empty container list; the error \
                 carries the first line of stderr) is an error, not a pass, and is named next \
                 to a failure when there is one. A multipath default with a member that has \
                 no gateway beside the right next hop is a warning too.\n\
                 Test: the judges over each way a host or a DPU can answer; FRR's JSON as FRR \
                 9.1 printed it for static and kernel defaults and for no route (captured in a \
                 container) and as BGP prints it (written by hand, not captured); the whole \
                 check over a stand-in `ssh` for the example's three controllers.",
        run: Some(default_route::run),
    },
    Check {
        id: "fabric.vip.return-path",
        expected: "each site controller sends the replies of every boot-path VIP back via the next hop the plan states, for every prefix the VIP serves",
        detail: "Reads: `network.serviceVips` (api, dhcp, dns, ntp, pxe), and with the `dpf` \
                 decision `Install` the DPU cluster VIP (`NICO_DPF_DPU_CLUSTER_VIP` in the setup, \
                 held by keepalived or advertised by MetalLB; it is not in `serviceVips`), \
                 looked up toward the admin prefix only; the prefixes the VIPs \
                 must answer (`network.segments.admin`, each `network.segments.hostInband`, each \
                 `network.segments.managedHostBmc`, whose BMCs and DPU OOB ports ask nico-dhcp, \
                 nico-dns and nico-ntp through the segment's relay, each \
                 `network.forgeOverlayPrefixes`), with one address in each other than its \
                 gateway; on each site controller over SSH to its `hostName`, one script: `ip -j \
                 route get <address> from <VIP> iif lo` for every VIP and prefix of the same \
                 address family, `ip -j rule show`, and `rp_filter` for `all` and every \
                 interface. The lookup is made as for a forwarded packet, so it answers for a VIP \
                 the host does not hold (MetalLB advertises its VIPs without putting them on an \
                 interface) and honours an `ip rule from <VIP>`; without `iif lo` the kernel \
                 refuses such a VIP with \"Network unreachable\". The next hop the plan states \
                 is the DPU end of the controller's control-plane /31 \
                 (`forgeControlPlanePrefix`), or with `no DPU` the admin segment's gateway, \
                 except that with `no DPU` the controller is on the admin segment, so a reply \
                 to an address of the admin prefix leaves directly, with no gateway.\n\
                 Pass: for every VIP and prefix the reply leaves via that next hop; observed `3 \
                 site controllers, 8 VIPs, 5 prefixes (40 replies): every one leaves via the DPU \
                 end of its control-plane /31`.\n\
                 Warn: strict reverse-path filtering on an interface the replies leave by (the \
                 larger of `all` and the interface's own setting is 1), which drops a reply from \
                 a VIP the host does not hold; fix: set it to 2 or 0.\n\
                 Fail: a reply that leaves by another interface or next hop, or directly on a \
                 link, or finds no route; observed names the controller, the VIP, the prefix, \
                 the interface and next hop found, and the `ip rule` that sends the VIP's \
                 traffic to another table when there is one; fix: the host default route or its \
                 static route in netplan, or that rule. A controller that cannot be reached is \
                 named next to a failure, and alone is an error, not a pass.\n\
                 Skip: when no VIP shares an address family with a prefix it must answer, or when \
                 no site controller is stated.\n\
                 Limit: it proves the controller's own routing only. The DPU's and the ToR's \
                 route imports stay with the EVPN checks. An `externalTrafficPolicy: Cluster` \
                 Service, which can answer from another node, is not read before Kubernetes \
                 exists.\n\
                 Test: the judge over answers of a controller (a default via the DPU passes; a \
                 second interface with a more specific route fails naming it; a diverting rule is \
                 named; strict `rp_filter` warns, and the larger of `all` and the interface's \
                 counts; a prefix with no route fails; a missing lookup is not a pass; with no \
                 DPU a direct reply passes for the admin prefix only); the \
                 script over a stand-in `ssh`; the whole check over the example site with an \
                 unreachable controller; the DPU cluster VIP looked up only with DPF, its \
                 diverted reply named, and no lookup for a missing or non-address value; a reply toward \
                 a `managedHostBmc` segment looked up at a non-gateway address and named when it \
                 leaves another way.",
        run: Some(return_path::run),
    },
    Check {
        id: "fabric.bgp.leaf-password",
        expected: "the leaf BGP session password establishes to each leaf",
        detail: "Reads: the leaf password by source (the site yaml's leaf-password fields), the \
                 leaf addresses; the FRR session state per leaf (`show bgp neighbors json`) and \
                 whether a password is in force.\n\
                 Pass: the session to each leaf Established with the password in force; observed \
                 `2 leaves Established with password`.\n\
                 Fail: a session stuck in Connect or Active with the password set (a mismatch), \
                 or Established without a password while one is configured; fix: align the \
                 password on the leaf.\n\
                 Skip: when no leaf password is configured.\n\
                 Test: fixture neighbour JSON; cases: Established with password passes; Active \
                 with password fails naming the mismatch; no password configured skips.",
        run: None,
    },
    Check {
        id: "fabric.dns.resolution",
        expected: "the API name resolves to the API VIP and, with External DNS, the .forge names to their VIPs, from the probe hosts through the site's resolver",
        detail: "Reads: `network.nameServer` as the resolver; `site.apiHostname` and \
                 `network.serviceVips.api`; with the decision `External DNS`, the `.forge` \
                 names NICo's services answer to (the list `config.helm-prereqs.rules` checks \
                 the built-in unbound for) and the VIPs `serviceVips` gives each; with `dpf` \
                 `Install`, the host of `hosts.registryHost.url` when it is a name, and the hosts of \
                 the DPF helm repositories (`NICO_DPF_HELM_REPO_CARBIDE`, `_OCI`, `_HTTPS`, \
                 setup.sh's default where one is unset or empty) and of `NICO_DPF_IMAGE_REPO` \
                 (default `nvcr.io/nvidia/doca/dpf-system`), each once, none for an address, \
                 a value that comes from a source, or text that is not a DNS name (it reaches \
                 a shell command, so only a name does, and it is quoted). One `dig` \
                 script over SSH on `hosts.probeHosts.admin` (which stands for the DPU network \
                 with DPF, and runs the registry and repository lookups) and on \
                 `hosts.bmcProbeHost`. A name is asked for `A` and `AAAA` and the addresses of \
                 both are compared, so a planned IPv6 VIP counts and an unplanned address of \
                 either family fails; a failed `AAAA` adds no address. The command's deadline \
                 grows with the number of lookups.\n\
                 Pass: every lookup answers the expected record; observed `2 vantage points, 4 \
                 lookups through 10.10.0.11 ok; api.site1.dc1.example.net -> 10.10.126.208`.\n\
                 Warn: the reverse lookup of the API VIP has no PTR record, or only a CNAME that \
                 leads to none; fix: add it to the reverse zone.\n\
                 Fail: NXDOMAIN, SERVFAIL, REFUSED, no answer from the resolver (after two \
                 tries), an answer with no records or with no address (a CNAME that leads \
                 nowhere), or `apiHostname` (or a `.forge` name) resolving to other addresses \
                 than the plan; observed names the query, the vantage point and both the \
                 answer and the expectation; fix: the records of the resolver.\n\
                 Skip: when no probe host is stated. The `.forge` lookups are left out with the \
                 built-in unbound, whose records do not exist before `setup.sh`; a segment \
                 without a probe host is listed as deferred in the result. A probe host \
                 without `dig` is an error, not a pass.\n\
                 Test: `dig` output captured from a Linux host against a local resolver \
                 (answers, PTR, REFUSED, NXDOMAIN, no server); the judge over each way a lookup \
                 can answer; the queries each decision adds; the repository names read from the \
                 setup (defaults, an address, a source, one host named three ways); the whole \
                 check over a stand-in `ssh` with a wrong address, an unplanned `AAAA`, a missing \
                 PTR and no BMC probe host; both families compared; the deadline.",
        run: Some(dns::run),
    },
    Check {
        id: "fabric.ntp.sync",
        expected: "every NTP server answers from the probe hosts with a synchronised stratum and an offset under a second",
        detail: "Reads: `network.ntpServers`; a short `python3` program over SSH on \
                 `hosts.probeHosts.admin` and `hosts.bmcProbeHost` sends an SNTP client packet \
                 to UDP port 123 of each server and prints the stratum, the leap indicator, \
                 the mode and the offset it computes from the four timestamps. No NTP package \
                 is needed on the probe host. The offset is measured against the probe host's \
                 own clock, so a probe host with a wrong clock shows every server as off.\n\
                 Pass: each server answers from each probe host with stratum 1 to 15, a leap \
                 indicator other than 3 and an offset under one second; observed `2 servers \
                 from 2 vantage points: stratum 2 to 3, largest offset 10 ms`.\n\
                 Fail: no answer to two tries of 2 seconds each (the command's deadline grows with \
                 the number of servers, 4 seconds each, at least 30), stratum 16 or leap indicator 3 \
                 (unsynchronised), stratum 0 (a kiss-o'-death reply), a reply that is not from \
                 a server, or an offset of a second or more; observed names the server, the \
                 vantage point and the reason; fix: the NTP source, its reachability on UDP \
                 123, or the clock of the probe host.\n\
                 Skip: when `ntpServers` is empty or no probe host is stated; a segment \
                 without a probe host is listed as deferred in the result. A probe host \
                 without `python3` is an error, not a pass.\n\
                 Test: the real query program against a one-shot SNTP responder on localhost \
                 with set stratum, leap indicator and offset (skipped where `python3` is not \
                 installed), including a lost first datagram asked again; the judge over each way a server can answer; the whole check over \
                 a stand-in `ssh` with an unsynchronised server, a large offset, a missing \
                 `python3` and no BMC probe host.",
        run: Some(ntp::run),
    },
    Check {
        id: "fabric.pxe.fetch",
        expected: "from each host-side probe host, nico-pxe answers on its VIP and serves the host boot artifact completely",
        detail: "Reads: `network.serviceVips.pxe`; two `curl` runs over SSH on \
                 `hosts.probeHosts.admin` and on each `hosts.probeHosts.hostInband[]` entry: a \
                 `HEAD` of `/public/blobs/internal/x86_64/scout.efi`, the artifact every host's \
                 iPXE script chains, for the status and the `Content-Length`, then the download \
                 to nowhere with the bytes received and the time (a transfer that falls below \
                 1 KB/s for 20 seconds is stopped; the whole download is allowed 600 seconds). \
                 A large transfer shows faults a ping does not: a TCP MSS or VXLAN MTU that is \
                 too big stalls or resets it.\n\
                 Pass: every probe host receives HTTP 2xx and a body whose size equals the \
                 `Content-Length`; observed `2 probe hosts fetched scout.efi from \
                 10.10.126.197 (100000 bytes): sizes match, slowest 80.0 MB/s`.\n\
                 Warn: nico-pxe does not answer from any probe host (a connection refused or \
                 timed out everywhere): it may not be deployed yet, or the reply path of the VIP \
                 is broken, which this check cannot tell apart; fix: deploy it and run this \
                 again, and see `fabric.vip.return-path` if it is deployed.\n\
                 Fail: a connect failure from some probe hosts only, an HTTP error, no \
                 `Content-Length`, a connection reset or an empty reply on the `HEAD` (something \
                 answered, so it is not the silence of the warning above), a connection closed \
                 early, a stall, or a short body; \
                 observed names the stage reached (connect, headers, body), the probe host and \
                 the bytes received of the length; fix: the return path, the path MTU or MSS, or \
                 the announcement of the VIP.\n\
                 Skip: when no `probeHosts` entry is stated. A probe host without `curl` is an \
                 error, not a pass. Not covered here: a fetch from the DPU of an ingested \
                 managed host (it needs NICo), and the aarch64 BFB, which only DPUs fetch.\n\
                 Test: `curl` output captured from a Linux host against a local server (a full \
                 file, a 404, a body cut after 40000 of 100000 bytes, a refused connection); the \
                 forms the captures lack (timeout, reset, stall, error only on the download, \
                 short body without an error, no length); the whole check over a stand-in `ssh`.",
        run: None,
    },
    Check {
        id: "fabric.dhcp.relay",
        expected: "a discover from each BMC and hostInband segment reaches the planned DHCP VIP with Option 82, and no other server answers",
        detail: "Reads: the BMC and hostInband segments; the planned nico-dhcp VIP \
                 (`serviceVips.dhcp`), held on a site controller or the probe host for \
                 the check; a DHCPDISCOVER sent from `hosts.bmcProbeHost` and each \
                 `hosts.probeHosts.hostInband[]` entry.\n\
                 Pass: the discover arrives at the VIP from every segment with Option 82 (circuit \
                 and remote id) and no other server offers; observed `3 segments relayed with \
                 Option 82; no foreign offers`.\n\
                 Fail: a segment whose discover does not arrive, arrives without Option 82, or \
                 draws an offer from another server (named by address); fix: the relay on the \
                 ToR, or the rogue server.\n\
                 Skip: when the VIP cannot be held before setup.sh, reported as such (the check \
                 then runs after install); a segment with no probe host stated, reported as \
                 deferred.\n\
                 Test: a Linux-only test with two network namespaces and a relay (ignored on \
                 macOS); cases: relayed with Option 82 passes; without Option 82 fails; a second \
                 responder fails naming it.",
        run: None,
    },
    Check {
        id: "fabric.registry.tls",
        expected: "the registry's TLS handshake succeeds from a DPU-network vantage point",
        detail: "Reads: `hosts.registryHost` (`url`, and `caSource` when it is a `file:`); the \
                 `dpf` decision; `hosts.probeHosts.admin`, which stands for the DPU network. \
                 One `curl` there asks the registry for `/v2/`, verifying against the CA of \
                 `caSource`, sent on stdin and written to a temporary file that is removed \
                 (the probe host's own bundle when no `caSource` is stated).\n\
                 Pass: the handshake completes with a chain to the CA and `/v2/` answers 200 or \
                 401; observed `registry.site1:5000 from probeHosts.admin 10.10.63.130: TLS ok, \
                 /v2/ answered 401`.\n\
                 Warn: TLS is fine but `/v2/` answers another status (the name may reach \
                 another service).\n\
                 Fail: the name does not resolve, no connection (refused, no route, timed out), \
                 the handshake fails, or the certificate is not trusted (observed names the \
                 subject and issuer the registry presented); fix: the DNS, the route, or \
                 `caSource`.\n\
                 Skip: when `dpf` is not `Install` (no DPU pulls images); with no \
                 `hosts.registryHost`; a registry given as `http://`; no \
                 `hosts.probeHosts.admin`. A `caSource` that is not a readable `file:` PEM is an \
                 error.\n\
                 Test: curl 8.14 output captured against a local TLS server with a throwaway CA \
                 (trusted 401 and 404, an untrusted CA, a certificate for another name, \
                 refused, an unresolvable name, a port without TLS); the script run here with a \
                 stand-in `curl` to prove the CA arrives on stdin and the file is removed; the \
                 whole check over a stand-in `ssh`.",
        run: None,
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    fn ids(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.id.as_str()).collect()
    }

    /// With a scope the checks outside it are one deferred result each, naming the scope, and the
    /// ones inside run: here `fabric.dhcp.relay`, which is not written yet, answers for itself.
    #[test]
    fn a_scope_defers_the_checks_outside_it() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let all: Vec<&str> = CHECKS.iter().map(|c| c.id).collect();
            for scope in [Scope::Services, Scope::PreDpu] {
                // The checks of the scope are skipped by name so none runs a process here.
                let skip: Vec<String> = scope.checks().iter().map(|c| c.to_string()).collect();
                let rows = with_test_scope(Some(scope), || run(ctx, &[], &skip));
                let want: Vec<&str> = all
                    .iter()
                    .copied()
                    .filter(|id| !scope.checks().contains(id))
                    .collect();
                assert_eq!(ids(&rows), want, "{}", scope.name());
                for r in &rows {
                    assert_eq!(r.status, Status::Skip, "{}", r.id);
                    assert_eq!(
                        r.observed,
                        format!("deferred: outside --scope {}", scope.name()),
                        "{}",
                        r.id
                    );
                }
            }
            // Every check a scope names exists.
            for scope in [Scope::Services, Scope::PreDpu] {
                for id in scope.checks() {
                    assert!(all.contains(id), "{id} is not a fabric check");
                }
            }
        });
    }

    /// `--only` selects among the checks of the scope; one the scope leaves out is an error that
    /// says so, and no deferred results are added for what was not asked for.
    #[test]
    fn only_inside_a_scope() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let inside = vec!["fabric.dhcp.relay".to_string()];
            let rows = with_test_scope(Some(Scope::Services), || run(ctx, &inside, &[]));
            assert_eq!(ids(&rows), ["fabric.dhcp.relay"]);
            assert_eq!(rows[0].observed, "not implemented yet");

            let outside = vec!["fabric.vip.return-path".to_string()];
            let rows = with_test_scope(Some(Scope::PreDpu), || run(ctx, &outside, &[]));
            assert_eq!(ids(&rows), ["fabric.vip.return-path"]);
            assert_eq!(rows[0].status, Status::Error);
            assert_eq!(rows[0].observed, "outside --scope pre-dpu");

            // One of each: the error and the check that runs.
            let both = vec![
                "fabric.vip.return-path".to_string(),
                "fabric.dhcp.relay".to_string(),
            ];
            let rows = with_test_scope(Some(Scope::Services), || run(ctx, &both, &[]));
            assert_eq!(ids(&rows), ["fabric.vip.return-path", "fabric.dhcp.relay"]);

            // A misspelt id is the harness's error, scope or not.
            let unknown = vec!["fabric.nope".to_string()];
            let rows = with_test_scope(Some(Scope::Services), || run(ctx, &unknown, &[]));
            assert_eq!(ids(&rows), ["fabric.nope"]);
            assert_eq!(rows[0].observed, "unknown check id");
        });
    }

    /// `--skip` removes a deferred result too, and without a scope the whole table runs as before.
    #[test]
    fn skip_and_no_scope() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let skip: Vec<String> = Scope::Services
                .checks()
                .iter()
                .map(|c| c.to_string())
                .chain(["fabric.registry.tls".to_string()])
                .collect();
            let rows = with_test_scope(Some(Scope::Services), || run(ctx, &[], &skip));
            assert!(!ids(&rows).contains(&"fabric.registry.tls"));
            assert_eq!(
                rows.len(),
                CHECKS.len() - Scope::Services.checks().len() - 1
            );
            // No scope: the harness runs every check; those not written say so.
            let only = vec!["fabric.dhcp.relay".to_string()];
            let rows = with_test_scope(None, || run(ctx, &only, &[]));
            assert_eq!(ids(&rows), ["fabric.dhcp.relay"]);
        });
    }
}
