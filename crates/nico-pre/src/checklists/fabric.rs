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

mod bfb_registry;
mod bgp_sessions;
pub(in crate::checklists) mod bmc_gateway;
mod bmc_routes;
mod cluster_vip;
mod curl;
mod default_route;
pub(in crate::checklists) mod dhcp_api_path;
mod dhcp_api_placement;
mod dns;
mod evpn_peering;
pub(in crate::checklists) mod frr;
mod hostname;
mod kube;
mod leaf_password;
mod lldp;
mod mtu;
mod ntp;
mod registry_tls;
mod return_path;
mod route_targets;
mod vantage;

use std::sync::OnceLock;

use crate::check::{Row, Status};
use crate::harness::{self, Check, Ctx};

/// Which checks can run at a stage of the bring-up, as `--scope` selects them. The others are
/// reported as deferred, naming the scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Scope {
    /// What needs the DPF operator installed (`setup.sh` phase 5b) and Core not yet deployed
    /// (phase 6): the registry the DPUs pull from and the DPU-cluster endpoint answer from a site
    /// controller. Before phase 5b nothing owns the VIP and there is no `bfb-registry`, so a probe
    /// cannot pass; a run without this scope defers these checks. The question whether a DPU
    /// reaches them is an `ingest` check.
    DpfInstalled,
    /// What needs Core deployed (`setup.sh` phase 6): a relayed DHCP request sent from a site
    /// controller reaches the NICo DHCP server and its hook reaches the NICo API, and the DHCP and
    /// API pods run on different nodes. Before Core there is no DHCP server to answer; a run
    /// without this scope defers the checks.
    CoreInstalled,
    /// Every check of the table, the staged ones included, whatever the stage of the bring-up:
    /// a check that cannot pass yet fails or errors in its own row.
    All,
}

/// The scopes whose checks a run without a scope leaves out, since they can pass only at a later
/// stage of the bring-up.
const STAGED: [Scope; 2] = [Scope::DpfInstalled, Scope::CoreInstalled];

impl Scope {
    fn name(self) -> &'static str {
        match self {
            Scope::DpfInstalled => "dpf-installed",
            Scope::CoreInstalled => "core-installed",
            Scope::All => "all",
        }
    }

    /// Where in the bring-up the checks of a staged scope become possible, for the text that
    /// defers them.
    fn stage(self) -> &'static str {
        match self {
            Scope::DpfInstalled => "after setup.sh phase 5b, before Core",
            Scope::CoreInstalled => "after setup.sh phase 6, with Core deployed",
            Scope::All => "",
        }
    }

    /// The staged scope that holds the check `id`, if any.
    fn staged_for(id: &str) -> Option<Scope> {
        STAGED.into_iter().find(|s| s.checks().contains(&id))
    }

    /// The checks of the scope. `All` names none here: it takes every check, see [`Scope::includes`].
    fn checks(self) -> &'static [&'static str] {
        match self {
            Scope::DpfInstalled => &["fabric.dpf.bfb-registry", "fabric.dpf.cluster-vip"],
            Scope::CoreInstalled => &["fabric.dhcp.api-path", "fabric.dhcp.api-placement"],
            Scope::All => &[],
        }
    }

    /// Whether a run with this scope runs the check `id`. The hostname check runs in every scope:
    /// a machine that cannot resolve its own hostname makes every read of the run wait, and the
    /// scoped runs read machines too.
    fn includes(self, id: &str) -> bool {
        self == Scope::All || id == HOSTNAME_CHECK || self.checks().contains(&id)
    }
}

/// The check that explains the timeouts of the reads after it: it runs whatever the scope.
const HOSTNAME_CHECK: &str = "fabric.dpu.hostname";

/// Whether a run with `scope` leaves the check `id` out: with a scope, a check it does not
/// include; without one, a check of a staged scope.
fn is_outside(scope: Option<Scope>, id: &str) -> bool {
    match scope {
        Some(scope) => !scope.includes(id),
        None => Scope::staged_for(id).is_some(),
    }
}

static SCOPE: OnceLock<Option<Scope>> = OnceLock::new();

/// Sets the scope of this run, from the command line. Set once, before the checklist runs.
pub(crate) fn configure_scope(scope: Option<Scope>) {
    SCOPE.set(scope).ok();
}

/// The scope of this run.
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

/// Why the check `id` is not run: it lies outside the scope of this run, or it needs the staged
/// scope that is not given (the checks of [`STAGED`] are left out of a run without a scope).
fn deferral(scope: Option<Scope>, id: &str) -> String {
    match (scope, Scope::staged_for(id)) {
        (Some(scope), _) => format!("outside --scope {}", scope.name()),
        (None, Some(staged)) => format!("needs --scope {} ({})", staged.name(), staged.stage()),
        (None, None) => String::new(),
    }
}

/// Runs the fabric table. With a scope the checks outside it are reported as deferred, and one
/// named in `--only` that the scope leaves out is an error that says so. Without a scope the
/// whole table runs but for the checks of the [`STAGED`] scopes, which are deferred the same
/// way, since they can pass only at a later stage of the bring-up. With `--scope all` the whole
/// table runs.
pub(super) fn run(ctx: &Ctx, only: &[String], skip: &[String]) -> Vec<Row> {
    let scope = scope();
    let outside = |id: &str| is_outside(scope, id);
    let known = |id: &str| CHECKS.iter().any(|c| c.id == id);
    let mut rows: Vec<Row> = only
        .iter()
        .filter(|id| known(id) && outside(id))
        .map(|id| {
            let (expected, fix) = match (scope, Scope::staged_for(id)) {
                (Some(_), staged) => (
                    "a check inside the --scope of this run",
                    // The scope that runs it, when it has one: a rerun without --scope would
                    // defer it again.
                    staged.map_or(
                        "run it without --scope, or name a check of the scope (`nico-pre checks` lists the ids)".to_string(),
                        |s| format!("run it with `--scope {}` {}, or `--scope all`", s.name(), s.stage()),
                    ),
                ),
                (None, staged) => (
                    "a check of a run without --scope",
                    staged.map_or(String::new(), |s| {
                        format!("run it with `--scope {}` {}", s.name(), s.stage())
                    }),
                ),
            };
            Row::error(id.clone(), expected, deferral(scope, id)).with_fix(fix)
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
    // Argument errors (an unknown id, an id in both lists) are found against the whole table, so
    // they are said whatever the scope leaves out; the lists the harness gets hold only ids it
    // runs, so none is said twice.
    rows.extend(harness::argument_rows(CHECKS, only, skip));
    let only_inside: Vec<String> = only
        .iter()
        .filter(|id| known(id) && !outside(id) && !skip.contains(id))
        .cloned()
        .collect();
    let skip_inside: Vec<String> = skip
        .iter()
        .filter(|id| known(id) && !outside(id) && !only.contains(id))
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
                        format!("deferred: {}", deferral(scope, c.id)),
                    )
                }),
        );
    }
    rows
}

pub(crate) const CHECKS: &[Check] = &[
    Check {
        id: "fabric.dpu.hostname",
        expected: "each site controller and control-plane DPU resolves its own hostname",
        detail: "Reads: over SSH, on each site controller (to its `hostName`) and on each \
                 control-plane DPU over `dpuSsh` (with `no DPU` the controllers only): the \
                 machine's `hostname`, whether `getent ahosts` finds it, and whether `sudo -n \
                 true` prints `unable to resolve host` (`sudo` then waits for the failed lookup \
                 before every command, so the checks that read the machine through `sudo` are \
                 slow or run out of time). The check comes first in the table so its reason \
                 stands before the timeouts it explains, and it runs in every `--scope`. A read \
                 that times out in another check does not name this check as the likely cause \
                 (the decision of #10491): its reason is already in the report, first.\n\
                 Pass: every machine resolves its hostname and `sudo` prints no warning; \
                 observed `sc1 (host1), the DPU of sc1 (dpu1)`.\n\
                 Fail: a machine whose hostname does not resolve, or whose `sudo` warns; the \
                 machine and its hostname are named; fix: add the hostname to `/etc/hosts` \
                 there (for example `127.0.1.1 <hostname>`), or make the resolver answer for \
                 it.\n\
                 Skip: none. A DPU without `dpuSsh` is listed as deferred in the result. A \
                 machine that cannot be read, that prints no hostname, that has no `getent`, or \
                 whose `sudo -n true` fails for any reason but the warning (it wants a \
                 password), is an error, not a pass.\n\
                 Test: the parse of the three sections, each way a hostname fails, and the \
                 whole check over a stand-in `ssh`.",
        run: Some(hostname::run),
    },
    Check {
        id: "fabric.bgp.sessions",
        expected: "BGP sessions to the ToRs established with the expected ASNs",
        detail: "Reads: on each control-plane DPU over `dpuSsh`, inside the `doca-hbn` container \
                 found with `crictl`: FRR `vtysh -c 'show bgp summary json'` (the DPU's user needs \
                 `sudo` for `crictl`); the peers of the uplinks (`p0_if`, `p1_if`, or the ports \
                 `siteControllers[].uplinks` lists, which FRR names by the interface); the ToR's \
                 ASN (`datacenterAsn`) and the DPU's (`bgpAsnStart` plus its `nodeId`, or \
                 `asnLayout`).\n\
                 Pass: every uplink's peer has an IPv4 session, and an IPv6 one where it is \
                 configured, Established with the stated local and remote ASNs; observed `sc1: \
                 p0_if, p1_if Established (IPv4), local 4244766861, remote 65034`.\n\
                 Fail: an uplink with no IPv4 session, a session in any state but Established \
                 (named), or an Established one with another ASN (both named); fix: the ToR's \
                 BGP configuration toward the DPU's ports, or the ASN layout in the site \
                 definition.\n\
                 Skip: with `no DPU`, where the controllers run no FRR and MetalLB peers with the \
                 ToRs (see `platform.metallb.ready`); when no controller states `dpuSsh`. A \
                 controller without it is listed as deferred in the others' result. A DPU that \
                 cannot be read (no running `doca-hbn` container, unreadable output, a refused \
                 `sudo`; the error carries the first line of stderr) is an error, not a pass.\n\
                 Test: FRR's JSON as FRR 9.1 printed it for unnumbered peers (captured in two \
                 containers: Established, a differing password, the peer gone); the judge over \
                 each failure; the whole check over a stand-in `ssh` for the example's three \
                 controllers.",
        run: Some(bgp_sessions::run),
    },
    Check {
        id: "fabric.mtu.path",
        expected: "a do-not-fragment packet the size of its MTU reaches the gateway of every segment from a site controller",
        detail: "Reads: every segment's gateway and `mtu` (admin, each `controlPlaneOob`, each \
                 `managedHostBmc`, each `hostInband`) and `network.pathMtu`; `ping -M do -s \
                 <payload> -c 1` (tried up to three times before a silence counts as a drop) over \
                 SSH on the first site controller. The size is the segment's `mtu`, at most \
                 `pathMtu`: a segment configured below the path MTU (the BMC and OOB segments are \
                 commonly 1500 on a 9000 fabric) is judged against its own. A site controller is in \
                 none of these segments, so a result is the controller's path to the gateway, not \
                 what a host in the segment can send: that is `ingest.admin-data.mtu` and its \
                 siblings (planned for v2.7).\n\
                 Pass: the packet is answered on every segment; observed `5 segments: each carries \
                 its MTU (1500, 9000)`.\n\
                 Warn: a gateway that does not answer even a 128-byte probe, which says nothing \
                 about the MTU (ICMP may be filtered there); fix: allow echo from the site \
                 controller.\n\
                 Fail: the packet is dropped and a smaller one passes; observed names the segment, \
                 the site controller and the largest size that passed, found from the MTU `ping` \
                 reports (probed before it is reported as passing, since a later hop can carry \
                 less) or by halving; fix: the switch or interface MTU on the path.\n\
                 Skip: never. A site controller without `ping`, or whose `ping` cannot send the \
                 probe at all (no `-M`, no route), is an error, not a pass.\n\
                 Test: the search over a modelled path (passes at once; a drop is searched down or \
                 taken from the reported MTU; a silent gateway is not measured; a lost packet at \
                 the full size or in a step is not a drop; a `ping` that cannot run is an error); \
                 `ping` output captured from a Linux host; the whole check over a stand-in `ssh` \
                 whose link carries 9000 and then 1500 bytes.",
        run: Some(mtu::run),
    },
    Check {
        id: "fabric.evpn.route-targets",
        expected: "the route targets of the table are imported and exported as stated",
        detail: "Reads: with the SMN on the control-plane DPU, on each DPU over `dpuSsh`, inside \
                 the `doca-hbn` container: FRR `show running-config` for the BGP instance of the \
                 control-plane VRF (`vpc_<network.fnn.controlPlaneVni>`) and `show bgp l2vpn evpn \
                 route json`; `network.fnn.routeTargets` (managedNodeBmc, adminNetwork, \
                 siteController), `datacenterAsn` for the imports, and `siteControllerRoutesAsn` of \
                 the control-plane DPU site yaml (else `datacenterAsn`) for the export, as the \
                 DPU's startup configuration renders them. Route targets the site yaml adds \
                 (`routeTargetsToImport`) are not judged.\n\
                 Pass: the VRF imports the three route targets and exports the site controller one, \
                 and EVPN routes learned from a peer carry the managedNodeBmc and adminNetwork \
                 targets (the DPU originates the site controller target itself, so a route with it \
                 proves nothing, and a route the DPU originates is not counted as received); \
                 observed `sc1: vpc_60020 imports 65034:900, 65034:50400, 65034:50100, exports \
                 65034:50100; routes received for 65034:900, 65034:50400`.\n\
                 Fail: a route target missing from the imports or the export, or no EVPN route \
                 carrying one of the two the DPU does not originate; observed names the route \
                 target, what it is for and the direction; a VRF FRR has no BGP instance for is \
                 named; fix: the `fnn` block of the site yaml, or the route targets the ToR \
                 advertises.\n\
                 Skip: when the `smn` decision (stated, or read from the site yaml: an `fnn` block) \
                 is not `SMN on the control-plane DPU`, with `no DPU`, without `network.fnn`, or \
                 when no controller states `dpuSsh` (a controller without it is deferred in the \
                 others' result). A DPU that cannot be read is an error, not a pass.\n\
                 Test: FRR's running configuration as FRR 9.1 printed it for a VRF's route targets \
                 (captured in a container); EVPN routes written by hand (the containers have no VRF \
                 device, so no type 5 route could be captured), the empty table as FRR prints it, \
                 and a route target only a locally originated path carries; the judge over each \
                 difference; the whole check over a stand-in `ssh` for the example's three \
                 controllers.",
        run: Some(route_targets::run),
    },
    Check {
        id: "fabric.uplinks.lldp",
        expected: "both uplinks up with LLDP neighbours on the expected ToRs",
        detail: "Reads: in the OS of each control-plane DPU over `dpuSsh` (the site controller \
                 itself over SSH to its `hostName` with `no DPU`): `sudo lldpcli show neighbors \
                 -f json0` (`json0`, because `-f json` prints `interface` as an object for one \
                 neighbour and a list for several) and `ip -j link show dev <port>` for each \
                 uplink; `siteControllers[].uplinks` (port, tor, torPort) for the ports and the \
                 expected neighbours, and `p0` and `p1` for a DPU whose list is absent. The \
                 ToR is compared with the neighbour's LLDP system name (case and a domain \
                 suffix ignored), `torPort` with its port id or port description.\n\
                 Pass: each uplink's link is up with an LLDP neighbour that is the ToR and port \
                 named; observed `sc1: p0 -> dc1-tor-01 Ethernet1/1, p1 -> dc1-tor-02 \
                 Ethernet1/1`.\n\
                 Warn: one uplink listed (no path survives its loss), or `uplinks` absent, so \
                 the neighbours were counted and not compared with the cabling plan.\n\
                 Fail: an uplink whose link is down, that has no neighbour, or whose neighbour \
                 is another ToR or port (both named); fix: the cabling, LLDP on the ToR port, \
                 or the list.\n\
                 Skip: only when no uplink could be read; a controller whose uplinks cannot be \
                 known (no `dpuSsh`; with `no DPU` no `uplinks` list) is listed as deferred in \
                 the others' result. A machine that cannot be read (no `lldpcli`, a refused \
                 `sudo`, no such interface; the error carries the first line of the output) is \
                 an error, not a pass.\n\
                 Test: `lldpcli` and `ip` output as lldpd 1.0.16 and iproute2 printed it with \
                 two daemons across a veth pair (captured in a container); the judge over each \
                 difference from the plan; the whole check over a stand-in `ssh`.",
        run: Some(lldp::run),
    },
    Check {
        id: "fabric.bmc-segments.gateway",
        expected: "each site controller reaches the gateway of every managed-host BMC segment",
        detail: "Reads: each `network.segments.managedHostBmc` gateway (where the segment's \
                 DHCP relay runs and where NICo's replies to the BMCs go first); on each site \
                 controller over SSH to its `hostName`, one script with `ping -c 3 -W 2` per \
                 gateway (one reply is enough). The controller sends the echo over its own path, \
                 the DPU, the ToR and the overlay, so nothing is placed in the segment and \
                 nothing changes in the network.\n\
                 Pass: every controller gets an answer from every gateway; observed `3 site \
                 controllers reach the gateway of every managed-host BMC segment (2 gateways)`.\n\
                 Warn: a gateway that does not answer and says nothing, which says nothing about \
                 the path (ICMP may be filtered there); fix: allow echo from the controllers, or \
                 use `fabric.bmc-segments.routes`.\n\
                 Fail: no route toward the gateway, or a router on the way answering \
                 \"unreachable\"; observed names the controller, the gateway, the segment and \
                 `ping`'s own words; fix: the DPU's import of the BMC networks and the ToR's \
                 advertisement of the prefix.\n\
                 Skip: with no `managedHostBmc` segment or no site controller. A controller that \
                 cannot be reached, or has no `ping`, is an error, not a pass.\n\
                 Test: `ping` output as iputils printed it for a gateway that answers, a silent \
                 one, an address nobody holds and no route (captured in containers; a router's \
                 \"unreachable\" is written by hand); the script; the whole check over a stand-in \
                 `ssh` for the example's three controllers.",
        run: Some(bmc_gateway::run),
    },
    Check {
        id: "fabric.bmc-segments.routes",
        expected: "each control-plane DPU has a route covering every managed-host BMC segment",
        detail: "Reads: each `network.segments.managedHostBmc` segment (the BMC and DPU OOB ports \
                 of the managed hosts: NICo's services answer them through the control plane, so \
                 the replies need a route there); on each control-plane DPU over `dpuSsh`, inside \
                 the `doca-hbn` container: FRR's routing table, `show ip route [vrf <vrf>] json` \
                 (`show ipv6 route` too when a segment is IPv6). From the routes FRR has \
                 installed it works out, as the kernel would for a packet, the longest installed \
                 match for every part of each segment: the segment is split where a more specific \
                 route lies in it. A route in the RIB that FRR did not install carries nothing and \
                 does not count. With the SMN on the DPU the table is the control-plane VRF's \
                 (`vpc_<network.fnn.controlPlaneVni>`), where the datacenter's export of the BMC \
                 networks (route target 900) is imported; otherwise the default VRF's. Nothing has \
                 to be in the segment.\n\
                 Pass: installed routes that forward every part of the segment, an aggregate \
                 included; observed `sc1: 2 BMC segment prefixes routed (bgp) in VRF vpc_60020`.\n\
                 Warn: only the default route carries the segment, or a route covers only part of \
                 it: the traffic may arrive, but not by the route the datacenter was to advertise; \
                 fix: advertise the BMC segment prefixes to the DPU.\n\
                 Fail: no installed route at all, not even a default; the longest installed match \
                 of any part of the segment is a discard route (a blackhole, reject or prohibit \
                 route, or a next hop FRR marks `unreachable`), whether it covers the segment or \
                 only a piece of it (forwarding routes that cover everything the discard would \
                 have taken do not fail); or a route in the RIB for the segment that was not \
                 installed (its next hop is not resolved) with no installed route more specific \
                 than the default; observed names the controller's DPU and the segment; fix: the \
                 datacenter's export and the DPU's import of the BMC networks, or the ToR's \
                 advertisement.\n\
                 Skip: with `no DPU`, with no `managedHostBmc` segment, or when no controller \
                 states `dpuSsh` (a controller without it is deferred in the others' result). A DPU \
                 that cannot be read, or a VRF it does not have (FRR's words are in the error), is \
                 an error, not a pass. A table too large for the output limit is unreadable JSON \
                 and is reported as an error.\n\
                 Test: FRR's output as FRR 9.1 printed it for an address under an aggregate, one \
                 only the default route covers, one nothing covers, and a VRF it does not have \
                 (captured in a container; the BGP-learnt protocol is not, only static and kernel \
                 routes; a table with several prefixes is built from the same entry shape); the \
                 judge over a covering route, the default, a partial cover, none, a blackhole, a \
                 reject route, an `unreachable`-only next hop and a route that is not installed; \
                 the longest installed match over an uninstalled more specific route, a discard \
                 beside a forwarding route, a discard under an aggregate with and without \
                 forwarding exceptions, and a discard of the segment's own prefix; the whole check \
                 over a stand-in `ssh` for the example's three controllers.",
        run: Some(bmc_routes::run),
    },
    Check {
        id: "fabric.evpn.peering",
        expected: "EVPN peering per the decision: a session to each ToR with EVPN routes received, or each route server answering",
        detail: "Reads: the `evpn-overlay-peering` decision; on each control-plane DPU over \
                 `dpuSsh`, inside the `doca-hbn` container: with `ToR peering`, FRR `show bgp \
                 summary json` for the EVPN family of the uplink peers (`p0_if`, `p1_if`, or the \
                 ports `siteControllers[].uplinks` lists); with `Route servers`, `route_servers` \
                 from the NICo TOML and a TCP connect to each on port 179 from the container \
                 (a container without `timeout` or `bash` is a probe that could not run, an \
                 error, not a refused connection). \
                 The control-plane DPUs do not peer with route servers (their startup \
                 configuration has none; NICo configures the managed DPUs), so what can be shown \
                 before NICo is that each server answers on the BGP port from the DPU's network \
                 position, not that a session exists.\n\
                 Pass: `ToR peering`: every uplink has an EVPN session Established that has \
                 received EVPN routes (FRR counts every EVPN route type, the type 5 routes of \
                 the L3 VNI among them); observed `sc1: EVPN sessions Established: p0_if (12 \
                 routes received), p1_if (12 routes received)`. `Route servers`: at least two \
                 listed, and each DPU connects to every one; observed `sc1: 2 route servers \
                 accept TCP 179`.\n\
                 Fail: a peer with no EVPN session, a session not Established (named), one \
                 Established that received nothing, fewer than two distinct route servers listed, or a \
                 route server that does not accept the connection (named); fix: the ToR's EVPN \
                 address family toward the DPU, or the route servers' reachability and \
                 listener.\n\
                 Skip: with `no DPU`, or when no controller states `dpuSsh` (a controller \
                 without it is deferred in the others' result). A DPU that cannot be read is an \
                 error, not a pass; so is a `route_servers` entry that is not an address.\n\
                 Test: FRR's summary as FRR 9.1 printed it (captured in two containers) for \
                 each session state, and written by hand for EVPN routes received (the \
                 containers cannot carry a type 5 route: no VRF device); the probe's parsing; \
                 the whole check over a stand-in `ssh` for each option.",
        run: Some(evpn_peering::run),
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
                 route get <address> from <VIP> iif lo` for every IPv4 VIP and IPv4 prefix (the \
                 control plane has no IPv6, and the next hop of the plan is one IPv4 address, so \
                 an IPv6 reply is not looked up and the result names how many), `ip -j rule \
                 show`, and `rp_filter` for `all` and every \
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
                 Skip: when no IPv4 VIP shares an address family with a prefix it must answer, or \
                 when no site controller is stated.\n\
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
        detail: "Reads: whether the DPUs were built with a leaf password \
                 (`installWithLeafPassword` in the control-plane DPU site yaml; the password is \
                 never in a file, so it is not read or asked for); on each control-plane DPU \
                 over `dpuSsh`, inside the `doca-hbn` container: FRR `show bgp neighbors json`, \
                 which says whether a session has a password in force without printing it.\n\
                 Pass: the session of every uplink (`p0_if`, `p1_if`, or the ports \
                 `siteControllers[].uplinks` lists) Established with the password in force; \
                 observed `sc1: p0_if, p1_if Established with the password in force`.\n\
                 Fail: a session not Established with the password set (it differs from the \
                 leaf's, or the leaf does not answer), not Established with none in force, \
                 Established with none in force though one is configured, or an uplink FRR has \
                 no neighbour for; observed names the uplink and the state; fix: make the \
                 password the leaf enforces the one the DPUs were built with.\n\
                 Skip: when `installWithLeafPassword` is not true, with `no DPU`, or when no \
                 controller states `dpuSsh` (a controller without it is deferred in the others' \
                 result). A DPU that cannot be read is an error, not a pass.\n\
                 Test: FRR's neighbour JSON as FRR 9.1 printed it with a password in force, a \
                 differing one, none, and the peer gone (captured in two containers); the whole \
                 check over a stand-in `ssh` for the example's three controllers.",
        run: Some(leaf_password::run),
    },
    Check {
        id: "fabric.dns.resolution",
        expected: "the API name resolves to the API VIP and, with External DNS, the .forge names to their VIPs, from a site controller through the site's resolver",
        detail: "Reads: `network.nameServer` as the resolver; `site.apiHostname` and \
                 `network.serviceVips.api`; with the decision `External DNS`, the `.forge` names \
                 NICo's services answer to (the list `config.helm-prereqs.rules` checks the \
                 built-in unbound for) and the VIPs `serviceVips` gives each (the NTP names may \
                 point at the site's own servers, and `carbide-static-pxe.forge`, Scout's stock \
                 fallback, only has to resolve if the site uses it: a mismatch or a missing record \
                 there is a warning); with `dpf` `Install`, the host of `hosts.registryHost.url` \
                 when it is a name, and the hosts of the DPF helm repositories \
                 (`NICO_DPF_HELM_REPO_CARBIDE`, `_OCI`, `_HTTPS`, setup.sh's default where one is \
                 unset or empty) and of `NICO_DPF_IMAGE_REPO` (default \
                 `nvcr.io/nvidia/doca/dpf-system`), each once (a name only a default gives is a \
                 warning when it does not resolve, since a site that mirrors its charts and images \
                 never uses it; one the setup states is a failure), none for an address, a value \
                 that comes from a source, or text that is not a DNS name (it reaches a shell \
                 command, so only a name does, and it is quoted). One `dig` script over SSH on the \
                 first site controller. What a host in the admin network sees is \
                 `ingest.admin-data.dns` (planned for v2.7). A name is asked for `A` and `AAAA` and \
                 the addresses of both are compared, so a planned IPv6 VIP counts and an unplanned \
                 address of either family fails; a failed `AAAA` adds no address. The command's \
                 deadline grows with the number of lookups.\n\
                 Pass: every lookup answers the expected record; observed `1 vantage point, 2 \
                 lookups through 10.10.0.11 ok; api.site1.dc1.example.net -> 10.10.126.208`.\n\
                 Warn: the reverse lookup of the API VIP has no PTR record, or only a CNAME that \
                 leads to none; fix: add it to the reverse zone. Also a `.forge` NTP name that \
                 answers other addresses than the planned VIPs, and a lookup of a name the site may \
                 not use (the static-asset fallback, a repository only a default names) that fails; \
                 fix: confirm the site uses that name, or ignore the warning.\n\
                 Fail: NXDOMAIN, SERVFAIL, REFUSED, no answer from the resolver (after two tries), \
                 an answer with no records or with no address (a CNAME that leads nowhere), or \
                 `apiHostname` (or a `.forge` name) resolving to other addresses than the plan (not \
                 the NTP names or the static-asset fallback); observed names the query, the vantage \
                 point and both the answer and the expectation; fix: the records of the resolver.\n\
                 Skip: never. The `.forge` lookups are left out with the built-in unbound, whose \
                 records do not exist before `setup.sh`. A site controller without `dig` is an \
                 error, not a pass.\n\
                 Test: `dig` output captured from a Linux host against a local resolver (answers, \
                 PTR, REFUSED, NXDOMAIN, no server); the judge over each way a lookup can answer; \
                 the queries each decision adds; the repository names read from the setup \
                 (defaults, an address, a source, one host named three ways); the whole check over \
                 a stand-in `ssh` with a wrong address, an unplanned `AAAA`, a missing PTR; both \
                 families compared; the deadline.",
        run: Some(dns::run),
    },
    Check {
        id: "fabric.ntp.sync",
        expected: "every NTP server answers from a site controller with a synchronised stratum and an offset under a second",
        detail: "Reads: `network.ntpServers`; a short `python3` program over SSH on the first site \
                 controller sends an SNTP client packet to UDP port 123 of each server and prints \
                 the stratum, the leap indicator, the mode and the offset it computes from the four \
                 timestamps. No NTP package is needed on the controller. The offset is measured \
                 against the controller's own clock, so a controller with a wrong clock shows every \
                 server as off. What a host in the admin network sees is `ingest.admin-data.ntp` \
                 (planned for v2.7).\n\
                 Pass: each server answers from the site controller with stratum 1 to 15, a leap \
                 indicator other than 3 and an offset under one second; observed `2 servers from 1 \
                 vantage point: stratum 2 to 3, largest offset 10 ms`.\n\
                 Fail: no answer to two tries of 2 seconds each (the command's deadline grows with \
                 the number of servers, 4 seconds each, at least 30), stratum 16 or leap indicator \
                 3 (unsynchronised), stratum 0 (a kiss-o'-death reply), a reply that is not from a \
                 server, or an offset of a second or more; observed names the server, the vantage \
                 point and the reason; fix: the NTP source, its reachability on UDP 123, or the \
                 clock of the site controller.\n\
                 Skip: when `ntpServers` is empty. A site controller without `python3` is an error, \
                 not a pass.\n\
                 Test: the real query program against a one-shot SNTP responder on localhost with \
                 set stratum, leap indicator and offset (skipped where `python3` is not installed), \
                 including a lost first datagram asked again; the judge over each way a server can \
                 answer; the whole check over a stand-in `ssh` with an unsynchronised server, a \
                 large offset and a missing `python3`.",
        run: Some(ntp::run),
    },
    Check {
        id: "fabric.registry.tls",
        expected: "the registry's TLS handshake succeeds from a site controller",
        detail: "Reads: `hosts.registryHost` (`url`, and `caSource` when it is a `file:`); the \
                 `dpf` decision. One `curl` on the first site controller (its own configuration \
                 file and proxy settings are not used) asks the registry for \
                 `/v2/`, verifying against the CA of `caSource`, sent on stdin and written to a \
                 temporary file that is removed (the controller's own bundle when no `caSource` is \
                 stated). Whether a DPU's network reaches the registry is \
                 `ingest.admin-dpu-data.registry-tls` (planned for v2.7).\n\
                 Pass: the handshake completes with a chain to the CA and `/v2/` answers 200 or \
                 401; observed `registry.site1:5000 from site controller sc1: TLS ok, /v2/ answered \
                 401`.\n\
                 Warn: TLS is fine but `/v2/` answers another status (the name may reach another \
                 service).\n\
                 Fail: the name does not resolve, no connection (refused, no route, timed out), the \
                 handshake fails, or the certificate is not trusted (observed names the subject and \
                 issuer the registry presented); fix: the DNS, the route, or `caSource`.\n\
                 Skip: when `dpf` is not `Install` (no DPU pulls images); with no \
                 `hosts.registryHost`; a registry given as `http://`. A `caSource` that is not a \
                 readable `file:` PEM is an error.\n\
                 Test: curl 8.14 output captured against a local TLS server with a throwaway CA \
                 (trusted 401 and 404, an untrusted CA, a certificate for another name, refused, an \
                 unresolvable name, a port without TLS); the script run here with a stand-in `curl` \
                 to prove the CA arrives on stdin and the file is removed; the whole check over a \
                 stand-in `ssh`.",
        run: Some(registry_tls::run),
    },
    Check {
        id: "fabric.dpf.bfb-registry",
        expected: "with DPF installed, the BFB registry answers over HTTP from a site controller",
        detail: "Reads: with `dpf` `Install`, the registry's address as the DPF provisioning \
                 controller builds it: with NICo's setup (a Redfish install and no load-balancer \
                 address) `http://<host IP of the `bfb-registry` Pod's node>:<NodePort of the \
                 `bfb-registry` Service>`, or the `registry.loadBalancerAddress` of the \
                 `DPFOperatorConfig` when it sets one. Three `kubectl` reads over SSH on the first \
                 site controller that can list the `DPFOperatorConfig` (its user needs a \
                 kubeconfig), in `dpf-operator-system`. The DPF controller has the DPU's BMC \
                 download the BFB and `bf.cfg` over plain HTTP from that address, and the DPU \
                 install its `dpu-agent` package from it under `/deb/`; `GET \
                 <address>/deb/Packages`, the file `apt` reads, from the first site controller with \
                 `curl` (5 seconds to connect, 15 in all; an `https://` load balancer address is \
                 asked with the certificate not verified). That the DPU's BMC and the DPU reach it \
                 is `ingest.mh-dpu-oob.bfb-registry` (planned for v2.7). The BFB itself is not \
                 fetched: it exists only once Core has created the `BFB` object.\n\
                 Pass: it answers 200; observed `1 vantage point fetches \
                 http://10.10.60.11:30755/deb/Packages (200); address read from sc1`.\n\
                 Warn: an answer other than 200 (another service may hold the address); fix: \
                 confirm the address is the registry's.\n\
                 Fail: no connection from the site controller (refused or unreachable, timed out, \
                 the name did not resolve; observed names the site controller, curl's message and \
                 the address); or no registry: the `bfb-registry` Service has no NodePort, or its \
                 Pod no host IP, or the load balancer address is not a plain `http://` or \
                 `https://` address; fix: the route from the site controller to the registry's node \
                 (or load balancer), a firewall closing the NodePort range (30000-32767 by \
                 default), or the DPF provisioning controller's pods.\n\
                 Skip: when `dpf` is not `Install`. Run without `--scope dpf-installed` it is \
                 deferred (before `setup.sh` phase 5b there is no registry). No site controller \
                 that can run `kubectl`, or a site controller without `curl`, is an error, not a \
                 pass.\n\
                 Test: `curl` 8.14 output captured against a local HTTP server (200, 404, refused, \
                 timed out, a name that does not resolve); `kubectl`'s reads written by hand, since \
                 no DPF cluster was available to capture them (the read script run here with a \
                 stand-in `kubectl`); the address from the cluster in each case (NodePort and host, \
                 an IPv6 node, a load balancer, no Service, no NodePort, no Pod, shell syntax \
                 refused); the whole check over a stand-in `ssh`, including a controller without \
                 `kubectl` passed over for the next.",
        run: Some(bfb_registry::run),
    },
    Check {
        id: "fabric.dpf.cluster-vip",
        expected: "with DPF installed, the endpoint the DPU cluster is joined at answers from a site controller",
        detail: "Reads: with `dpf` `Install`, the DPU cluster's control plane, a Kamaji \
                 `TenantControlPlane` whose address is the `DPUCluster`'s keepalived VIP \
                 (`clusterEndpoint.keepalived.vip`) and whose port is the NodePort of the \
                 `kube-apiserver` port of the Service named like the `DPUCluster` (not 6443): the \
                 DPU's `kubeadm join` goes to that `<VIP>:<NodePort>`. Three `kubectl` reads over \
                 SSH on the first site controller that can list the `DPUCluster`s, in \
                 `dpf-operator-system` (its user needs a kubeconfig); then, from the first site \
                 controller, `curl -k` for `https://<VIP>:<NodePort>/version` (5 seconds to \
                 connect, 15 in all), the certificate not verified. That a DPU reaches it is \
                 `ingest.mh-dpu-oob.dpu-cluster` (planned for v2.7).\n\
                 Pass: the handshake completes and the API server answers any HTTP status (it \
                 answers an anonymous request 401 or 403); observed `site controller sc1 reaches \
                 https://10.10.126.204:31342: TLS completes, the API server answered 401; endpoint \
                 read from sc1`.\n\
                 Fail: no connection (refused or unreachable, timed out) or no TLS handshake \
                 (observed names the vantage point, curl's message and the endpoint); or no \
                 endpoint: no `DPUCluster`, more than one, no keepalived VIP, a VIP that is not an \
                 address, or no `kube-apiserver` NodePort; fix: the route from the site controller \
                 to the VIP, keepalived not holding the VIP, a firewall closing the NodePort range \
                 (30000-32767 by default), or the DPF cluster manager's pods.\n\
                 Skip: when `dpf` is not `Install`. Run without `--scope dpf-installed` it is \
                 deferred (before `setup.sh` phase 5b there is no DPU cluster). No site controller \
                 that can run `kubectl`, or a site controller without `curl`, is an error, not a \
                 pass.\n\
                 Test: `curl` 8.14 output captured against a local TLS server (an answer, a plain \
                 HTTP port, refused, timed out); `kubectl`'s reads written by hand, since no DPF \
                 cluster was available to capture them (the read script run here with a stand-in \
                 `kubectl` to prove the name it reads is the one the next reads ask for); the \
                 endpoint from the cluster in each case; the whole check over a stand-in `ssh`, \
                 including a controller without `kubectl` passed over for the next.",
        run: Some(cluster_vip::run),
    },
    Check {
        id: "fabric.dhcp.api-path",
        expected: "a relayed DHCP request from a site controller reaches the NICo DHCP server, and its hook reaches the NICo API",
        detail: "Reads: `serviceVips.dhcp`; the first site controller sends DHCPDISCOVERs to that \
                 address on UDP 67 with `python3` (standard library only; it uses source port 67 \
                 when it may and any port when not), as a relay agent would: hops 1 and Option 82, \
                 each from its own locally administered MAC. Two steps, which tell a DHCP server \
                 the packet did not reach from one whose hook cannot reach the API. Step 1: one \
                 packet whose vendor class (option 60) is not valid UTF-8. The hook rejects it \
                 before it calls the API and logs \"Invalid UTF-8 byte string for vendor_class\" at \
                 once, with the index of the first bad byte. The packet's vendor class turns bad at \
                 an index of its own (a number from 1 to 200, the bad bytes placed after that many \
                 good ones), so a line with that index in the `nico-dhcp` pod's log in \
                 the namespace `site.namespace` names (default `nico-system`; read with `kubectl` on \
                 the first site controller that can read \
                 the pods' logs, counted before the packet and after it, both from one instant: \
                 a minute before the first read, by the controller's clock) shows this packet \
                 reached the server. A packet that leaves no such line is reported and goes no \
                 further. Step 2, once the server was reached: two packets with a relay address \
                 `giaddr`, the first of `192.0.2.1`, `198.51.100.1` and `203.0.113.1` (the \
                 documentation blocks) that no segment of the site definition contains (Core would \
                 allocate for a segment that does); the site definition is the only source, since \
                 that the Core TOML agrees with it is for `nico-pre config` (`config.consistency.\
                 prefixes`), and a segment made in Core after bootstrap, through the API, is not \
                 seen, so this step assumes none holds a documentation address. When all three \
                 addresses are inside site-definition segments it is an error and nothing is \
                 sent. The hook \
                 calls the API, the API refuses \
                 the request (\"No network segment defined for relay addresses\") and the hook \
                 drops it, so no address is allocated and no interface is created; nothing is sent \
                 back. The log is read, waiting up to 15 seconds (the hook's API client waits up to \
                 5 seconds for the name and 5 for the connection) until each MAC has its line: the \
                 hook's \"Error getting info back from the machine discovery\" line, which carries \
                 the API's gRPC status.\n\
                 Pass: the first packet left its line, and every second-step packet's line \
                 carries a status that is not a failure to get through (any but `Unavailable`, \
                 `DeadlineExceeded`, `Unauthenticated` or `PermissionDenied`); observed `2 packets \
                 from 1 vantage point reached the DHCP server at 10.10.126.194 and its hook reached \
                 the API (pod/nico-dhcp-68b588d8dc-7gkt2: Internal Internal error: No network \
                 segment defined for relay addresses: [192.0.2.1]); logs read from sc1`.\n\
                 Warn: one of the two second-step packets has no answer from the API (a lost \
                 datagram is possible); or neither has one within 15 seconds: two lost datagrams \
                 and a hook stuck on the API look the same, so the API is not blamed without a line \
                 from the hook.\n\
                 Fail: the first packet left no line with its index (it never reached the server; observed \
                 names the site controller and the VIP; fix: the route from the site controller to \
                 the VIP on UDP 67, `fabric.vip.return-path`, and that `nico-dhcp` runs); the \
                 server received the packets but its hook could not reach the API (a transport, TLS \
                 or timeout error in the line, or one of the statuses above; observed names the \
                 site controller, the pod and the error; fix: the DHCP pod's DNS, route, network \
                 policy or certificate toward `nico-api`); or no `nico-dhcp` pod exists.\n\
                 A controller that lists the pods but is denied their logs is passed over for the \
                 next one, not read as a pod with no lines. Skip: `serviceVips.dhcp` is an IPv6 \
                 address. Run without `--scope core-installed` it is deferred (before `setup.sh` \
                 phase 6 there is no DHCP server). No controller that can run `kubectl`, or a site \
                 controller without `python3` or that cannot send its packets, is an error, not a \
                 pass.\n\
                 Step 1's line is matched to its packet by the index in it and step 2's by the MAC, \
                 so other traffic to the DHCP server does not count for the packet; a pod restart \
                 or a log rotation between the send and the read can still hide the line, which is \
                 reported as a packet that did not arrive. The marker is not unique to a run: two runs \
                 against the same DHCP server at the same moment that picked the same marker (one \
                 in 200) could count each other's line, so run one at a time. With more packets \
                 than markers (200) the markers are used again in turn.\n\
                 It does not show that a segment's own relay exists or is configured: the packet \
                 starts at the site controller, not in the segment, and a real segment's relay \
                 address would make NICo allocate. It shows the DHCP server, the hook and the API \
                 reach each other, and the path from the site controller to the VIP (a controller \
                 that holds the VIP, or runs the DHCP pod, may send it without leaving the node).\n\
                 Test: the hook's log lines as they were captured on a running NICo (the API \
                 refusing a relay address; a request with an invalid vendor class); the lines for a \
                 hook that cannot get through written by hand; the sender run here against a local \
                 socket in both modes to prove the packet it builds (relay fields, MAC, Option 82, \
                 the vendor class); the whole check over a stand-in `ssh` that counts the lines of \
                 step 1 and answers step 2, with each outcome (all reached, an API that cannot be \
                 reached, a hook that logs no line, no packet reached) and the order of the sends.",
        run: Some(dhcp_api_path::run),
    },
    Check {
        id: "fabric.dhcp.api-placement",
        expected: "the NICo DHCP pods and the NICo API pods do not all run on one node, so the DHCP-to-API path crosses the pod network between nodes",
        detail: "Reads: with `kubectl` on the first site controller that can list the pods, the \
                 running pods of the namespace `site.namespace` names (default `nico-system`) \
                 with the node each runs on, the nodes of the ready \
                 endpoints of the `nico-api` Service (a pod that is running and not ready serves \
                 nothing), and the nodes of the cluster with whether each takes new pods. A DHCP \
                 pod (`nico-dhcp`) reaches the API through the `nico-api` Service; when every ready \
                 endpoint of the Service is on the node of the DHCP pod, that path never leaves the \
                 node, and a fault in the pod network between nodes stays hidden until a reschedule \
                 separates the pods. It only reads: it never moves a pod.\n\
                 Pass: every ready endpoint is on a node other than the DHCP pods', so the path \
                 crosses nodes; observed `every ready nico-api endpoint is on a node other than the \
                 DHCP pods', so the path from a DHCP pod to the API crosses nodes (nico-dhcp: \
                 nico-dhcp-68b588d8dc-7gkt2@sc1; nico-api endpoints on: sc2); read from sc1`. When \
                 some endpoints are on a DHCP pod's own node a request can be served locally, and \
                 the pass says the path can cross nodes, not that a run did.\n\
                 Warn: a DHCP pod and every ready endpoint are on one node, so \
                 `fabric.dhcp.api-path` tested a path that never left it; fix: first confirm \
                 another node takes the API pod, then the steps, with the real names: cordon the \
                 node, `rollout restart` the Deployment (under the default rolling update the old \
                 pod keeps serving until the new one is ready), `rollout status` with a timeout \
                 and, if it times out, `rollout undo` and uncordon, run `fabric.dhcp.api-path` and \
                 this check again, uncordon. With no other node that takes pods the steps are not \
                 printed.\n\
                 Fail: no running `nico-dhcp` pod, or no ready `nico-api` endpoint. Endpoints that \
                 cannot be read are an error: placement could not be established.\n\
                 Skip: no site controller stated; the cluster has one node. Run without `--scope \
                 core-installed` it is deferred (before `setup.sh` phase 6 there are no NICo pods). \
                 No controller that can run `kubectl` is an error, not a pass.\n\
                 Test: the pod listing parsed (only running pods with a node count; a finished \
                 migration job does not); each outcome (different nodes, endpoints on both, one \
                 node, a pod that is running and not ready, a cordoned cluster, a node list that \
                 cannot be read, a missing DHCP pod or endpoint) and the steps printed with the \
                 real names; the whole check over a stand-in `ssh`.",
        run: Some(dhcp_api_placement::run),
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;
    use crate::probe::{self, Runner};

    fn ids(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.id.as_str()).collect()
    }

    /// With a scope the checks outside it are one deferred result each, naming the scope, and the
    /// ones inside run.
    #[test]
    fn a_scope_defers_the_checks_outside_it() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let all: Vec<&str> = CHECKS.iter().map(|c| c.id).collect();
            for scope in [Scope::DpfInstalled, Scope::CoreInstalled] {
                // The checks of the scope are skipped by name so none runs a process here; the
                // hostname check runs in every scope, so it is skipped too.
                let mut skip: Vec<String> = scope.checks().iter().map(|c| c.to_string()).collect();
                skip.push(HOSTNAME_CHECK.to_string());
                let rows = with_test_scope(Some(scope), || run(ctx, &[], &skip));
                let want: Vec<&str> = all
                    .iter()
                    .copied()
                    .filter(|id| !scope.checks().contains(id) && *id != HOSTNAME_CHECK)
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
            for scope in [Scope::DpfInstalled, Scope::CoreInstalled] {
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
            // Over an `ssh` that always fails, so the check inside answers with an error and no
            // process leaves this host.
            let failing = Runner::default().with_ssh_program("false");
            let inside = vec!["fabric.dhcp.api-placement".to_string()];
            let rows = probe::with_test_runner(failing.clone(), || {
                with_test_scope(Some(Scope::CoreInstalled), || run(ctx, &inside, &[]))
            });
            assert_eq!(ids(&rows), ["fabric.dhcp.api-placement"]);
            assert_eq!(rows[0].status, Status::Error);

            let outside = vec!["fabric.vip.return-path".to_string()];
            let rows = with_test_scope(Some(Scope::DpfInstalled), || run(ctx, &outside, &[]));
            assert_eq!(ids(&rows), ["fabric.vip.return-path"]);
            assert_eq!(rows[0].status, Status::Error);
            assert_eq!(rows[0].observed, "outside --scope dpf-installed");

            // One of each: the error and the check that runs.
            let both = vec![
                "fabric.vip.return-path".to_string(),
                "fabric.dhcp.api-placement".to_string(),
            ];
            let rows = probe::with_test_runner(failing, || {
                with_test_scope(Some(Scope::CoreInstalled), || run(ctx, &both, &[]))
            });
            assert_eq!(
                ids(&rows),
                ["fabric.vip.return-path", "fabric.dhcp.api-placement"]
            );

            // A misspelt id is the harness's error, scope or not.
            let unknown = vec!["fabric.nope".to_string()];
            let rows = with_test_scope(Some(Scope::DpfInstalled), || run(ctx, &unknown, &[]));
            assert_eq!(ids(&rows), ["fabric.nope"]);
            assert_eq!(rows[0].observed, "unknown check id");
        });
    }

    /// `--skip` removes a deferred result too, and without a scope the whole table runs as before.
    #[test]
    fn skip_and_no_scope() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let skip: Vec<String> = Scope::DpfInstalled
                .checks()
                .iter()
                .map(|c| c.to_string())
                .chain(["fabric.registry.tls".to_string()])
                .collect();
            let rows = with_test_scope(Some(Scope::DpfInstalled), || run(ctx, &[], &skip));
            assert!(!ids(&rows).contains(&"fabric.registry.tls"));
            assert_eq!(
                rows.len(),
                CHECKS.len() - Scope::DpfInstalled.checks().len() - 1
            );
            // No scope: the harness runs every check; those not written say so.
            let only = vec!["fabric.loopback.filter".to_string()];
            let rows = with_test_scope(None, || run(ctx, &only, &[]));
            assert_eq!(ids(&rows), ["fabric.loopback.filter"]);
            assert_eq!(rows[0].observed, "not implemented yet");
        });
    }
    /// Without a scope the whole table runs but for the checks of `dpf-installed`, which are
    /// deferred naming the scope; `--only` naming one of them is an error with the fix; with the
    /// scope they run, and the probes stay on the probe hosts the site definition states.
    #[test]
    fn the_dpf_checks_need_their_scope() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let staged = Scope::DpfInstalled.checks();
            assert_eq!(
                staged,
                ["fabric.dpf.bfb-registry", "fabric.dpf.cluster-vip"]
            );
            let all: Vec<&str> = CHECKS.iter().map(|c| c.id).collect();
            // Every other check is skipped by name, so none runs a process here.
            let skip: Vec<String> = all
                .iter()
                .filter(|id| !staged.contains(id))
                .map(|id| id.to_string())
                .collect();
            let rows = with_test_scope(None, || run(ctx, &[], &skip));
            assert_eq!(ids(&rows), staged);
            for r in &rows {
                assert_eq!(r.status, Status::Skip, "{}", r.id);
                assert_eq!(
                    r.observed,
                    "deferred: needs --scope dpf-installed (after setup.sh phase 5b, before Core)"
                );
            }

            let only = vec!["fabric.dpf.bfb-registry".to_string()];
            let rows = with_test_scope(None, || run(ctx, &only, &[]));
            assert_eq!(ids(&rows), ["fabric.dpf.bfb-registry"]);
            assert_eq!(rows[0].status, Status::Error);
            assert!(rows[0].observed.starts_with("needs --scope dpf-installed"));
            assert!(
                rows[0]
                    .fix
                    .as_deref()
                    .is_some_and(|f| f.contains("--scope dpf-installed")),
                "{:?}",
                rows[0].fix
            );

            // In the scope the two run: here over an `ssh` that always fails, so each answers
            // with an error and no process leaves this host.
            let only: Vec<String> = staged.iter().map(|id| id.to_string()).collect();
            let failing = Runner::default().with_ssh_program("false");
            let rows = probe::with_test_runner(failing, || {
                with_test_scope(Some(Scope::DpfInstalled), || run(ctx, &only, &[]))
            });
            assert_eq!(ids(&rows), staged);
            assert!(rows.iter().all(|r| r.status == Status::Error), "{rows:?}");
            // And the rest of the table is deferred, naming the scope; the hostname check, which
            // runs in every scope, is skipped here so no process runs.
            let mut skipped = only;
            skipped.push(HOSTNAME_CHECK.to_string());
            let rows = with_test_scope(Some(Scope::DpfInstalled), || run(ctx, &[], &skipped));
            assert_eq!(rows.len(), CHECKS.len() - staged.len() - 1);
            assert!(
                rows.iter()
                    .all(|r| r.observed == "deferred: outside --scope dpf-installed")
            );
        });
    }

    /// `core-installed` is its own staged scope: a run without a scope defers its check naming
    /// the scope and the stage; `--only` naming it is an error with the fix; in the scope it
    /// runs, and the rest of the table is deferred, naming the scope.
    #[test]
    fn the_dhcp_api_check_needs_the_core_scope() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            assert_eq!(
                Scope::CoreInstalled.checks(),
                ["fabric.dhcp.api-path", "fabric.dhcp.api-placement"]
            );
            assert_eq!(Scope::staged_for("fabric.dhcp.api-path"), Some(Scope::CoreInstalled));
            assert_eq!(Scope::staged_for("fabric.dhcp.api-placement"), Some(Scope::CoreInstalled));
            assert_eq!(Scope::staged_for("stage.dhcp.relay-path"), None);
            assert_eq!(Scope::staged_for("fabric.dpf.cluster-vip"), Some(Scope::DpfInstalled));
            assert_eq!(Scope::staged_for("fabric.dns.resolution"), None);

            // Every other check is skipped by name, so none runs a process here.
            let scoped = Scope::CoreInstalled.checks();
            let skip: Vec<String> = CHECKS
                .iter()
                .map(|c| c.id)
                .filter(|id| !scoped.contains(id))
                .map(str::to_string)
                .collect();
            let rows = with_test_scope(None, || run(ctx, &[], &skip));
            assert_eq!(
                ids(&rows),
                ["fabric.dhcp.api-path", "fabric.dhcp.api-placement"]
            );
            for row in &rows {
                assert_eq!(row.status, Status::Skip);
                assert_eq!(
                    row.observed,
                    "deferred: needs --scope core-installed (after setup.sh phase 6, with Core deployed)"
                );
            }

            let only = vec!["fabric.dhcp.api-path".to_string()];
            let rows = with_test_scope(None, || run(ctx, &only, &[]));
            assert_eq!(rows[0].status, Status::Error);
            assert!(rows[0].observed.starts_with("needs --scope core-installed"));
            assert!(
                rows[0]
                    .fix
                    .as_deref()
                    .is_some_and(|f| f.contains("--scope core-installed")),
                "{:?}",
                rows[0].fix
            );

            // In the scope it runs (over an `ssh` that always fails, so it answers with an
            // error); the rest is deferred, naming the scope.
            let failing = Runner::default().with_ssh_program("false");
            let rows = probe::with_test_runner(failing, || {
                with_test_scope(Some(Scope::CoreInstalled), || run(ctx, &only, &[]))
            });
            assert_eq!(ids(&rows), ["fabric.dhcp.api-path"]);
            assert_eq!(rows[0].status, Status::Error);
            // The checks of the scope are skipped by name, so none runs a process here.
            let mut all_scoped: Vec<String> = scoped.iter().map(|c| c.to_string()).collect();
            all_scoped.push(HOSTNAME_CHECK.to_string());
            let rows = with_test_scope(Some(Scope::CoreInstalled), || run(ctx, &[], &all_scoped));
            assert_eq!(rows.len(), CHECKS.len() - scoped.len() - 1);
            assert!(
                rows.iter()
                    .all(|r| r.observed == "deferred: outside --scope core-installed")
            );
        });
    }

    /// The hostname check runs in every scope, since it explains the timeouts of the reads after
    /// it, and is not a check of any staged scope.
    #[test]
    fn the_hostname_check_runs_in_every_scope() {
        for scope in [Scope::DpfInstalled, Scope::CoreInstalled, Scope::All] {
            assert!(scope.includes(HOSTNAME_CHECK), "{}", scope.name());
            assert!(!is_outside(Some(scope), HOSTNAME_CHECK), "{}", scope.name());
        }
        assert_eq!(Scope::staged_for(HOSTNAME_CHECK), None);
        assert!(!is_outside(None, HOSTNAME_CHECK));
    }

    /// `--scope all` leaves nothing out, the staged checks included, where a run without a scope
    /// defers them and each other scope runs only its own. The staged checks run: here over an
    /// `ssh` that always fails, so each answers with an error and no process leaves this host.
    #[test]
    fn scope_all_runs_the_whole_table() {
        for check in CHECKS {
            assert!(!is_outside(Some(Scope::All), check.id), "{}", check.id);
            assert!(Scope::All.includes(check.id), "{}", check.id);
        }
        // The same checks are left out of a run without a scope, and of each narrower scope.
        assert!(is_outside(None, "fabric.dhcp.api-path"));
        assert!(is_outside(None, "fabric.dpf.cluster-vip"));
        assert!(is_outside(
            Some(Scope::DpfInstalled),
            "fabric.dhcp.api-path"
        ));

        let example = Example::new();
        example.with_ctx(|ctx| {
            let only = vec![
                "fabric.dhcp.api-path".to_string(),
                "fabric.dpf.cluster-vip".to_string(),
            ];
            let failing = Runner::default().with_ssh_program("false");
            let rows = probe::with_test_runner(failing, || {
                with_test_scope(Some(Scope::All), || run(ctx, &only, &[]))
            });
            let mut got = ids(&rows);
            got.sort_unstable();
            assert_eq!(got, ["fabric.dhcp.api-path", "fabric.dpf.cluster-vip"]);
            for row in &rows {
                assert_eq!(row.status, Status::Error, "{}", row.id);
                assert!(
                    !row.observed.contains("--scope"),
                    "{}: {}",
                    row.id,
                    row.observed
                );
            }
        });
    }
}
